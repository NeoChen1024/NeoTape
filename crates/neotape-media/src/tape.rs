//! Media abstractions, Linux `st` tape device backend, and unified `RecordReader`.

use std::fmt::Debug;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use neotape_core::format::{
    ChannelType, FIXED_HEADER_SIZE, FormatError, MAX_BLOCK_SIZE, verify_record_integrity,
};
use thiserror::Error;

use crate::ioctl::{
    MTBSF, MTBSR, MTEOM, MTFSF, MTFSR, MTOFFL, MTREW, MTSETBLK, MTWEOF, TapeStatus, clear_nonblock,
    mt_iocget, mt_ioctop,
};
use crate::scsi::{DriveHardwareStatus, query_tape_hardware_status};
use crate::spool::SpoolReader;

const OFF_CHANNEL_TYPE: usize = 176;

/// Errors returned by tape, spool, and null media backends.
#[derive(Debug, Error)]
pub enum MediaError {
    #[error("{device}: {op}: {source}")]
    Io {
        device: String,
        op: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("{0}")]
    InvalidSpool(String),
    #[error("duplicate spool file number {number}: {first} and {second}")]
    DuplicateSpoolFile {
        number: u64,
        first: String,
        second: String,
    },
    #[error("frame format error: {0}")]
    Format(#[from] FormatError),
}

impl MediaError {
    #[must_use]
    pub fn io(device: impl Into<String>, op: &'static str, source: io::Error) -> Self {
        Self::Io {
            device: device.into(),
            op,
            source,
        }
    }

    #[must_use]
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io { source, .. } => source.raw_os_error(),
            Self::InvalidSpool(_) | Self::DuplicateSpoolFile { .. } | Self::Format(_) => None,
        }
    }

    #[must_use]
    pub fn is_enospc(&self) -> bool {
        self.raw_os_error() == Some(libc::ENOSPC)
    }
}

/// One record-level event read from a tape device or spool directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordEvent {
    Record {
        data: Vec<u8>,
        file_num: u64,
        source_name: String,
    },
    Filemark {
        file_num: u64,
        source_name: String,
    },
    End,
}

/// Typed read source selected via CLI `--tape` or `--spool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    Tape(PathBuf),
    Spool(PathBuf),
}

impl MediaSource {
    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::Tape(p) => format!("tape:{}", p.display()),
            Self::Spool(p) => format!("spool:{}", p.display()),
        }
    }
}

/// Typed write target selected via CLI `--tape`, `--spool`, or `--null`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaTarget {
    Tape(PathBuf),
    Spool(PathBuf),
    Null,
}

impl MediaTarget {
    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::Tape(p) => format!("tape:{}", p.display()),
            Self::Spool(p) => format!("spool:{}", p.display()),
            Self::Null => "null".to_owned(),
        }
    }
}

/// Common record-oriented media interface shared by Linux `st` tape drives, spool
/// directories, null sinks, and deterministic test mocks.
pub trait MediaDevice: Send + Debug {
    fn device_label(&self) -> &str;
    fn read_record(&mut self) -> Result<RecordEvent, MediaError>;
    fn write_record(&mut self, data: &[u8]) -> Result<(), MediaError>;
    fn write_filemark(&mut self, count: i32) -> Result<(), MediaError>;
    fn rewind(&mut self) -> Result<(), MediaError>;
    fn space_to_eod(&mut self) -> Result<(), MediaError>;
    fn space_fwd_filemarks(&mut self, count: i32) -> Result<(), MediaError>;
    fn space_back_filemarks(&mut self, count: i32) -> Result<(), MediaError>;
    fn space_fwd_records(&mut self, count: i32) -> Result<(), MediaError>;
    fn space_back_records(&mut self, count: i32) -> Result<(), MediaError>;
    fn set_variable_block_mode(&mut self) -> Result<(), MediaError>;
    fn status(&self) -> Result<TapeStatus, MediaError>;
    /// Flush any buffered/pending backend data durably to storage (used by spool writers).
    fn sync_pending(&mut self) -> Result<(), MediaError> {
        Ok(())
    }
    /// Rewind and eject/offline the tape cartridge (`MTOFFL` on Linux tape drives).
    fn eject(&mut self) -> Result<(), MediaError> {
        Err(MediaError::io(
            self.device_label().to_owned(),
            "eject",
            io::Error::from_raw_os_error(libc::ENOTTY),
        ))
    }
    /// Best-effort read-only query of tape drive hardware compression and encryption state.
    fn hardware_status(&self) -> Option<DriveHardwareStatus> {
        None
    }
    /// After a multi-file forward skip inside `target_uid` overshoots to EOD or a foreign
    /// archive, probe backward up to `max_steps` tape files to recover a skipped `archive_end`
    /// record belonging to `target_uid`.
    fn probe_skipped_archive_end(
        &mut self,
        target_uid: &[u8; 32],
        max_steps: u64,
    ) -> Result<Option<Vec<u8>>, MediaError> {
        for _ in 0..max_steps {
            if self.space_back_filemarks(1).is_err() || self.space_back_records(1).is_err() {
                return Ok(None);
            }
            let Ok(RecordEvent::Record { data, .. }) = self.read_record() else {
                return Ok(None);
            };
            let Ok((hdr, _)) = verify_record_integrity(&data) else {
                return Ok(None);
            };
            if &hdr.archive_uid == target_uid {
                return Ok((hdr.channel_type == ChannelType::ArchiveEnd).then_some(data));
            }
        }
        Ok(None)
    }
}

/// Low-level tape syscall interface abstracted internally so `LinuxTapeDevice`
/// error-recovery branches (EIO skip, short write, EINTR, block-size reset) can
/// be unit-tested deterministically without a physical drive.
trait TapeBackend: Debug + Send {
    fn read_once(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_once(&mut self, data: &[u8]) -> io::Result<usize>;
    fn mtop(&mut self, op: libc::c_short, count: i32) -> io::Result<()>;
    fn iocget(&self) -> io::Result<TapeStatus>;
}

#[derive(Debug)]
struct OsTapeFd(File);

impl TapeBackend for OsTapeFd {
    fn read_once(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }

    fn write_once(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write(data)
    }

    fn mtop(&mut self, op: libc::c_short, count: i32) -> io::Result<()> {
        mt_ioctop(self.0.as_raw_fd(), op, count)
    }

    fn iocget(&self) -> io::Result<TapeStatus> {
        mt_iocget(self.0.as_raw_fd())
    }
}

#[derive(Debug)]
struct TapeCore<B: TapeBackend> {
    backend: B,
    device_path: String,
    file_num: u64,
    read_size: usize,
    read_buffer: Vec<u8>,
}

impl<B: TapeBackend> TapeCore<B> {
    fn new(backend: B, device_path: String) -> Self {
        Self {
            backend,
            device_path,
            file_num: 0,
            read_size: MAX_BLOCK_SIZE,
            read_buffer: Vec::new(),
        }
    }

    fn do_mtop(&mut self, op: libc::c_short, count: i32) -> Result<(), MediaError> {
        self.backend
            .mtop(op, count)
            .map_err(|e| MediaError::io(&self.device_path, "ioctl", e))?;
        if op == MTFSF && count > 0 {
            self.file_num = self
                .file_num
                .saturating_add(u64::try_from(count).unwrap_or(0));
            // Re-probe block size after seeking across filemarks in case an archive boundary
            // with a different record size was crossed.
            self.read_size = MAX_BLOCK_SIZE;
        } else if op == MTBSF && count > 0 {
            let back = u64::try_from(count).unwrap_or(0);
            self.file_num = self.file_num.saturating_sub(back);
            self.read_size = MAX_BLOCK_SIZE;
        } else if op == MTREW {
            self.file_num = 0;
            self.read_size = MAX_BLOCK_SIZE;
        }
        Ok(())
    }

    fn read_once_retry_eintr(&mut self) -> io::Result<usize> {
        loop {
            match self
                .backend
                .read_once(&mut self.read_buffer[..self.read_size])
            {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => return other,
            }
        }
    }
}

impl<B: TapeBackend> MediaDevice for TapeCore<B> {
    fn device_label(&self) -> &str {
        &self.device_path
    }

    fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
        if self.read_buffer.is_empty() {
            self.read_buffer.resize(MAX_BLOCK_SIZE, 0);
        }
        loop {
            let before = self.status()?;
            match self.read_once_retry_eintr() {
                Ok(n) if n > 0 => {
                    // Bootstrap with MAX_BLOCK_SIZE, then shrink to verified archive record size
                    // to avoid SCSI short-record sense traffic. Reset on archive_end so a
                    // following archive with a larger block size still fits.
                    let should_probe = self.read_size == MAX_BLOCK_SIZE
                        || (n >= FIXED_HEADER_SIZE
                            && self.read_buffer[OFF_CHANNEL_TYPE] == ChannelType::ArchiveEnd as u8);
                    if should_probe
                        && let Ok((hdr, _)) = verify_record_integrity(&self.read_buffer[..n])
                    {
                        self.read_size = if hdr.channel_type == ChannelType::ArchiveEnd {
                            MAX_BLOCK_SIZE
                        } else {
                            hdr.record_size()
                        };
                    }
                    return Ok(RecordEvent::Record {
                        data: self.read_buffer[..n].to_vec(),
                        file_num: self.file_num,
                        source_name: self.device_path.clone(),
                    });
                }
                Ok(_) => {
                    let after = self.status()?;
                    if after.eod() {
                        return Ok(RecordEvent::End);
                    }
                    let fnum = self.file_num;
                    self.file_num += 1;
                    return Ok(RecordEvent::Filemark {
                        file_num: fnum,
                        source_name: self.device_path.clone(),
                    });
                }
                Err(err) => {
                    if err.raw_os_error() != Some(libc::EIO) {
                        return Err(MediaError::io(&self.device_path, "read", err));
                    }
                    let after_read = self.status()?;
                    if after_read.eod() {
                        return Ok(RecordEvent::End);
                    }
                    // EIO is not a filemark; advance past the unreadable block only if drive
                    // file/block counters confirm physical forward progress.
                    if before.fileno < 0
                        || before.blkno < 0
                        || after_read.fileno != before.fileno
                        || after_read.blkno < before.blkno
                    {
                        return Err(MediaError::io(
                            &self.device_path,
                            "read: unknown tape position",
                            io::Error::from_raw_os_error(libc::EIO),
                        ));
                    }
                    let after = if after_read.blkno == before.blkno {
                        self.space_fwd_records(1)?;
                        self.status()?
                    } else {
                        after_read
                    };
                    if after.fileno != before.fileno || after.blkno <= before.blkno {
                        return Err(MediaError::io(
                            &self.device_path,
                            "read: cannot advance past unreadable block",
                            io::Error::from_raw_os_error(libc::EIO),
                        ));
                    }
                    neotape_core::common::write_diagnostic(&format!(
                        "neotape: unreadable tape record at file {} block {}; resumed at block {}",
                        before.fileno, before.blkno, after.blkno
                    ));
                }
            }
        }
    }

    fn write_record(&mut self, data: &[u8]) -> Result<(), MediaError> {
        if data.is_empty() {
            return Err(MediaError::io(
                &self.device_path,
                "empty record",
                io::Error::from_raw_os_error(libc::EINVAL),
            ));
        }
        let written = loop {
            match self.backend.write_once(data) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => break other,
            }
        }
        .map_err(|e| MediaError::io(&self.device_path, "write_record", e))?;
        // One write(2) syscall writes one physical tape record; never retry a short write.
        if written != data.len() {
            return Err(MediaError::io(
                &self.device_path,
                "short record write",
                io::Error::from_raw_os_error(libc::EIO),
            ));
        }
        Ok(())
    }

    fn write_filemark(&mut self, count: i32) -> Result<(), MediaError> {
        self.do_mtop(MTWEOF, count)
    }

    fn rewind(&mut self) -> Result<(), MediaError> {
        self.do_mtop(MTREW, 1)
    }

    fn space_to_eod(&mut self) -> Result<(), MediaError> {
        match self.do_mtop(MTEOM, 1) {
            Ok(()) => Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::EIO) => {
                if self.status()?.eod() {
                    Ok(())
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn space_fwd_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
        self.do_mtop(MTFSF, count)
    }

    fn space_back_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
        self.do_mtop(MTBSF, count)
    }

    fn space_fwd_records(&mut self, count: i32) -> Result<(), MediaError> {
        self.do_mtop(MTFSR, count)
    }

    fn space_back_records(&mut self, count: i32) -> Result<(), MediaError> {
        self.do_mtop(MTBSR, count)
    }

    fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
        self.do_mtop(MTSETBLK, 0)
    }

    fn status(&self) -> Result<TapeStatus, MediaError> {
        self.backend
            .iocget()
            .map_err(|e| MediaError::io(&self.device_path, "status", e))
    }

    fn eject(&mut self) -> Result<(), MediaError> {
        self.do_mtop(MTOFFL, 1)
    }
}

/// Linux `st` character tape device backend.
#[derive(Debug)]
pub struct LinuxTapeDevice(TapeCore<OsTapeFd>);

impl LinuxTapeDevice {
    /// Open a Linux tape character device with `O_NONBLOCK` and verify `S_ISCHR`.
    pub fn open(path: &Path, read_write: bool) -> Result<Self, MediaError> {
        let label = path.to_string_lossy().into_owned();
        let file = OpenOptions::new()
            .read(true)
            .write(read_write)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| MediaError::io(&label, "open", e))?;
        let meta = file
            .metadata()
            .map_err(|e| MediaError::io(&label, "fstat", e))?;
        if !meta.file_type().is_char_device() {
            return Err(MediaError::io(
                &label,
                "not a character device",
                io::Error::from_raw_os_error(libc::ENOTTY),
            ));
        }
        Ok(Self(TapeCore::new(OsTapeFd(file), label)))
    }

    /// Clear `O_NONBLOCK` so subsequent reads and writes block normally.
    pub fn set_blocking(&self) -> Result<(), MediaError> {
        clear_nonblock(self.0.backend.0.as_raw_fd())
            .map_err(|e| MediaError::io(&self.0.device_path, "fcntl", e))
    }
}

impl MediaDevice for LinuxTapeDevice {
    fn device_label(&self) -> &str {
        self.0.device_label()
    }

    fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
        self.0.read_record()
    }

    fn write_record(&mut self, data: &[u8]) -> Result<(), MediaError> {
        self.0.write_record(data)
    }

    fn write_filemark(&mut self, count: i32) -> Result<(), MediaError> {
        self.0.write_filemark(count)
    }

    fn rewind(&mut self) -> Result<(), MediaError> {
        self.0.rewind()
    }

    fn space_to_eod(&mut self) -> Result<(), MediaError> {
        self.0.space_to_eod()
    }

    fn space_fwd_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
        self.0.space_fwd_filemarks(count)
    }

    fn space_back_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
        self.0.space_back_filemarks(count)
    }

    fn space_fwd_records(&mut self, count: i32) -> Result<(), MediaError> {
        self.0.space_fwd_records(count)
    }

    fn space_back_records(&mut self, count: i32) -> Result<(), MediaError> {
        self.0.space_back_records(count)
    }

    fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
        self.0.set_variable_block_mode()
    }

    fn status(&self) -> Result<TapeStatus, MediaError> {
        self.0.status()
    }

    fn eject(&mut self) -> Result<(), MediaError> {
        self.0.eject()
    }

    fn hardware_status(&self) -> Option<DriveHardwareStatus> {
        Some(query_tape_hardware_status(self.0.backend.0.as_raw_fd()))
    }
}

/// High-level record reader abstracting over tape devices, spool directories, and test mocks.
#[derive(Debug)]
pub struct RecordReader {
    device: Box<dyn MediaDevice>,
    ended: bool,
}

impl RecordReader {
    /// Open a read-only `MediaSource` (tape or spool), returning any non-fatal open warnings.
    pub fn open_with_warnings(source: &MediaSource) -> Result<(Self, Vec<String>), MediaError> {
        let mut warnings = Vec::new();
        let device: Box<dyn MediaDevice> = match source {
            MediaSource::Tape(path) => {
                let mut tape = LinuxTapeDevice::open(path, false)?;
                tape.set_blocking()?;
                if let Err(err) = tape.set_variable_block_mode() {
                    warnings.push(format!("variable block mode unavailable: {err}"));
                }
                Box::new(tape)
            }
            MediaSource::Spool(path) => {
                let (spool, spool_warnings) = SpoolReader::open_with_warnings(path)?;
                warnings.extend(spool_warnings);
                Box::new(spool)
            }
        };
        Ok((
            Self {
                device,
                ended: false,
            },
            warnings,
        ))
    }

    /// Open a read-only `MediaSource` and emit any open warnings to stderr.
    pub fn open(source: &MediaSource) -> Result<Self, MediaError> {
        let (reader, warnings) = Self::open_with_warnings(source)?;
        for warning in warnings {
            neotape_core::common::write_diagnostic(&format!("neotape: warning: {warning}"));
        }
        Ok(reader)
    }

    /// Construct a `RecordReader` around any `MediaDevice` (such as a mock tape device).
    #[must_use]
    pub fn from_device(device: Box<dyn MediaDevice>) -> Self {
        Self {
            device,
            ended: false,
        }
    }

    /// Read the next `RecordEvent`, latching at `RecordEvent::End`.
    pub fn next_record(&mut self) -> Result<RecordEvent, MediaError> {
        if self.ended {
            return Ok(RecordEvent::End);
        }
        let event = self.device.read_record()?;
        if matches!(event, RecordEvent::End) {
            self.ended = true;
        }
        Ok(event)
    }

    /// Skip forward across `count` filemarks (`MTFSF` on tape, O(1) index jump on spool).
    /// Latches at `RecordEvent::End` cleanly if EOD is reached.
    pub fn skip_files(&mut self, mut count: u64) -> Result<(), MediaError> {
        // Linux `st` encodes `MTFSF` into a 24-bit signed SCSI `SPACE` count (`0x7F_FFFF` max),
        // so clamp every step to avoid truncating or inverting large counts on tape drives.
        const MAX_MTFSF_STEP: u64 = 0x7F_FFFF;
        while count > 0 && !self.ended {
            let step = i32::try_from(count.min(MAX_MTFSF_STEP)).expect("clamped to 24-bit signed");
            if let Err(err) = self.device.space_fwd_filemarks(step) {
                if self.device.status()?.eod() {
                    self.ended = true;
                    return Ok(());
                }
                return Err(err);
            }
            count -= u64::try_from(step).expect("positive");
            if count > 0 && self.device.status()?.eod() {
                self.ended = true;
                break;
            }
        }
        Ok(())
    }

    /// Skip to the start of the next tape file (forward space one filemark).
    pub fn skip_file(&mut self) -> Result<(), MediaError> {
        self.skip_files(1)
    }

    /// Query the underlying device status.
    pub fn status(&self) -> Result<TapeStatus, MediaError> {
        self.device.status()
    }

    /// Rewind and eject/offline the underlying tape cartridge (`MTOFFL`).
    pub fn eject(&mut self) -> Result<(), MediaError> {
        self.device.eject()
    }

    /// Probe backward after a multi-file forward skip overshot into EOD or a foreign archive,
    /// returning `target_uid`'s `archive_end` record if one was skipped over and latching
    /// the reader at `End`.
    pub fn probe_skipped_archive_end(
        &mut self,
        target_uid: &[u8; 32],
        max_steps: u64,
    ) -> Result<Option<Vec<u8>>, MediaError> {
        let found = self
            .device
            .probe_skipped_archive_end(target_uid, max_steps)?;
        self.ended = true;
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ioctl::{GMT_EOD, GMT_ONLINE};
    use std::collections::VecDeque;

    #[derive(Debug)]
    struct MockTape {
        label: String,
        events: VecDeque<Result<RecordEvent, MediaError>>,
        status_eod: bool,
        fileno: i32,
        skipped_files: usize,
    }

    impl MockTape {
        fn new(events: Vec<Result<RecordEvent, MediaError>>) -> Self {
            Self {
                label: "mock:/dev/nst0".to_owned(),
                events: events.into(),
                status_eod: false,
                fileno: 0,
                skipped_files: 0,
            }
        }
    }

    impl MediaDevice for MockTape {
        fn device_label(&self) -> &str {
            &self.label
        }

        fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
            match self.events.pop_front() {
                Some(Ok(RecordEvent::End)) | None => {
                    self.status_eod = true;
                    Ok(RecordEvent::End)
                }
                Some(Ok(ev)) => Ok(ev),
                Some(Err(e)) => Err(e),
            }
        }

        fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
            Ok(())
        }

        fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }

        fn rewind(&mut self) -> Result<(), MediaError> {
            self.fileno = 0;
            Ok(())
        }

        fn space_to_eod(&mut self) -> Result<(), MediaError> {
            self.status_eod = true;
            Ok(())
        }

        fn space_fwd_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
            self.skipped_files += usize::try_from(count.max(0)).unwrap_or(0);
            while let Some(ev) = self.events.pop_front() {
                if matches!(ev, Ok(RecordEvent::Filemark { .. })) {
                    self.fileno += 1;
                    return Ok(());
                }
            }
            self.status_eod = true;
            Err(MediaError::io(
                &self.label,
                "ioctl",
                io::Error::from_raw_os_error(libc::EIO),
            ))
        }

        fn space_back_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }

        fn space_fwd_records(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }

        fn space_back_records(&mut self, _count: i32) -> Result<(), MediaError> {
            Ok(())
        }

        fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
            Ok(())
        }

        fn status(&self) -> Result<TapeStatus, MediaError> {
            let mut gstat = GMT_ONLINE;
            if self.status_eod {
                gstat |= GMT_EOD;
            }
            Ok(TapeStatus {
                gstat,
                fileno: self.fileno,
                ..TapeStatus::default()
            })
        }
    }

    #[test]
    fn record_reader_skips_file_and_handles_eod_gracefully() {
        let mock = MockTape::new(vec![
            Ok(RecordEvent::Record {
                data: b"prefix-tar-block".to_vec(),
                file_num: 0,
                source_name: "mock".to_owned(),
            }),
            Ok(RecordEvent::Filemark {
                file_num: 0,
                source_name: "mock".to_owned(),
            }),
            Ok(RecordEvent::Record {
                data: b"neotape-frame".to_vec(),
                file_num: 1,
                source_name: "mock".to_owned(),
            }),
            Ok(RecordEvent::End),
        ]);
        let mut reader = RecordReader::from_device(Box::new(mock));
        let first = reader.next_record().unwrap();
        assert!(matches!(first, RecordEvent::Record { file_num: 0, .. }));
        reader.skip_file().unwrap();
        let second = reader.next_record().unwrap();
        assert!(matches!(second, RecordEvent::Record { file_num: 1, .. }));
        // Skipping past last file without trailing filemark lands on EOD cleanly.
        reader.skip_file().unwrap();
        assert_eq!(reader.next_record().unwrap(), RecordEvent::End);
        // Subsequent reads remain latched at End.
        assert_eq!(reader.next_record().unwrap(), RecordEvent::End);
    }

    #[derive(Debug)]
    enum FakeReadStep {
        Data(Vec<u8>),
        Eintr,
        Eio { advance_blk: bool, set_eod: bool },
        Eof { set_eod: bool },
    }

    #[derive(Debug, Default)]
    struct FakeTapeBackend {
        reads: VecDeque<FakeReadStep>,
        writes: VecDeque<io::Result<usize>>,
        mtop_results: VecDeque<(libc::c_short, io::Result<()>, bool)>,
        status: TapeStatus,
        fsr_advances: bool,
        fsr_calls: usize,
        last_read_buf_len: usize,
    }

    impl TapeBackend for FakeTapeBackend {
        fn read_once(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.last_read_buf_len = buf.len();
            match self.reads.pop_front() {
                Some(FakeReadStep::Data(data)) => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    self.status.blkno += 1;
                    Ok(n)
                }
                Some(FakeReadStep::Eintr) => Err(io::Error::from_raw_os_error(libc::EINTR)),
                Some(FakeReadStep::Eio {
                    advance_blk,
                    set_eod,
                }) => {
                    if advance_blk {
                        self.status.blkno += 1;
                    }
                    if set_eod {
                        self.status.gstat |= GMT_EOD;
                    }
                    Err(io::Error::from_raw_os_error(libc::EIO))
                }
                Some(FakeReadStep::Eof { set_eod }) => {
                    if set_eod {
                        self.status.gstat |= GMT_EOD;
                    } else {
                        self.status.fileno += 1;
                        self.status.blkno = 0;
                    }
                    Ok(0)
                }
                None => {
                    self.status.gstat |= GMT_EOD;
                    Ok(0)
                }
            }
        }

        fn write_once(&mut self, data: &[u8]) -> io::Result<usize> {
            self.writes.pop_front().unwrap_or(Ok(data.len()))
        }

        fn mtop(&mut self, op: libc::c_short, count: i32) -> io::Result<()> {
            if op == MTFSR {
                self.fsr_calls += 1;
                if self.fsr_advances {
                    self.status.blkno += count;
                }
                return Ok(());
            }
            if let Some((expected_op, res, set_eod)) = self.mtop_results.pop_front() {
                assert_eq!(op, expected_op);
                if set_eod {
                    self.status.gstat |= GMT_EOD;
                }
                return res;
            }
            Ok(())
        }

        fn iocget(&self) -> io::Result<TapeStatus> {
            Ok(self.status)
        }
    }

    #[test]
    fn tape_core_eio_recovery_short_write_eintr_blocksize_reset_and_eod() {
        use neotape_core::format::{
            ArchiveEndSideband, FLAG_END, FLAG_SIDEBAND, PayloadKind, build_record,
            chain_archive_digest_step, default_header_template,
        };

        let mut h1 = default_header_template(
            PayloadKind::Raw,
            4,
            "tape-core-test".to_owned(),
            [0x55u8; 32],
            [0u8; 32],
            1_718_400_000,
        );
        h1.flags = FLAG_END;
        let (r1, lh1, _) =
            build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, b"rec-1", None).unwrap();
        let mut h2 = h1;
        h2.channel_type = ChannelType::ArchiveEnd;
        h2.slice_seq_num = 0;
        h2.global_frame_seq_num = 2;
        h2.channel_frame_seq_num = 0;
        h2.flags = FLAG_END | FLAG_SIDEBAND;
        h2.sideband_data = ArchiveEndSideband {
            total_slices: 1,
            total_content_bytes: 5,
            archive_digest: chain_archive_digest_step(&[0u8; 32], &lh1),
        }
        .encode();
        let (r2, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h2, &[], None).unwrap();

        // 1. EINTR retry, EIO skip via MTFSR(1), filemark handling, EIO already-advanced
        //    skip, block-size shrink to 4 KiB and reset to MAX_BLOCK_SIZE on archive_end,
        //    and EIO-at-EOD -> End.
        let fake = FakeTapeBackend {
            reads: VecDeque::from([
                FakeReadStep::Eintr,
                FakeReadStep::Eio {
                    advance_blk: false,
                    set_eod: false,
                },
                FakeReadStep::Data(r1.clone()),
                FakeReadStep::Eof { set_eod: false },
                FakeReadStep::Eio {
                    advance_blk: true,
                    set_eod: false,
                },
                FakeReadStep::Data(r2.clone()),
                FakeReadStep::Eio {
                    advance_blk: false,
                    set_eod: true,
                },
            ]),
            writes: VecDeque::from([
                Err(io::Error::from_raw_os_error(libc::EINTR)),
                Ok(4096),
                Ok(1024), // short write must fail immediately with EIO
            ]),
            mtop_results: VecDeque::from([
                (
                    MTEOM,
                    Err(io::Error::from_raw_os_error(libc::EIO)),
                    true, // EIO at EOD treated as success
                ),
                (
                    MTEOM,
                    Err(io::Error::from_raw_os_error(libc::EIO)),
                    false, // EIO without EOD stays error
                ),
            ]),
            status: TapeStatus {
                gstat: GMT_ONLINE,
                fileno: 0,
                blkno: 0,
                ..TapeStatus::default()
            },
            fsr_advances: true,
            fsr_calls: 0,
            last_read_buf_len: 0,
        };
        let mut core = TapeCore::new(fake, "/dev/mock0".to_owned());

        // Write EINTR retries and succeeds; short write fails with EIO; empty write fails EINVAL.
        core.write_record(&r1).unwrap();
        assert_eq!(
            core.write_record(&r1).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        assert_eq!(
            core.write_record(&[]).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );

        // First read retries EINTR, skips stuck EIO via MTFSR(1), shrinks read_size to 4096.
        assert!(matches!(core.read_record().unwrap(), RecordEvent::Record { ref data, file_num: 0, .. } if data == &r1));
        assert_eq!(core.backend.fsr_calls, 1);
        assert_eq!(core.read_size, 4096);

        // Filemark increments file_num.
        assert!(matches!(
            core.read_record().unwrap(),
            RecordEvent::Filemark { file_num: 0, .. }
        ));

        // Second read uses 4096 buffer, skips drive-advanced EIO without MTFSR, resets to MAX_BLOCK_SIZE.
        assert!(matches!(core.read_record().unwrap(), RecordEvent::Record { ref data, file_num: 1, .. } if data == &r2));
        assert_eq!(core.backend.last_read_buf_len, 4096);
        assert_eq!(core.backend.fsr_calls, 1);
        assert_eq!(core.read_size, MAX_BLOCK_SIZE);

        // EIO at EOD returns End cleanly.
        assert_eq!(core.read_record().unwrap(), RecordEvent::End);

        // space_to_eod: EIO with EOD -> Ok; EIO without EOD -> Err.
        core.backend.status.gstat = GMT_ONLINE;
        core.space_to_eod().unwrap();
        core.backend.status.gstat = GMT_ONLINE;
        assert!(core.space_to_eod().is_err());
    }

    #[test]
    fn tape_core_rejects_stuck_eio_and_unknown_position() {
        // Stuck EIO where MTFSR does NOT advance blkno must fail with EIO (never spin).
        let stuck = FakeTapeBackend {
            reads: VecDeque::from([FakeReadStep::Eio {
                advance_blk: false,
                set_eod: false,
            }]),
            status: TapeStatus {
                gstat: GMT_ONLINE,
                fileno: 0,
                blkno: 5,
                ..TapeStatus::default()
            },
            fsr_advances: false,
            ..FakeTapeBackend::default()
        };
        let mut stuck_core = TapeCore::new(stuck, "/dev/stuck".to_owned());
        assert_eq!(
            stuck_core.read_record().unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );

        // Unknown tape position (fileno < 0) on EIO must fail with EIO.
        let unknown_pos = FakeTapeBackend {
            reads: VecDeque::from([FakeReadStep::Eio {
                advance_blk: false,
                set_eod: false,
            }]),
            status: TapeStatus {
                gstat: GMT_ONLINE,
                fileno: -1,
                blkno: -1,
                ..TapeStatus::default()
            },
            fsr_advances: true,
            ..FakeTapeBackend::default()
        };
        let mut unknown_core = TapeCore::new(unknown_pos, "/dev/unknown".to_owned());
        assert_eq!(
            unknown_core.read_record().unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
    }

    #[test]
    fn tape_core_eject_issues_mtoffl() {
        let fake = FakeTapeBackend {
            mtop_results: VecDeque::from([(MTOFFL, Ok(()), false)]),
            status: TapeStatus {
                gstat: GMT_ONLINE,
                ..TapeStatus::default()
            },
            ..FakeTapeBackend::default()
        };
        let mut core = TapeCore::new(fake, "/dev/mock0".to_owned());
        core.eject().unwrap();
        assert!(core.backend.mtop_results.is_empty());
    }

    #[test]
    fn record_reader_clamps_mtfsf_step_to_24bit_scsi_space_limit() {
        #[derive(Debug, Default)]
        struct StepRecorder {
            steps: std::sync::Arc<std::sync::Mutex<Vec<i32>>>,
        }
        impl MediaDevice for StepRecorder {
            fn device_label(&self) -> &'static str {
                "step-recorder"
            }
            fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
                Ok(RecordEvent::End)
            }
            fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
                Ok(())
            }
            fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
                Ok(())
            }
            fn rewind(&mut self) -> Result<(), MediaError> {
                Ok(())
            }
            fn space_to_eod(&mut self) -> Result<(), MediaError> {
                Ok(())
            }
            fn space_fwd_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
                self.steps.lock().unwrap().push(count);
                Ok(())
            }
            fn space_back_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
                Ok(())
            }
            fn space_fwd_records(&mut self, _count: i32) -> Result<(), MediaError> {
                Ok(())
            }
            fn space_back_records(&mut self, _count: i32) -> Result<(), MediaError> {
                Ok(())
            }
            fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
                Ok(())
            }
            fn status(&self) -> Result<TapeStatus, MediaError> {
                Ok(TapeStatus {
                    gstat: GMT_ONLINE,
                    ..TapeStatus::default()
                })
            }
        }
        let steps = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut rr = RecordReader::from_device(Box::new(StepRecorder {
            steps: std::sync::Arc::clone(&steps),
        }));
        rr.skip_files(0x0100_0005).unwrap();
        let recorded = steps.lock().unwrap().clone();
        assert_eq!(recorded, vec![0x7F_FFFF, 0x7F_FFFF, 7]);
    }
}
