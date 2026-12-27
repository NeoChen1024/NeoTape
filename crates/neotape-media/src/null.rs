//! Null media sink for validating archive streams without retaining frame data.

use std::io;

use crate::ioctl::{GMT_BOT, GMT_EOD, GMT_ONLINE, TapeStatus};
use crate::tape::{MediaDevice, MediaError, RecordEvent};

/// Discards all written records and filemarks while tracking basic counters.
#[derive(Debug, Default)]
pub struct NullDevice {
    records: u64,
    bytes: u64,
    filemarks: u64,
}

impl NullDevice {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn records_written(&self) -> u64 {
        self.records
    }

    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        self.bytes
    }

    #[must_use]
    pub fn filemarks_written(&self) -> u64 {
        self.filemarks
    }
}

impl MediaDevice for NullDevice {
    fn device_label(&self) -> &'static str {
        "null"
    }

    fn read_record(&mut self) -> Result<RecordEvent, MediaError> {
        Ok(RecordEvent::End)
    }

    fn write_record(&mut self, data: &[u8]) -> Result<(), MediaError> {
        self.records += 1;
        self.bytes += u64::try_from(data.len()).expect("usize fits in u64");
        Ok(())
    }

    fn write_filemark(&mut self, count: i32) -> Result<(), MediaError> {
        if count > 0 {
            self.filemarks += u64::try_from(count).unwrap_or(0);
        }
        Ok(())
    }

    fn rewind(&mut self) -> Result<(), MediaError> {
        Err(MediaError::io(
            "null",
            "rewind",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_to_eod(&mut self) -> Result<(), MediaError> {
        Err(MediaError::io(
            "null",
            "space_to_eod",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_fwd_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            "null",
            "space_fwd_filemarks",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_back_filemarks(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            "null",
            "space_back_filemarks",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_fwd_records(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            "null",
            "space_fwd_records",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn space_back_records(&mut self, _count: i32) -> Result<(), MediaError> {
        Err(MediaError::io(
            "null",
            "space_back_records",
            io::Error::from_raw_os_error(libc::ENOTSUP),
        ))
    }

    fn set_variable_block_mode(&mut self) -> Result<(), MediaError> {
        Ok(())
    }

    fn status(&self) -> Result<TapeStatus, MediaError> {
        Ok(TapeStatus {
            gstat: GMT_ONLINE | GMT_BOT | GMT_EOD,
            ..TapeStatus::default()
        })
    }
}
