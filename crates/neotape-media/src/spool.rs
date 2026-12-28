//! Spool directory backend (`docs/spec/06-spool-dir.md`): 8.3 `NTnnnnnn.NTS` grammar,
//! direct `.NTS` writes with partial-record recovery, and virtual tape reader/writer.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use neotape_core::format::{
    ChannelType, FIXED_HEADER_SIZE, FrameHeader, MAX_BLOCK_SIZE, decode_header, has_frame_magic,
    parse_common_prefix, raw_header_channel_frame_seq, verify_record_integrity,
};

use crate::ioctl::{GMT_BOT, GMT_EOD, GMT_ONLINE, TapeStatus};
use crate::tape::{MediaDevice, MediaError, RecordEvent};

/// Maximum numeric tape-file ordinal representable in 8.3 `NT<1..6 digits>.NTS`.
pub const MAX_SPOOL_FILE_NUM: u64 = 999_999;

/// Format the canonical uppercase 8.3 spool filename `NTnnnnnn.NTS`.
#[must_use]
pub fn spool_final_path(root: &Path, file_num: u64) -> PathBuf {
    root.join(format!("NT{file_num:06}.NTS"))
}

/// Format the pending temporary spool filename `NTnnnnnn.TMP`.
#[must_use]
pub fn spool_temp_path(root: &Path, file_num: u64) -> PathBuf {
    root.join(format!("NT{file_num:06}.TMP"))
}

/// Parse an 8.3 spool tape-file number (`NT` + 1..=6 ASCII digits + `.NTS`, case-insensitive).
#[must_use]
pub fn spool_file_number(path: &Path) -> Option<u64> {
    let raw = path.file_name()?.to_str()?;
    let upper = raw.to_ascii_uppercase();
    if upper.len() < 7 || upper.len() > 12 {
        return None;
    }
    let inner = upper.strip_prefix("NT")?.strip_suffix(".NTS")?;
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    inner.parse::<u64>().ok()
}

/// Return `true` if `path` matches the temporary spool filename grammar (`NT<digits>.TMP`).
#[must_use]
pub fn is_spool_temp_name(path: &Path) -> bool {
    let Some(raw) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let upper = raw.to_ascii_uppercase();
    if upper.len() < 7 || upper.len() > 12 {
        return false;
    }
    upper
        .strip_prefix("NT")
        .and_then(|s| s.strip_suffix(".TMP"))
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Result of scanning a spool directory for numerically ordered `NT*.NTS` files.
#[derive(Debug, Clone)]
pub struct SpoolScan {
    pub files: Vec<(u64, PathBuf)>,
    pub warnings: Vec<String>,
}

/// Enumerate and numerically sort `NT*.NTS` files in `root`.
///
/// Rejects missing directories and duplicate numeric file numbers (such as `NT1.NTS` and
/// `NT000001.NTS`).
pub fn scan_spool_files(root: &Path) -> Result<SpoolScan, MediaError> {
    if !root.is_dir() {
        return Err(MediaError::InvalidSpool(format!(
            "spool directory does not exist: {}",
            root.display()
        )));
    }
    let mut numbered = Vec::new();
    let entries = fs::read_dir(root)
        .map_err(|e| MediaError::io(root.display().to_string(), "read_dir", e))?;
    for entry_res in entries {
        let entry = entry_res
            .map_err(|e| MediaError::io(root.display().to_string(), "read_dir", e))?;
        let path = entry.path();
        if !entry
            .file_type()
            .map_err(|e| MediaError::io(path.display().to_string(), "file_type", e))?
            .is_file()
        {
            continue;
        }
        if let Some(num) = spool_file_number(&path) {
            numbered.push((num, path));
        }
    }
    numbered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut warnings = Vec::new();
    for pair in numbered.windows(2) {
        let (prev_num, prev_path) = &pair[0];
        let (cur_num, cur_path) = &pair[1];
        if prev_num == cur_num {
            return Err(MediaError::DuplicateSpoolFile {
                number: *cur_num,
                first: prev_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                second: cur_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            });
        }
        if cur_num - prev_num > 1 {
            warnings.push(format!(
                "missing spool file numbers between {prev_num} and {cur_num}"
            ));
        }
    }
    Ok(SpoolScan {
        files: numbered,
        warnings,
    })
}

/// Read the first 512 bytes of a spool file and return raw header bytes (`None` if empty).
pub fn read_spool_file_prefix(path: &Path) -> Result<Vec<u8>, MediaError> {
    let mut file = File::open(path)
        .map_err(|e| MediaError::io(path.display().to_string(), "open", e))?;
    let mut buf = vec![0u8; FIXED_HEADER_SIZE];
    let got = read_full_or_eof(&mut file, &mut buf, path)?;
    buf.truncate(got);
    Ok(buf)
}

/// Read and decode the leading 512-byte Frame Header from a spool file.
pub fn read_spool_file_header(path: &Path) -> Result<FrameHeader, MediaError> {
    let buf = read_spool_file_prefix(path)?;
    if buf.len() < FIXED_HEADER_SIZE {
        return Err(MediaError::InvalidSpool(format!(
            "short header read from {}",
            path.display()
        )));
    }
    Ok(decode_header(&buf)?)
}

fn read_full_or_eof(file: &mut File, buf: &mut [u8], path: &Path) -> Result<usize, MediaError> {
    let mut done = 0;
    while done < buf.len() {
        match file.read(&mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(MediaError::io(path.display().to_string(), "read", e)),
        }
    }
    Ok(done)
}

/// Virtual tape reader backed by a spool directory (`NT*.NTS`).
#[derive(Debug)]
pub struct SpoolReader {
    label: String,
    files: Vec<(u64, PathBuf)>,
    index: usize,
    current_file: Option<File>,
    file_num: u64,
    block_size: usize,
    /// Last confirmed NeoTape record size in this spool, used as a safe fallback if the
    /// first 12 bytes of a later tape file are corrupted (avoiding an 8 MiB over-read).
    prev_block_size: usize,
}

impl SpoolReader {
    /// Open a spool directory for reading, returning any file-number gap warnings.
    pub fn open_with_warnings(root: &Path) -> Result<(Self, Vec<String>), MediaError> {
        let scan = scan_spool_files(root)?;
        let mut reader = Self {
            label: root.display().to_string(),
            files: scan.files,
            index: 0,
            current_file: None,
            file_num: 0,
            block_size: 0,
            prev_block_size: 0,
        };
        reader.open_file(0)?;
        Ok((reader, scan.warnings))
    }

    /// Open a spool directory for reading, printing gap warnings to stderr.
    pub fn open(root: &Path) -> Result<Self, MediaError> {
        let (reader, warnings) = Self::open_with_warnings(root)?;
        for w in warnings {
            neotape_core::common::write_diagnostic(&format!("neotape: warning: {w}"));
        }
        Ok(reader)
    }

    fn open_file(&mut self, index: usize) -> Result<(), MediaError> {
        self.current_file = None;
        self.index = index.min(self.files.len());
        if self.index >= self.files.len() {
            return Ok(());
        }
        let (num, ref path) = self.files[self.index];
        let file = File::open(path)
            .map_err(|e| MediaError::io(path.display().to_string(), "open", e))?;
        self.file_num = num;
        self.current_file = Some(file);
        Ok(())
    }

    fn end_of_file(&mut self) -> Result<RecordEvent, MediaError> {
        let source_name = self.files[self.index]
            .1
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let file_num = self.file_num;
        // Re-detect the record size at the start of every tape file so a damaged archive_end
        // never mis-frames a following appended archive with a different block size, while
        // retaining `prev_block_size` as a fallback if bytes 0..12 of the next file are damaged.
        if self.block_size != 0 {
            self.prev_block_size = self.block_size;
        }
        self.block_size = 0;
        self.open_file(self.index + 1)?;
        Ok(RecordEvent::Filemark {
            file_num,
            source_name,
        })
    }

    /// A tape file holds consecutive frames of one channel, so a record of `rec_size` bytes at
    /// `file_off` starts on a record boundary and has `channel_frame_seq_num` greater than its
    /// 0-based index. Nested `.NTS` files embedded inside a BOT bundle or archive payload restart
    /// at 1 and fail this check.
    fn possible_at(header: &[u8], file_off: u64, rec_size: usize) -> bool {
        let size = u64::try_from(rec_size).expect("usize fits in u64");
        file_off.is_multiple_of(size)
            && raw_header_channel_frame_seq(header).is_some_and(|seq| seq > file_off / size)
    }

    /// Return `(off, rec_size)` of the first cryptographically verified NeoTape record strictly
    /// after `base` inside `data` whose absolute file offset `base + off` is aligned to `rec_size`
    /// with a valid `channel_frame_seq_num` (handles damaged/zeroed leading regions of any size).
    fn verified_subsequent_record_size(
        data: &[u8],
        base: u64,
        file: &mut File,
        path: &Path,
    ) -> Result<Option<(usize, usize)>, MediaError> {
        let mut off = if base == 0 { 4096usize } else { 1024usize };
        while off + FIXED_HEADER_SIZE <= data.len() {
            if has_frame_magic(&data[off..])
                && let Ok((_, kib)) = parse_common_prefix(&data[off..])
            {
                let rec_size = usize::from(kib) * 1024;
                let file_off = base + u64::try_from(off).expect("usize fits in u64");
                if Self::possible_at(&data[off..], file_off, rec_size) {
                    let ok = if off.saturating_add(rec_size) <= data.len() {
                        verify_record_integrity(&data[off..off + rec_size]).is_ok()
                    } else {
                        file.seek(SeekFrom::Start(file_off))
                            .map_err(|e| MediaError::io(path.display().to_string(), "seek", e))?;
                        let mut rec = vec![0u8; rec_size];
                        read_full_or_eof(file, &mut rec, path)? == rec_size
                            && verify_record_integrity(&rec).is_ok()
                    };
                    if ok {
                        return Ok(Some((off, rec_size)));
                    }
                }
            }
            off += 1024;
        }
        Ok(None)
    }

    /// Resolve `self.block_size` while unframed (`self.block_size == 0`).
    /// Order: (1) header's declared size if verified and valid at `base`, (2) a verified subsequent
    /// record aligned in the file with valid `channel_frame_seq_num`, then at `base == 0` only:
    /// (3) an unverified second header at its own size with `ch_seq > 1`, (4) `prev_block_size`
    /// (or `own`), else unframed BOT prefix chunks.
    fn resolve_file_block_size(
        &mut self,
        buf: &[u8],
        got: usize,
        path: &Path,
    ) -> Result<Option<Vec<u8>>, MediaError> {
        let file = self.current_file.as_mut().expect("file open");
        // All seeks are relative to `base` (start of the current read). At `base > 0`, earlier
        // MAX_BLOCK_SIZE chunks had no usable record (either a large BOT file or a large damaged
        // prefix), so only verified records possible at their absolute file offset start framing.
        let base = file
            .stream_position()
            .map_err(|e| MediaError::io(path.display().to_string(), "seek", e))?
            - u64::try_from(got).expect("usize fits in u64");
        let own = if got == FIXED_HEADER_SIZE && has_frame_magic(buf) {
            parse_common_prefix(buf)
                .ok()
                .map(|(_, kib)| usize::from(kib) * 1024)
        } else {
            None
        };
        let prev = self.prev_block_size;
        let seek = |f: &mut File, pos: usize| {
            f.seek(SeekFrom::Start(
                base + u64::try_from(pos).expect("usize fits in u64"),
            ))
            .map_err(|e| MediaError::io(path.display().to_string(), "seek", e))
        };

        if let Some(cand) = own {
            let mut rec = vec![0u8; cand];
            rec[..FIXED_HEADER_SIZE].copy_from_slice(buf);
            let n = read_full_or_eof(file, &mut rec[FIXED_HEADER_SIZE..], path)?;
            if FIXED_HEADER_SIZE + n == cand
                && (base == 0 || Self::possible_at(&rec, base, cand))
                && verify_record_integrity(&rec).is_ok()
            {
                self.prev_block_size = cand;
                self.block_size = cand;
                return Ok(Some(rec));
            }
        }

        seek(file, 0)?;
        let mut data = vec![0u8; MAX_BLOCK_SIZE];
        let n = read_full_or_eof(file, &mut data, path)?;
        data.truncate(n);
        if let Some((off, rec_size)) =
            Self::verified_subsequent_record_size(&data, base, file, path)?
        {
            let first = if base == 0 { rec_size } else { off };
            seek(file, first)?;
            data.truncate(first);
            self.block_size = rec_size;
            self.prev_block_size = rec_size;
            return Ok(Some(data));
        }

        if base > 0 {
            seek(file, n)?;
            return Ok(Some(data));
        }

        // No verified subsequent record: accept the first offset whose header declares that exact
        // offset as its record size and has `channel_frame_seq_num > 1` (multiple-record damage
        // after an appended block-size change without matching multiples or nested `.NTS` files).
        if let Some(off) = (4096..=data.len().saturating_sub(FIXED_HEADER_SIZE))
            .step_by(1024)
            .find(|&off| {
                parse_common_prefix(&data[off..])
                    .is_ok_and(|(_, kib)| usize::from(kib) * 1024 == off)
                    && Self::possible_at(
                        &data[off..],
                        u64::try_from(off).expect("usize fits in u64"),
                        off,
                    )
            })
        {
            seek(file, off)?;
            data.truncate(off);
            self.block_size = off;
            self.prev_block_size = off;
            return Ok(Some(data));
        }

        let len = usize::try_from(
            file.metadata()
                .map_err(|e| MediaError::io(path.display().to_string(), "stat", e))?
                .len()
                .saturating_sub(base),
        )
        .unwrap_or(usize::MAX);
        let size = if own == Some(len) || prev == 0 {
            own
        } else {
            Some(prev)
        };
        if let Some(size) = size {
            seek(file, got)?;
            self.block_size = size;
            return Ok(None);
        }
        seek(file, n)?;
        Ok(Some(data))
    }
}

impl MediaDevice for SpoolReader {
    fn device_label(&self) -> &str {
        &self.label
    }

    fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
        if self.index >= self.files.len() {
            return Ok(RecordEvent::End);
        }
        let path = self.files[self.index].1.clone();
        let source_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let file_num = self.file_num;

        let mut buf = vec![0u8; FIXED_HEADER_SIZE];
        let got = {
            let file = self.current_file.as_mut().expect("file open while index < len");
            read_full_or_eof(file, &mut buf, &path)?
        };
        if got == 0 {
            return self.end_of_file();
        }

        if self.block_size == 0
            && let Some(data) = self.resolve_file_block_size(&buf, got, &path)?
        {
            return Ok(RecordEvent::Record {
                data,
                file_num,
                source_name,
            });
        }

        let size = self.block_size;
        if got < FIXED_HEADER_SIZE {
            neotape_core::common::write_diagnostic(&format!(
                "neotape: warning: ignoring partial record at the end of {source_name}"
            ));
            return self.end_of_file();
        }
        buf.resize(size, 0);
        let tail_got = {
            let file = self.current_file.as_mut().expect("file open");
            read_full_or_eof(file, &mut buf[FIXED_HEADER_SIZE..], &path)?
        };
        if FIXED_HEADER_SIZE + tail_got < size {
            neotape_core::common::write_diagnostic(&format!(
                "neotape: warning: ignoring partial record at the end of {source_name}"
            ));
            return self.end_of_file();
        }

        // `end_of_file()` resets `block_size` at tape-file boundaries (never mid-file).
        Ok(RecordEvent::Record {
            data: buf,
            file_num,
            source_name,
        })
    }

    fn write_record(&mut self, _data: &[u8]) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "write_record",
            io::Error::from_raw_os_error(libc::EROFS),
        ))
    }

    fn write_filemark(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "write_filemark",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn rewind(&mut self) -> Result<(), MediaError> {
        self.block_size = 0;
        self.prev_block_size = 0;
        self.open_file(0)
    }

    fn space_to_eod(&mut self) -> Result<(), MediaError> {
        self.open_file(self.files.len())
    }

    fn space_fwd_filemarks(&mut self, count: i32) -> Result<(), MediaError> {
        if count <= 0 {
            return Ok(());
        }
        // Reset cached block size so skipping over an archive boundary re-detects the next
        // archive's record size cleanly while preserving `prev_block_size` as a damage fallback.
        if self.block_size != 0 {
            self.prev_block_size = self.block_size;
        }
        self.block_size = 0;
        let step = usize::try_from(count).unwrap_or(0);
        self.open_file(self.index.saturating_add(step))
    }

    fn probe_skipped_archive_end(
        &mut self,
        target_uid: &[u8; 32],
        max_steps: u64,
    ) -> Result<Option<Vec<u8>>, MediaError> {
        let mut idx = self.index.min(self.files.len());
        let mut remaining = max_steps;
        while idx > 0 && remaining > 0 {
            idx -= 1;
            remaining -= 1;
            self.block_size = 0;
            self.open_file(idx)?;
            let Ok(RecordEvent::Record { data, .. }) = self.read_record() else {
                break;
            };
            let Ok((hdr, _)) = verify_record_integrity(&data) else {
                break;
            };
            if &hdr.archive_uid == target_uid {
                self.open_file(self.files.len())?;
                return Ok((hdr.channel_type == ChannelType::ArchiveEnd).then_some(data));
            }
        }
        self.open_file(self.files.len())?;
        Ok(None)
    }

    fn space_back_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "space_back_filemarks",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_fwd_records(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "space_fwd_records",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_back_records(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "space_back_records",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
        Ok(())
    }

    fn status(&self) -> Result<TapeStatus, MediaError> {
        let mut gstat = GMT_ONLINE;
        if self.index >= self.files.len() {
            gstat |= GMT_EOD;
        }
        Ok(TapeStatus {
            dsreg: i64::try_from(self.block_size).unwrap_or(0),
            gstat,
            fileno: i32::try_from(self.file_num).unwrap_or(i32::MAX),
            ..TapeStatus::default()
        })
    }
}

/// Virtual tape writer backed by a spool directory writing directly to `NTnnnnnn.NTS`.
///
/// Direct `.NTS` writes keep acknowledged records visible to readers even after an abrupt
/// process crash (`06-spool-dir.md#partial-records` allows readers to ignore partial tails).
#[derive(Debug)]
pub struct SpoolWriter {
    root: PathBuf,
    label: String,
    existing_final_files: usize,
    current_file_num: u64,
    current_path: Option<PathBuf>,
    file: Option<File>,
    current_records: u64,
    current_bytes: u64,
}

impl SpoolWriter {
    /// Create or open a spool directory for writing, starting after the highest existing file number.
    pub fn open(root: &Path) -> Result<Self, MediaError> {
        fs::create_dir_all(root)
            .map_err(|e| MediaError::io(root.display().to_string(), "create_dir_all", e))?;
        let scan = scan_spool_files(root)?;
        let next_num = scan.files.last().map_or(0, |(n, _)| n + 1);
        if next_num > MAX_SPOOL_FILE_NUM {
            return Err(MediaError::InvalidSpool(format!(
                "spool file number {next_num} exceeds 6-digit maximum ({MAX_SPOOL_FILE_NUM})"
            )));
        }
        Ok(Self {
            root: root.to_path_buf(),
            label: root.display().to_string(),
            existing_final_files: scan.files.len(),
            current_file_num: next_num,
            current_path: None,
            file: None,
            current_records: 0,
            current_bytes: 0,
        })
    }

    fn ensure_current_file(&mut self) -> Result<&mut File, MediaError> {
        if self.file.is_none() {
            if self.current_file_num > MAX_SPOOL_FILE_NUM {
                return Err(MediaError::InvalidSpool(format!(
                    "spool file number {} exceeds 6-digit maximum ({MAX_SPOOL_FILE_NUM})",
                    self.current_file_num
                )));
            }
            let path = spool_final_path(&self.root, self.current_file_num);
            // `create_new(true)` guarantees we never silently truncate an existing `.NTS` file.
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|e| MediaError::io(path.display().to_string(), "open", e))?;
            self.current_path = Some(path);
            self.file = Some(file);
            self.current_records = 0;
            self.current_bytes = 0;
        }
        Ok(self.file.as_mut().expect("opened above"))
    }

    fn sync_current_file(&mut self) -> Result<(), MediaError> {
        let Some(ref file) = self.file else {
            return Ok(());
        };
        let label = self
            .current_path
            .as_ref()
            .map_or_else(|| self.label.clone(), |p| p.display().to_string());
        file.sync_all()
            .map_err(|e| MediaError::io(label, "fsync", e))
    }
}

impl Drop for SpoolWriter {
    fn drop(&mut self) {
        if self.current_records > 0 {
            if let Err(err) = self.sync_current_file() {
                neotape_core::common::write_diagnostic(&format!(
                    "neotape: warning: failed to fsync trailing spool file: {err}"
                ));
            }
            return;
        }
        self.file = None;
        if let Some(empty_path) = self.current_path.take() {
            let _ = fs::remove_file(empty_path);
        }
    }
}

impl MediaDevice for SpoolWriter {
    fn device_label(&self) -> &str {
        &self.label
    }

    fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
        Err(MediaError::io(
            &self.label,
            "read_record",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn write_record(&mut self, data: &[u8]) -> Result<(), MediaError> {
        let prev_bytes = self.current_bytes;
        let label = self.label.clone();
        let file = self.ensure_current_file()?;
        let mut written = 0usize;
        while written < data.len() {
            match file.write(&data[written..]) {
                Ok(0) => {
                    let _ = file.set_len(prev_bytes);
                    let _ = file.seek(SeekFrom::Start(prev_bytes));
                    return Err(MediaError::io(
                        label,
                        "write_record",
                        io::Error::from_raw_os_error(libc::EIO),
                    ));
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    // Roll back any partial record bytes so the uncommitted record is never visible.
                    let _ = file.set_len(prev_bytes);
                    let _ = file.seek(SeekFrom::Start(prev_bytes));
                    return Err(MediaError::io(label, "write_record", e));
                }
            }
        }
        self.current_bytes += u64::try_from(data.len()).expect("usize fits in u64");
        self.current_records += 1;
        Ok(())
    }

    fn write_filemark(&mut self, count: i32) -> Result<(), MediaError> {
        if count <= 0 {
            return Ok(());
        }
        if count != 1 {
            return Err(MediaError::io(
                &self.label,
                "write_filemark",
                io::Error::from_raw_os_error(libc::ENOTSUP),
            ));
        }
        // Create the tape file even when empty (preserving explicit empty tape filemarks).
        let _ = self.ensure_current_file()?;
        self.sync_current_file()?;
        self.file = None;
        self.current_path = None;
        self.current_records = 0;
        self.current_bytes = 0;
        self.existing_final_files += 1;
        self.current_file_num += 1;
        Ok(())
    }

    fn sync_pending(&mut self) -> Result<(), MediaError> {
        if self.current_records > 0 {
            self.sync_current_file()?;
        }
        Ok(())
    }

    fn rewind(&mut self) -> Result<(), MediaError> {
        self.file = None;
        self.current_path = None;
        if let Ok(entries) = fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|t| t.is_file())
                    && (spool_file_number(&path).is_some() || is_spool_temp_name(&path))
                {
                    let _ = fs::remove_file(path);
                }
            }
        }
        self.existing_final_files = 0;
        self.current_file_num = 0;
        self.current_records = 0;
        self.current_bytes = 0;
        Ok(())
    }

    fn space_to_eod(&mut self) -> Result<(), MediaError> {
        if let Some(ref mut file) = self.file {
            file.seek(SeekFrom::End(0))
                .map_err(|e| MediaError::io(&self.label, "lseek", e))?;
        }
        Ok(())
    }

    fn space_fwd_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "space_fwd_filemarks",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_back_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "space_back_filemarks",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_fwd_records(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "space_fwd_records",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_back_records(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            &self.label,
            "space_back_records",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
        Ok(())
    }

    fn status(&self) -> Result<TapeStatus, MediaError> {
        let mut gstat = GMT_ONLINE;
        if self.existing_final_files == 0 && self.current_bytes == 0 {
            gstat |= GMT_BOT | GMT_EOD;
        }
        Ok(TapeStatus {
            gstat,
            fileno: i32::try_from(self.current_file_num).unwrap_or(i32::MAX),
            blkno: i32::try_from(self.current_records).unwrap_or(i32::MAX),
            ..TapeStatus::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neotape_core::format::{
        ArchiveEndSideband, FLAG_END, FLAG_SIDEBAND, PayloadKind, build_record,
        chain_archive_digest_step, default_header_template,
    };
    use tempfile::TempDir;

    fn make_archive_records(kib: u16, uid_byte: u8, payload: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let uid = [uid_byte; 32];
        let mut h1 = default_header_template(
            PayloadKind::Raw,
            kib,
            format!("arch-{uid_byte}"),
            uid,
            [0u8; 32],
            1_718_400_000,
        );
        h1.flags = FLAG_END;
        let (r1, lh1, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h1, payload, None).unwrap();

        let mut h2 = h1;
        h2.channel_type = ChannelType::ArchiveEnd;
        h2.slice_seq_num = 0;
        h2.global_frame_seq_num = 2;
        h2.channel_frame_seq_num = 0;
        h2.flags = FLAG_END | FLAG_SIDEBAND;
        h2.sideband_data = ArchiveEndSideband {
            total_slices: 1,
            total_content_bytes: payload.len() as u64,
            archive_digest: chain_archive_digest_step(&[0u8; 32], &lh1),
        }
        .encode();
        let (r2, _, _) = build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h2, &[], None).unwrap();
        (r1, r2)
    }

    /// Build `count` consecutive `ch_content` records of one slice, as one tape file holds them.
    fn make_slice_records(kib: u16, uid_byte: u8, count: u64) -> Vec<Vec<u8>> {
        let mut h = default_header_template(
            PayloadKind::Raw,
            kib,
            format!("arch-{uid_byte}"),
            [uid_byte; 32],
            [0u8; 32],
            1_718_400_000,
        );
        let body = vec![uid_byte; usize::from(kib) * 1024 - FIXED_HEADER_SIZE];
        (1..=count)
            .map(|seq| {
                h.global_frame_seq_num = seq;
                h.channel_frame_seq_num = seq;
                h.flags = if seq == count { FLAG_END } else { 0 };
                build_record::<fn(&[u8; 32]) -> [u8; 72]>(&h, &body, None)
                    .unwrap()
                    .0
            })
            .collect()
    }

    #[test]
    fn spool_filename_grammar_and_duplicate_rejection() {
        assert_eq!(spool_file_number(Path::new("NT000000.NTS")), Some(0));
        assert_eq!(spool_file_number(Path::new("nt42.nts")), Some(42));
        assert_eq!(spool_file_number(Path::new("NT999999.NTS")), Some(999_999));
        assert_eq!(spool_file_number(Path::new("NT1234567.NTS")), None);
        assert_eq!(spool_file_number(Path::new("NT.NTS")), None);
        assert_eq!(spool_file_number(Path::new("RECOVERY.TAR")), None);

        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("NT1.NTS"), b"").unwrap();
        fs::write(dir.path().join("NT000001.NTS"), b"").unwrap();
        assert!(matches!(
            scan_spool_files(dir.path()),
            Err(MediaError::DuplicateSpoolFile { number: 1, .. })
        ));
    }

    #[test]
    fn spool_writer_and_reader_handle_multi_archive_block_size_change_and_partial_tail() {
        let dir = TempDir::new().unwrap();
        let (a1_f1, a1_end) = make_archive_records(4, 0x11, b"archive-one-4k");
        let (a2_f1, a2_end) = make_archive_records(8, 0x22, b"archive-two-8k");

        {
            let mut writer = SpoolWriter::open(dir.path()).unwrap();
            assert!(writer.status().unwrap().bot());
            writer.write_record(&a1_f1).unwrap();
            writer.write_filemark(1).unwrap();
            writer.write_record(&a1_end).unwrap();
            writer.write_filemark(1).unwrap();
            writer.write_record(&a2_f1).unwrap();
            writer.write_filemark(1).unwrap();
            writer.write_record(&a2_end).unwrap();
            writer.write_filemark(1).unwrap();
        }
        // Append a truncated partial record to NT000000.NTS to verify graceful tail discard.
        let mut f0 = OpenOptions::new()
            .append(true)
            .open(dir.path().join("NT000000.NTS"))
            .unwrap();
        f0.write_all(&[0xAB; 123]).unwrap();

        let mut reader = SpoolReader::open(dir.path()).unwrap();
        let mut records = Vec::new();
        let mut filemarks = 0usize;
        loop {
            match reader.read_record().unwrap() {
                RecordEvent::Record { data, .. } => records.push(data),
                RecordEvent::Filemark { .. } => filemarks += 1,
                RecordEvent::End => break,
            }
        }
        assert_eq!(records, vec![a1_f1, a1_end, a2_f1, a2_end]);
        assert_eq!(filemarks, 4);
    }

    #[test]
    fn spool_reader_handles_dumped_bot_prefix_and_gap_warning() {
        let dir = TempDir::new().unwrap();
        let (r1, r2) = make_archive_records(4, 0x33, b"payload");
        fs::write(dir.path().join("NT000000.NTS"), b"ustar-prefix-bundle-bytes").unwrap();
        fs::write(dir.path().join("NT000002.NTS"), [&r1[..], &r2[..]].concat()).unwrap();

        let (mut reader, warnings) = SpoolReader::open_with_warnings(dir.path()).unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("between 0 and 2"));

        let first = reader.read_record().unwrap();
        assert!(matches!(first, RecordEvent::Record { ref data, file_num: 0, .. } if !has_frame_magic(data)));
        reader.space_fwd_filemarks(1).unwrap();
        let second = reader.read_record().unwrap();
        assert!(matches!(second, RecordEvent::Record { ref data, file_num: 2, .. } if data == &r1));
        let third = reader.read_record().unwrap();
        assert!(matches!(third, RecordEvent::Record { ref data, file_num: 2, .. } if data == &r2));
    }

    #[test]
    fn spool_writer_writes_directly_to_nts_and_enforces_max_file_number() {
        // B1 (A1): records are written directly to NTnnnnnn.NTS without .TMP staging so
        // records already ACKed before a crash remain immediately visible and readable.
        let dir = TempDir::new().unwrap();
        let (r1, r2) = make_archive_records(4, 0x44, b"direct-nts-durability");
        {
            let mut writer = SpoolWriter::open(dir.path()).unwrap();
            writer.write_record(&r1).unwrap();
            writer.sync_pending().unwrap();
            assert!(dir.path().join("NT000000.NTS").exists());
            assert!(!dir.path().join("NT000000.TMP").exists());
            assert_eq!(fs::read(dir.path().join("NT000000.NTS")).unwrap(), r1);
            // Simulate abrupt exit without filemark: drop flushes without removing NT000000.NTS.
        }
        // Re-opening appends NT000001.NTS without truncating NT000000.NTS.
        {
            let mut writer = SpoolWriter::open(dir.path()).unwrap();
            writer.write_record(&r2).unwrap();
            writer.write_filemark(1).unwrap();
        }
        assert_eq!(fs::read(dir.path().join("NT000000.NTS")).unwrap(), r1);
        assert_eq!(fs::read(dir.path().join("NT000001.NTS")).unwrap(), r2);

        // Minor: reject spool file numbers beyond NT999999.NTS (8.3 limit).
        let full_dir = TempDir::new().unwrap();
        fs::write(full_dir.path().join("NT999999.NTS"), b"").unwrap();
        assert!(matches!(
            SpoolWriter::open(full_dir.path()),
            Err(MediaError::InvalidSpool(_))
        ));
    }

    #[test]
    fn spool_skip_files_resets_block_size_across_archive_boundary() {
        let dir = TempDir::new().unwrap();
        let (a1, a2) = make_archive_records(4, 0x11, b"archive-a-4k");
        let (b1, b2) = make_archive_records(8, 0x22, b"archive-b-8k");
        {
            let mut w = SpoolWriter::open(dir.path()).unwrap();
            w.write_record(&a1).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&a2).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&b1).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&b2).unwrap();
            w.write_filemark(1).unwrap();
        }
        let mut r = SpoolReader::open(dir.path()).unwrap();
        assert!(matches!(
            r.read_record().unwrap(),
            RecordEvent::Record { ref data, file_num: 0, .. } if data.len() == 4096
        ));
        // Skip past archive A's remaining file (file 1) directly onto archive B (file 2, 8 KiB).
        r.space_fwd_filemarks(2).unwrap();
        assert!(matches!(
            r.read_record().unwrap(),
            RecordEvent::Record { ref data, file_num: 2, .. } if data == &b1 && data.len() == 8192
        ));
    }

    #[test]
    fn spool_redetects_block_size_after_corrupt_archive_end_and_stops_huge_skip_at_eod() {
        let dir = TempDir::new().unwrap();
        let (a1, mut a2_corrupt) = make_archive_records(4, 0x11, b"archive-a-4k");
        let (b1, b2) = make_archive_records(8, 0x22, b"archive-b-8k");
        a2_corrupt[500] ^= 0xFF; // corrupt archive A's archive_end hash
        {
            let mut w = SpoolWriter::open(dir.path()).unwrap();
            w.write_record(&a1).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&a2_corrupt).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&b1).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&b2).unwrap();
            w.write_filemark(1).unwrap();
        }
        let mut r = SpoolReader::open(dir.path()).unwrap();
        assert!(matches!(r.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data.len() == 4096));
        assert!(matches!(r.read_record().unwrap(), RecordEvent::Filemark { .. }));
        assert!(matches!(r.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data.len() == 4096));
        assert!(matches!(r.read_record().unwrap(), RecordEvent::Filemark { .. }));
        // Even though archive A's archive_end was corrupt, file boundary resets block_size for archive B.
        assert!(matches!(
            r.read_record().unwrap(),
            RecordEvent::Record { ref data, file_num: 2, .. } if data == &b1 && data.len() == 8192
        ));

        // Huge skip_files must terminate immediately on EOD rather than looping i32::MAX steps.
        let mut rr = crate::tape::RecordReader::open(&crate::tape::MediaSource::Spool(
            dir.path().to_path_buf(),
        ))
        .unwrap();
        let t0 = std::time::Instant::now();
        rr.skip_files((u64::MAX / 2) + 1).unwrap();
        assert!(t0.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(rr.next_record().unwrap(), RecordEvent::End);
    }

    #[test]
    fn spool_corrupt_prefix_bytes_on_later_file_loses_only_one_record() {
        let (a1, _) = make_archive_records(4, 0x11, b"first-file-4k");
        let slice = make_slice_records(4, 0x11, 2);
        let (b1, b2) = (&slice[0], &slice[1]);
        // Flip offset 0 (magic), offset 8 (version), offset 9 (kind), and offset 10 (block_size_kib
        // changed from 4 to 1028 KiB): each must recover 4 KiB so record 2 (`b2`) reads cleanly.
        for (off, xor) in [(0usize, 0x01u8), (8, 0x02), (9, 0x04), (10, 0x04)] {
            let dir = TempDir::new().unwrap();
            let mut b1_bad = b1.clone();
            b1_bad[off] ^= xor;
            {
                let mut w = SpoolWriter::open(dir.path()).unwrap();
                w.write_record(&a1).unwrap();
                w.write_filemark(1).unwrap();
                w.write_record(&b1_bad).unwrap();
                w.write_record(b2).unwrap();
                w.write_filemark(1).unwrap();
            }
            let mut r = SpoolReader::open(dir.path()).unwrap();
            assert!(matches!(r.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data == &a1));
            assert!(matches!(r.read_record().unwrap(), RecordEvent::Filemark { .. }));
            assert!(matches!(
                r.read_record().unwrap(),
                RecordEvent::Record { ref data, file_num: 1, .. } if data.len() == 4096
            ));
            assert!(matches!(
                r.read_record().unwrap(),
                RecordEvent::Record { ref data, file_num: 1, .. } if data == b2
            ));
        }
    }

    #[test]
    fn spool_recovers_block_size_on_multiple_first_file_and_appended_block_change_damage() {
        // (a) 4 KiB flipped to 12 KiB (an exact multiple where offset 12 KiB also starts with magic):
        //     must recover record 1 at 4 KiB rather than swallowing records 0..2 as one 12 KiB record.
        let (a1, _) = make_archive_records(4, 0x11, b"lead-4k");
        let slice = make_slice_records(4, 0x11, 4);
        let (r0, r1) = (slice[0].clone(), slice[1].clone());
        let mut r0_12k = r0.clone();
        r0_12k[10..12].copy_from_slice(&12u16.to_le_bytes());
        let dir_a = TempDir::new().unwrap();
        {
            let mut w = SpoolWriter::open(dir_a.path()).unwrap();
            w.write_record(&a1).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&r0_12k).unwrap();
            w.write_record(&r1).unwrap();
            w.write_record(&slice[2]).unwrap();
            w.write_record(&slice[3]).unwrap();
            w.write_filemark(1).unwrap();
        }
        let mut ra = SpoolReader::open(dir_a.path()).unwrap();
        let _ = ra.read_record().unwrap();
        let _ = ra.read_record().unwrap();
        assert!(matches!(ra.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data.len() == 4096));
        assert!(matches!(ra.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data == &r1));

        // (b) First spool file (prev_block_size == 0) with 4 KiB flipped to 1028 KiB:
        //     must verify record 1 at 4 KiB instead of adopting unverified 1028 KiB.
        let mut r0_1028k = r0.clone();
        r0_1028k[10..12].copy_from_slice(&1028u16.to_le_bytes());
        let dir_b = TempDir::new().unwrap();
        {
            let mut w = SpoolWriter::open(dir_b.path()).unwrap();
            w.write_record(&r0_1028k).unwrap();
            w.write_record(&r1).unwrap();
            w.write_filemark(1).unwrap();
        }
        let mut rb = SpoolReader::open(dir_b.path()).unwrap();
        assert!(matches!(rb.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data.len() == 4096));
        assert!(matches!(rb.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data == &r1));

        // (c) Appended 8 KiB archive right after 4 KiB archive, with offset 0 (magic) damaged on
        //     the 8 KiB archive's first record: must detect 8 KiB from record 1, not fall back to 4 KiB.
        let slice_b = make_slice_records(8, 0x22, 2);
        let (b0, b1) = (slice_b[0].clone(), slice_b[1].clone());
        let mut b0_bad = b0.clone();
        b0_bad[0] ^= 0x01;
        let dir_c = TempDir::new().unwrap();
        {
            let mut w = SpoolWriter::open(dir_c.path()).unwrap();
            w.write_record(&a1).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&b0_bad).unwrap();
            w.write_record(&b1).unwrap();
            w.write_filemark(1).unwrap();
        }
        let mut rc = SpoolReader::open(dir_c.path()).unwrap();
        let _ = rc.read_record().unwrap();
        let _ = rc.read_record().unwrap();
        assert!(matches!(rc.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data.len() == 8192));
        assert!(matches!(rc.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data == &b1));
    }

    #[test]
    fn spool_recovers_block_size_when_multiple_leading_records_are_damaged_or_zeroed() {
        // (1) 4 KiB archive followed by appended 16 KiB archive whose first TWO records have
        //     corrupted payloads: must detect 16 KiB from the second header (offset == size)
        //     and deliver record 3 intact rather than falling back to 4 KiB.
        let (a1, _) = make_archive_records(4, 0x11, b"lead-4k");
        let slice_b = make_slice_records(16, 0x22, 3);
        let b2 = slice_b[2].clone();
        let mut b0_bad = slice_b[0].clone();
        b0_bad[512] ^= 0xFF;
        let mut b1_bad = slice_b[1].clone();
        b1_bad[513] ^= 0xFF;
        let dir1 = TempDir::new().unwrap();
        {
            let mut w = SpoolWriter::open(dir1.path()).unwrap();
            w.write_record(&a1).unwrap();
            w.write_filemark(1).unwrap();
            w.write_record(&b0_bad).unwrap();
            w.write_record(&b1_bad).unwrap();
            w.write_record(&b2).unwrap();
            w.write_filemark(1).unwrap();
        }
        let mut r1 = SpoolReader::open(dir1.path()).unwrap();
        let _ = r1.read_record().unwrap();
        let _ = r1.read_record().unwrap();
        assert!(matches!(r1.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data.len() == 16384));
        assert!(matches!(r1.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data.len() == 16384));
        assert!(matches!(r1.read_record().unwrap(), RecordEvent::Record { ref data, .. } if data == &b2));

        // (2) First spool file (prev_block_size == 0) with 3 consecutive zeroed 4 KiB records
        //     followed by a valid 4 KiB record (ch_seq=4): detects 4 KiB via aligned verified record 4.
        let dir2 = TempDir::new().unwrap();
        let zeros = vec![0u8; 4096];
        let fourth = make_slice_records(4, 0x11, 4)[3].clone();
        {
            let mut w = SpoolWriter::open(dir2.path()).unwrap();
            w.write_record(&zeros).unwrap();
            w.write_record(&zeros).unwrap();
            w.write_record(&zeros).unwrap();
            w.write_record(&fourth).unwrap();
            w.write_filemark(1).unwrap();
        }
        let mut r2 = SpoolReader::open(dir2.path()).unwrap();
        for _ in 0..3 {
            assert!(matches!(r2.read_record().unwrap(), RecordEvent::Record { ref data, file_num: 0, .. } if data.len() == 4096));
        }
        assert!(matches!(r2.read_record().unwrap(), RecordEvent::Record { ref data, file_num: 0, .. } if data == &fourth));
    }

    #[test]
    fn spool_framing_invariants_across_large_bot_nested_nts_appends_and_damage() {
        let outer = make_slice_records(4, 0x11, 4);
        let outer_16k = make_slice_records(16, 0x22, 4);
        let nested_nts = make_slice_records(4, 0x77, 3).concat();

        // 1. Large (>MAX_BLOCK_SIZE) BOT files — including one with a nested `.NTS` placed right
        //    at the 8 MiB chunk boundary — plus 8 x 512-byte alignments of nested `.NTS` in BOT:
        //    must terminate without repeating bytes, never frame inner `.NTS`, and read outer intact.
        let mut bots: Vec<Vec<u8>> = (0..8usize)
            .map(|align| {
                let mut v = vec![0x33u8; 4096 + align * 512];
                v.extend_from_slice(&nested_nts);
                v
            })
            .collect();
        bots.push(vec![0x55u8; MAX_BLOCK_SIZE + 8192]);
        let mut boundary_bot = vec![0x66u8; MAX_BLOCK_SIZE];
        boundary_bot.extend_from_slice(&nested_nts);
        bots.push(boundary_bot);

        for bot in bots {
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join("NT000000.NTS"), &bot).unwrap();
            fs::write(dir.path().join("NT000001.NTS"), outer.concat()).unwrap();
            fs::write(dir.path().join("NT000002.NTS"), outer_16k.concat()).unwrap();
            let mut r = SpoolReader::open(dir.path()).unwrap();
            let mut bot_bytes = 0usize;
            let mut seen_outer = Vec::new();
            let mut steps = 0usize;
            loop {
                steps += 1;
                assert!(steps <= 64, "spool reader looped excessively on BOT/nested case");
                match r.read_record().unwrap() {
                    RecordEvent::End => break,
                    RecordEvent::Filemark { .. } => {}
                    RecordEvent::Record { data, file_num: 0, .. } => {
                        assert!(verify_record_integrity(&data).is_err());
                        bot_bytes += data.len();
                    }
                    RecordEvent::Record { data, .. } => {
                        if let Ok((hdr, _)) = verify_record_integrity(&data) {
                            assert_ne!(hdr.archive_uid, [0x77; 32], "leaked nested .NTS record");
                        }
                        seen_outer.push(data);
                    }
                }
            }
            assert_eq!(bot_bytes, bot.len());
            let mut expected = outer.clone();
            expected.extend(outer_16k.clone());
            assert_eq!(seen_outer, expected);
        }

        // 2. Matrix of appended block-size changes + leading damage (magic, block_size multiple,
        //    huge block_size, payload, double payload, triple zero) preserves every intact frame.
        for (lead_kib, app_kib) in [(4u16, 4u16), (4, 16), (16, 4)] {
            let lead = make_slice_records(lead_kib, 0x11, 2);
            let app = make_slice_records(app_kib, 0x22, 4);
            let mut variants: Vec<(Vec<Vec<u8>>, usize)> = Vec::new();
            for off in [0usize, 8, 9, 10, 512] {
                let mut v = app.clone();
                v[0][off] ^= if off == 10 { 0x0C } else { 0x01 };
                variants.push((v, 1));
            }
            let mut dbl = app.clone();
            dbl[0][512] ^= 0xFF;
            dbl[1][512] ^= 0xFF;
            variants.push((dbl, 2));
            let mut z3 = app.clone();
            for rec in z3.iter_mut().take(3) {
                rec.fill(0);
            }
            variants.push((z3, 3));

            for (damaged, intact_from) in variants {
                let dir = TempDir::new().unwrap();
                fs::write(dir.path().join("NT000000.NTS"), lead.concat()).unwrap();
                fs::write(dir.path().join("NT000001.NTS"), damaged.concat()).unwrap();
                let mut r = SpoolReader::open(dir.path()).unwrap();
                let mut got_file1 = Vec::new();
                for _ in 0..32 {
                    match r.read_record().unwrap() {
                        RecordEvent::End => break,
                        RecordEvent::Record { data, file_num: 1, .. } => got_file1.push(data),
                        RecordEvent::Filemark { .. } | RecordEvent::Record { .. } => {}
                    }
                }
                assert_eq!(got_file1.len(), app.len(), "lead={lead_kib} app={app_kib} intact_from={intact_from}");
                assert_eq!(got_file1[intact_from..], app[intact_from..]);
            }
        }
    }

    #[test]
    fn spool_recovers_records_behind_a_hole_larger_than_the_probe_window() {
        // First tape file (no `prev_block_size`) with >=8 MiB leading zeros: covers exact 8 MiB
        // boundary (`own` at `base > 0`), mid-window power-of-two (1 MiB behind 9 MiB hole),
        // non-power-of-two `rec_size` with `off < rec_size` (3 MiB behind 8 MiB hole -> first
        // intact record at 9 MiB, off = 1 MiB), and `off < 4 KiB` (5 KiB behind 8 MiB hole ->
        // first intact record at 8195 KiB, off = 3 KiB).
        for (kib, count, hole_bytes) in [
            (1024u16, 11u64, 8usize << 20),
            (1024, 11, 9 << 20),
            (3072, 5, 8 << 20),
            (5, 1645, 8 << 20),
        ] {
            let rec_size = usize::from(kib) * 1024;
            let first_intact = hole_bytes.div_ceil(rec_size);
            let slice = make_slice_records(kib, 0x33, count);
            let mut bytes = slice.concat();
            bytes[..hole_bytes].fill(0);
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join("NT000000.NTS"), &bytes).unwrap();
            let mut r = SpoolReader::open(dir.path()).unwrap();
            let (mut total, mut valid) = (0usize, Vec::new());
            while let RecordEvent::Record { data, .. } = r.read_record().unwrap() {
                total += data.len();
                if verify_record_integrity(&data).is_ok() {
                    valid.push(data);
                }
            }
            assert_eq!(total, bytes.len(), "kib={kib} hole={hole_bytes}");
            assert_eq!(valid, slice[first_intact..], "kib={kib} hole={hole_bytes}");
        }
    }
}
