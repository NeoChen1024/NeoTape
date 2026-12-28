//! Media backends (Linux tape devices, spool directories, null sink) and sockets.

pub mod ioctl;
pub mod null;
pub mod scsi;
pub mod socket;
pub mod spool;
pub mod tape;
