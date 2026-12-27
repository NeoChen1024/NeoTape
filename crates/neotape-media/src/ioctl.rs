//! Linux `st` tape-drive kernel ABI structs, ioctl constants, and tightly scoped
//! `ioctl`/`fcntl` syscall wrappers.

use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;

use libc::{c_int, c_long, c_short};

// Linux generic ioctl encoding (<asm-generic/ioctl.h>).
const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, kind: u8, nr: u8, size: u32) -> u32 {
    (dir << IOC_DIRSHIFT)
        | ((kind as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | (size << IOC_SIZESHIFT)
}

/// Linux `struct mtop` passed to `MTIOCTOP`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct MtOp {
    pub mt_op: c_short,
    pub mt_count: c_int,
}

/// Linux `struct mtget` populated by `MTIOCGET`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct MtGet {
    pub mt_type: c_long,
    pub mt_resid: c_long,
    pub mt_dsreg: c_long,
    pub mt_gstat: c_long,
    pub mt_erreg: c_long,
    pub mt_fileno: c_int,
    pub mt_blkno: c_int,
}

#[expect(clippy::cast_possible_truncation)]
pub const MTIOCTOP: u32 = ioc(IOC_WRITE, b'm', 1, size_of::<MtOp>() as u32);
#[expect(clippy::cast_possible_truncation)]
pub const MTIOCGET: u32 = ioc(IOC_READ, b'm', 2, size_of::<MtGet>() as u32);

// MTIOCTOP operation codes (<sys/mtio.h>).
pub const MTRESET: c_short = 0;
pub const MTFSF: c_short = 1;
pub const MTBSF: c_short = 2;
pub const MTFSR: c_short = 3;
pub const MTBSR: c_short = 4;
pub const MTWEOF: c_short = 5;
pub const MTREW: c_short = 6;
pub const MTOFFL: c_short = 7;
pub const MTNOP: c_short = 8;
pub const MTEOM: c_short = 12;
pub const MTSETBLK: c_short = 20;

// Status bits in `mt_gstat` (<sys/mtio.h>).
pub const GMT_EOF: i64 = 0x8000_0000;
pub const GMT_BOT: i64 = 0x4000_0000;
pub const GMT_EOT: i64 = 0x2000_0000;
pub const GMT_SM: i64 = 0x1000_0000;
pub const GMT_EOD: i64 = 0x0800_0000;
pub const GMT_WR_PROT: i64 = 0x0400_0000;
pub const GMT_ONLINE: i64 = 0x0100_0000;
pub const GMT_DR_OPEN: i64 = 0x0004_0000;
pub const GMT_CLN: i64 = 0x0000_8000;

pub const MT_ST_DENSITY_MASK: i64 = 0xff00_0000;
pub const MT_ST_DENSITY_SHIFT: u32 = 24;
pub const MT_ST_BLKSIZE_MASK: i64 = 0x00ff_ffff;

/// Decoded tape drive status returned by `MTIOCGET` or simulated by spool/mock backends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TapeStatus {
    pub mt_type: i64,
    pub resid: i64,
    pub dsreg: i64,
    pub gstat: i64,
    pub erreg: i64,
    pub fileno: i32,
    pub blkno: i32,
}

impl TapeStatus {
    #[must_use]
    #[expect(clippy::unnecessary_cast)]
    pub fn from_raw(raw: MtGet) -> Self {
        Self {
            mt_type: raw.mt_type as i64,
            resid: raw.mt_resid as i64,
            dsreg: raw.mt_dsreg as i64,
            gstat: raw.mt_gstat as i64,
            erreg: raw.mt_erreg as i64,
            fileno: raw.mt_fileno,
            blkno: raw.mt_blkno,
        }
    }

    #[must_use]
    pub fn eof(&self) -> bool {
        (self.gstat & GMT_EOF) != 0
    }

    #[must_use]
    pub fn bot(&self) -> bool {
        (self.gstat & GMT_BOT) != 0
    }

    #[must_use]
    pub fn eot(&self) -> bool {
        (self.gstat & GMT_EOT) != 0
    }

    #[must_use]
    pub fn eod(&self) -> bool {
        (self.gstat & GMT_EOD) != 0
    }

    #[must_use]
    pub fn write_protected(&self) -> bool {
        (self.gstat & GMT_WR_PROT) != 0
    }

    #[must_use]
    pub fn online(&self) -> bool {
        (self.gstat & GMT_ONLINE) != 0
    }

    #[must_use]
    pub fn block_size(&self) -> u32 {
        u32::try_from(self.dsreg & MT_ST_BLKSIZE_MASK).unwrap_or(0)
    }

    #[must_use]
    pub fn density(&self) -> u8 {
        u8::try_from((self.dsreg & MT_ST_DENSITY_MASK) >> MT_ST_DENSITY_SHIFT).unwrap_or(0)
    }
}

/// Issue a Linux `MTIOCTOP` tape control ioctl.
#[expect(unsafe_code)]
pub fn mt_ioctop(fd: RawFd, op: c_short, count: c_int) -> io::Result<()> {
    let cmd = MtOp {
        mt_op: op,
        mt_count: count,
    };
    let req = libc::Ioctl::from(MTIOCTOP);
    // SAFETY: `MTIOCTOP` expects a valid pointer to `MtOp` and does not retain it.
    let rc = unsafe { libc::ioctl(fd, req, &raw const cmd) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Query Linux `MTIOCGET` tape status.
#[expect(unsafe_code)]
pub fn mt_iocget(fd: RawFd) -> io::Result<TapeStatus> {
    let mut raw = MtGet::default();
    let req = libc::Ioctl::from(MTIOCGET);
    // SAFETY: `MTIOCGET` writes into a properly aligned `MtGet` struct.
    let rc = unsafe { libc::ioctl(fd, req, &raw mut raw) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(TapeStatus::from_raw(raw))
    }
}

/// Clear `O_NONBLOCK` on an open file descriptor so subsequent I/O blocks normally.
#[expect(unsafe_code)]
pub fn clear_nonblock(fd: RawFd) -> io::Result<()> {
    // SAFETY: `F_GETFL` takes no pointer arguments and reads descriptor status flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `F_SETFL` updates descriptor flags with an integer bitmask.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Query the current column width of `stderr` via `TIOCGWINSZ`, returning `None` if unavailable.
#[expect(unsafe_code)]
#[must_use]
pub fn stderr_terminal_columns() -> Option<usize> {
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `STDERR_FILENO` is a valid standard stream descriptor and `&raw mut ws` points to
    // a properly aligned `libc::winsize` buffer for `TIOCGWINSZ`.
    let rc = unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &raw mut ws) };
    if rc == 0 && ws.ws_col > 0 {
        Some(usize::from(ws.ws_col))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn linux_mtio_abi_matches_kernel_layout() {
        assert_eq!(size_of::<MtOp>(), 8);
        assert_eq!(offset_of!(MtOp, mt_op), 0);
        assert_eq!(offset_of!(MtOp, mt_count), 4);
        assert_eq!(MTIOCTOP, 0x4008_6d01);

        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<MtGet>(), 48);
            assert_eq!(offset_of!(MtGet, mt_type), 0);
            assert_eq!(offset_of!(MtGet, mt_resid), 8);
            assert_eq!(offset_of!(MtGet, mt_dsreg), 16);
            assert_eq!(offset_of!(MtGet, mt_gstat), 24);
            assert_eq!(offset_of!(MtGet, mt_erreg), 32);
            assert_eq!(offset_of!(MtGet, mt_fileno), 40);
            assert_eq!(offset_of!(MtGet, mt_blkno), 44);
            assert_eq!(MTIOCGET, 0x8030_6d02);
        }
    }
}
