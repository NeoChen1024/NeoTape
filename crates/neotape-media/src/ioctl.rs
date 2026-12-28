//! Linux `st` tape-drive kernel ABI structs, ioctl constants, and tightly scoped
//! `ioctl`/`fcntl` syscall wrappers.

use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;
use std::ptr;

use libc::{c_int, c_long, c_short, c_uint, c_void};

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

/// Linux `SG_IO` ioctl request number (`<scsi/sg.h>`).
pub const SG_IO: u32 = 0x2285;
/// Linux `SG_DXFER_FROM_DEV` transfer direction (`<scsi/sg.h>`).
pub const SG_DXFER_FROM_DEV: c_int = -3;
/// Linux `SG_IO` interface identifier (`'S'`).
pub const SG_INTERFACE_ID: c_int = b'S' as c_int;
/// SCSI `CHECK CONDITION` status byte.
pub const SCSI_STATUS_CHECK_CONDITION: u8 = 0x02;
/// Legacy Linux `DRIVER_SENSE` flag in `sg_io_hdr.driver_status`.
pub const SG_DRIVER_SENSE: u16 = 0x08;

/// Linux `struct sg_io_hdr` passed to `SG_IO` (`<scsi/sg.h>`).
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct SgIoHdr {
    pub interface_id: c_int,
    pub dxfer_direction: c_int,
    pub cmd_len: u8,
    pub mx_sb_len: u8,
    pub iovec_count: u16,
    pub dxfer_len: c_uint,
    pub dxferp: *mut c_void,
    pub cmdp: *const u8,
    pub sbp: *mut u8,
    pub timeout: c_uint,
    pub flags: c_uint,
    pub pack_id: c_int,
    pub usr_ptr: *mut c_void,
    pub status: u8,
    pub masked_status: u8,
    pub msg_status: u8,
    pub sb_len_wr: u8,
    pub host_status: u16,
    pub driver_status: u16,
    pub resid: c_int,
    pub duration: c_uint,
    pub info: c_uint,
}

/// Decoded outcome of one read-only `SG_IO` SCSI query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SgIoOutcome {
    /// Command completed with `GOOD` status and `transferred` valid response bytes.
    Ok { transferred: usize },
    /// Drive returned `CHECK CONDITION` with parsed SCSI sense tuple when available.
    CheckCondition {
        sense_key: Option<u8>,
        asc: Option<u8>,
        ascq: Option<u8>,
    },
    /// Non-zero SCSI, host, or driver status other than `CHECK CONDITION`.
    Error {
        status: u8,
        host_status: u16,
        driver_status: u16,
    },
}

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

/// Parse fixed-format (`0x70`/`0x71`) or descriptor-format (`0x72`/`0x73`) SCSI sense data
/// into `(sense_key, asc, ascq)`.
#[must_use]
pub fn parse_scsi_sense(sense: &[u8]) -> (Option<u8>, Option<u8>, Option<u8>) {
    let Some(&first) = sense.first() else {
        return (None, None, None);
    };
    match first & 0x7F {
        0x70 | 0x71 => (
            sense.get(2).map(|b| b & 0x0F),
            sense.get(12).copied(),
            sense.get(13).copied(),
        ),
        0x72 | 0x73 => (
            sense.get(1).map(|b| b & 0x0F),
            sense.get(2).copied(),
            sense.get(3).copied(),
        ),
        _ => (None, None, None),
    }
}

/// Issue one read-only `SG_IO` (`SG_DXFER_FROM_DEV`) SCSI command on an open Linux tape fd.
///
/// Only use this with strictly read-only CDBs (such as `MODE SENSE` or `SECURITY PROTOCOL IN`)
/// when no kernel write buffer data is pending. On Linux `st` devices, the kernel requires
/// `CAP_SYS_RAWIO` and returns `EPERM` for unprivileged callers.
#[expect(unsafe_code)]
pub fn sg_io_read(
    fd: RawFd,
    cdb: &[u8],
    data_buf: &mut [u8],
    timeout_ms: u32,
) -> io::Result<SgIoOutcome> {
    let Ok(cmd_len) = u8::try_from(cdb.len()) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    if cmd_len == 0 || cmd_len > 16 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let Ok(dxfer_len) = c_uint::try_from(data_buf.len()) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };

    let mut sense = [0u8; 64];
    let mut hdr = SgIoHdr {
        interface_id: SG_INTERFACE_ID,
        dxfer_direction: SG_DXFER_FROM_DEV,
        cmd_len,
        mx_sb_len: u8::try_from(sense.len()).expect("64 fits in u8"),
        iovec_count: 0,
        dxfer_len,
        dxferp: data_buf.as_mut_ptr().cast::<c_void>(),
        cmdp: cdb.as_ptr(),
        sbp: sense.as_mut_ptr(),
        timeout: timeout_ms,
        flags: 0,
        pack_id: 0,
        usr_ptr: ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };
    let req = libc::Ioctl::from(SG_IO);
    loop {
        // SAFETY: `SG_IO` reads `hdr`, reads `cmd_len` bytes from `cdb`, and writes at most
        // `dxfer_len` bytes to `data_buf` and `mx_sb_len` bytes to `sense`; all buffers stay
        // live for the entire ioctl call.
        let rc = unsafe { libc::ioctl(fd, req, &raw mut hdr) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break;
    }

    if hdr.host_status != 0 {
        return Ok(SgIoOutcome::Error {
            status: hdr.status,
            host_status: hdr.host_status,
            driver_status: hdr.driver_status,
        });
    }
    if hdr.status == SCSI_STATUS_CHECK_CONDITION || (hdr.driver_status & SG_DRIVER_SENSE) != 0 {
        let sb_len = usize::from(hdr.sb_len_wr).min(sense.len());
        let (sense_key, asc, ascq) = parse_scsi_sense(&sense[..sb_len]);
        return Ok(SgIoOutcome::CheckCondition {
            sense_key,
            asc,
            ascq,
        });
    }
    if hdr.status != 0 || hdr.driver_status != 0 {
        return Ok(SgIoOutcome::Error {
            status: hdr.status,
            host_status: hdr.host_status,
            driver_status: hdr.driver_status,
        });
    }
    let transferred = if hdr.resid <= 0 {
        data_buf.len()
    } else {
        let resid_usize = usize::try_from(hdr.resid).unwrap_or(usize::MAX);
        data_buf.len().saturating_sub(resid_usize)
    };
    Ok(SgIoOutcome::Ok { transferred })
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

            assert_eq!(size_of::<SgIoHdr>(), 88);
            assert_eq!(offset_of!(SgIoHdr, interface_id), 0);
            assert_eq!(offset_of!(SgIoHdr, dxfer_direction), 4);
            assert_eq!(offset_of!(SgIoHdr, cmd_len), 8);
            assert_eq!(offset_of!(SgIoHdr, mx_sb_len), 9);
            assert_eq!(offset_of!(SgIoHdr, iovec_count), 10);
            assert_eq!(offset_of!(SgIoHdr, dxfer_len), 12);
            assert_eq!(offset_of!(SgIoHdr, dxferp), 16);
            assert_eq!(offset_of!(SgIoHdr, cmdp), 24);
            assert_eq!(offset_of!(SgIoHdr, sbp), 32);
            assert_eq!(offset_of!(SgIoHdr, timeout), 40);
            assert_eq!(offset_of!(SgIoHdr, flags), 44);
            assert_eq!(offset_of!(SgIoHdr, pack_id), 48);
            assert_eq!(offset_of!(SgIoHdr, usr_ptr), 56);
            assert_eq!(offset_of!(SgIoHdr, status), 64);
            assert_eq!(offset_of!(SgIoHdr, masked_status), 65);
            assert_eq!(offset_of!(SgIoHdr, msg_status), 66);
            assert_eq!(offset_of!(SgIoHdr, sb_len_wr), 67);
            assert_eq!(offset_of!(SgIoHdr, host_status), 68);
            assert_eq!(offset_of!(SgIoHdr, driver_status), 70);
            assert_eq!(offset_of!(SgIoHdr, resid), 72);
            assert_eq!(offset_of!(SgIoHdr, duration), 76);
            assert_eq!(offset_of!(SgIoHdr, info), 80);
        }
    }

    #[test]
    fn parse_scsi_sense_handles_fixed_descriptor_and_empty() {
        assert_eq!(parse_scsi_sense(&[]), (None, None, None));

        let mut fixed = [0u8; 18];
        fixed[0] = 0x70;
        fixed[2] = 0x05; // ILLEGAL REQUEST
        fixed[12] = 0x24;
        fixed[13] = 0x00;
        assert_eq!(parse_scsi_sense(&fixed), (Some(0x05), Some(0x24), Some(0x00)));

        let desc = [0x72, 0x06, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(parse_scsi_sense(&desc), (Some(0x06), Some(0x28), Some(0x00)));
    }
}
