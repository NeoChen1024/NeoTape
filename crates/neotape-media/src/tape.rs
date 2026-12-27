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
    MTBSF, MTBSR, MTEOM, MTFSF, MTFSR, MTREW, MTSETBLK, MTWEOF, TapeStatus, clear_nonblock,
    mt_iocget, mt_ioctop,
};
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
}

/// Linux `st` character tape device backend.
#[derive(Debug)]
pub struct LinuxTapeDevice {
    file: File,
    device_path: String,
    file_num: u64,
    read_size: usize,
    read_buffer: Vec<u8>,
}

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
        Ok(Self {
            file,
            device_path: label,
            file_num: 0,
            read_size: MAX_BLOCK_SIZE,
            read_buffer: Vec::new(),
        })
    }

    /// Clear `O_NONBLOCK` so subsequent reads and writes block normally.
    pub fn set_blocking(&self) -> Result<(), MediaError> {
        clear_nonblock(self.file.as_raw_fd())
            .map_err(|e| MediaError::io(&self.device_path, "fcntl", e))
    }

    fn do_mtop(&mut self, op: libc::c_short, count: i32) -> Result<(), MediaError> {
        mt_ioctop(self.file.as_raw_fd(), op, count)
            .map_err(|e| MediaError::io(&self.device_path, "ioctl", e))?;
        if op == MTFSF && count > 0 {
            self.file_num = self
                .file_num
                .saturating_add(u64::try_from(count).unwrap_or(0));
        } else if op == MTBSF && count > 0 {
            let back = u64::try_from(count).unwrap_or(0);
            self.file_num = self.file_num.saturating_sub(back);
        } else if op == MTREW {
            self.file_num = 0;
        }
        Ok(())
    }

    fn read_once_retry_eintr(&mut self) -> io::Result<usize> {
        loop {
            match self.file.read(&mut self.read_buffer[..self.read_size]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => return other,
            }
        }
    }
}

impl MediaDevice for LinuxTapeDevice {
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
                    eprintln!(
                        "neotape: unreadable tape record at file {} block {}; resumed at block {}",
                        before.fileno, before.blkno, after.blkno
                    );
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
            match self.file.write(data) {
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
        mt_iocget(self.file.as_raw_fd()).map_err(|e| MediaError::io(&self.device_path, "status", e))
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
            eprintln!("neotape: warning: {warning}");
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

    /// Skip to the start of the next tape file (forward space one filemark).
    pub fn skip_file(&mut self) -> Result<(), MediaError> {
        if self.ended {
            return Ok(());
        }
        if let Err(err) = self.device.space_fwd_filemarks(1) {
            if self.device.status()?.eod() {
                self.ended = true;
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }

    /// Query the underlying device status.
    pub fn status(&self) -> Result<TapeStatus, MediaError> {
        self.device.status()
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
}
