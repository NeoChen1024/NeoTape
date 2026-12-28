//! Read-only SCSI SSC-3/SPC-4 tape drive hardware compression and encryption status queries.

use std::fmt;
use std::io;
use std::os::fd::RawFd;

use crate::ioctl::{SgIoOutcome, sg_io_read};

const SCSI_QUERY_TIMEOUT_MS: u32 = 10_000;
const SCSI_SENSE_ILLEGAL_REQUEST: u8 = 0x05;
const SCSI_SENSE_UNIT_ATTENTION: u8 = 0x06;

const MODE_SENSE6_OPCODE: u8 = 0x1A;
const MODE_PAGE_DATA_COMPRESSION: u8 = 0x0F;
const MODE_PAGE_DEVICE_CONFIG: u8 = 0x10;

const SECURITY_PROTOCOL_IN_OPCODE: u8 = 0xA2;
const SECURITY_PROTOCOL_TAPE_DATA_ENCRYPTION: u8 = 0x20;
const PAGE_DATA_ENCRYPTION_STATUS: u16 = 0x0020;

/// Hardware compression state reported by SCSI `MODE SENSE (6)` Page `0x0F` (or Page `0x10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionStatus {
    Enabled {
        algorithm: Option<u32>,
        capable: Option<bool>,
    },
    Disabled {
        capable: Option<bool>,
    },
    NotCapable,
    Unsupported,
    Unavailable,
}

impl fmt::Display for CompressionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Enabled {
                algorithm: Some(alg),
                ..
            } => write!(f, "enabled (alg=0x{alg:02x})"),
            Self::Enabled {
                algorithm: None, ..
            } => f.write_str("enabled"),
            Self::Disabled { .. } => f.write_str("disabled"),
            Self::NotCapable => f.write_str("not-capable"),
            Self::Unsupported => f.write_str("unsupported"),
            Self::Unavailable => f.write_str("unavailable"),
        }
    }
}

/// SSC-3/SSC-4 Data Encryption Status Page (`0x0020`) `ENCRYPTION MODE` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptionMode {
    Disabled,
    External,
    Encrypt,
    Other(u8),
}

impl EncryptionMode {
    #[must_use]
    pub fn from_raw(raw: u8) -> Self {
        match raw {
            0x00 => Self::Disabled,
            0x01 => Self::External,
            0x02 => Self::Encrypt,
            other => Self::Other(other),
        }
    }

    #[must_use]
    pub fn is_active(self) -> bool {
        matches!(self, Self::Encrypt | Self::External)
    }
}

impl fmt::Display for EncryptionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Disabled => f.write_str("disabled"),
            Self::External => f.write_str("external"),
            Self::Encrypt => f.write_str("encrypt"),
            Self::Other(code) => write!(f, "mode(0x{code:02x})"),
        }
    }
}

/// SSC-3/SSC-4 Data Encryption Status Page (`0x0020`) `DECRYPTION MODE` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecryptionMode {
    Disabled,
    Raw,
    Decrypt,
    Mixed,
    Other(u8),
}

impl DecryptionMode {
    #[must_use]
    pub fn from_raw(raw: u8) -> Self {
        match raw {
            0x00 => Self::Disabled,
            0x01 => Self::Raw,
            0x02 => Self::Decrypt,
            0x03 => Self::Mixed,
            other => Self::Other(other),
        }
    }
}

impl fmt::Display for DecryptionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Disabled => f.write_str("disabled"),
            Self::Raw => f.write_str("raw"),
            Self::Decrypt => f.write_str("decrypt"),
            Self::Mixed => f.write_str("mixed"),
            Self::Other(code) => write!(f, "mode(0x{code:02x})"),
        }
    }
}

/// Hardware encryption state reported by SCSI `SECURITY PROTOCOL IN` (`0xA2`)
/// Security Protocol `0x20` Page `0x0020`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptionStatus {
    Reported {
        encryption_mode: EncryptionMode,
        decryption_mode: DecryptionMode,
        algorithm_index: u8,
        key_instance_counter: u32,
    },
    Unsupported,
    PermissionDenied,
    Unavailable,
}

impl EncryptionStatus {
    #[must_use]
    pub fn is_write_encryption_active(self) -> bool {
        matches!(
            self,
            Self::Reported {
                encryption_mode,
                ..
            } if encryption_mode.is_active()
        )
    }
}

impl fmt::Display for EncryptionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Reported {
                encryption_mode: EncryptionMode::Disabled,
                decryption_mode: DecryptionMode::Disabled,
                ..
            } => f.write_str("disabled"),
            Self::Reported {
                encryption_mode: EncryptionMode::Disabled,
                decryption_mode,
                ..
            } => write!(f, "disabled (decrypt={decryption_mode})"),
            Self::Reported {
                encryption_mode,
                decryption_mode,
                algorithm_index,
                key_instance_counter,
            } => write!(
                f,
                "{encryption_mode} (alg_idx=0x{algorithm_index:02x}, key_instance={key_instance_counter}, decrypt={decryption_mode})"
            ),
            Self::Unsupported => f.write_str("unsupported"),
            Self::PermissionDenied => f.write_str("unavailable (CAP_SYS_RAWIO required)"),
            Self::Unavailable => f.write_str("unavailable"),
        }
    }
}

/// Combined read-only tape drive hardware status returned before writing to a `--tape` target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveHardwareStatus {
    Queried {
        compression: CompressionStatus,
        encryption: EncryptionStatus,
    },
    PermissionDenied,
    Unsupported,
}

impl DriveHardwareStatus {
    #[must_use]
    pub fn is_write_encryption_active(self) -> bool {
        matches!(
            self,
            Self::Queried { encryption, .. } if encryption.is_write_encryption_active()
        )
    }
}

/// Parse a SCSI `MODE SENSE (6)` response carrying Data Compression Mode Page `0x0F`.
#[must_use]
pub fn parse_mode_sense6_compression_page_0f(resp: &[u8]) -> Option<CompressionStatus> {
    if resp.len() < 4 {
        return None;
    }
    let avail = resp.len().min(1usize.saturating_add(usize::from(resp[0])));
    let bdl = usize::from(resp[3]);
    let p = 4usize.checked_add(bdl)?;
    if p + 2 > avail {
        return None;
    }
    // Reject subpage format (`SPF=1`, bit 6) or wrong page code.
    if (resp[p] & 0x40) != 0 || (resp[p] & 0x3F) != MODE_PAGE_DATA_COMPRESSION {
        return None;
    }
    let page_len = usize::from(resp[p + 1]);
    if page_len < 6 || p + 2 + page_len > avail {
        return None;
    }
    let dce = (resp[p + 2] & 0x80) != 0;
    let dcc = (resp[p + 2] & 0x40) != 0;
    let alg = u32::from_be_bytes([resp[p + 4], resp[p + 5], resp[p + 6], resp[p + 7]]);
    if !dcc && !dce {
        Some(CompressionStatus::NotCapable)
    } else if dce {
        Some(CompressionStatus::Enabled {
            algorithm: Some(alg),
            capable: Some(dcc),
        })
    } else {
        Some(CompressionStatus::Disabled { capable: Some(dcc) })
    }
}

/// Parse a SCSI `MODE SENSE (6)` response carrying Device Configuration Mode Page `0x10`
/// (fallback for drives without Page `0x0F`).
#[must_use]
pub fn parse_mode_sense6_dev_config_page_10(resp: &[u8]) -> Option<CompressionStatus> {
    if resp.len() < 4 {
        return None;
    }
    let avail = resp.len().min(1usize.saturating_add(usize::from(resp[0])));
    let bdl = usize::from(resp[3]);
    let p = 4usize.checked_add(bdl)?;
    if p + 2 > avail {
        return None;
    }
    if (resp[p] & 0x40) != 0 || (resp[p] & 0x3F) != MODE_PAGE_DEVICE_CONFIG {
        return None;
    }
    let page_len = usize::from(resp[p + 1]);
    // Byte 14 of Mode Page 0x10 is `SELECT DATA COMPRESSION ALGORITHM` (`SDCA`).
    if page_len < 13 || p + 15 > avail {
        return None;
    }
    let sdca = resp[p + 14];
    if sdca == 0 {
        Some(CompressionStatus::Disabled { capable: None })
    } else {
        Some(CompressionStatus::Enabled {
            algorithm: Some(u32::from(sdca)),
            capable: None,
        })
    }
}

/// Parse a SCSI `SECURITY PROTOCOL IN` (`0xA2`) Tape Data Encryption (`0x20`)
/// Data Encryption Status Page (`0x0020`).
#[must_use]
pub fn parse_tape_encryption_status_page_0020(resp: &[u8]) -> Option<EncryptionStatus> {
    if resp.len() < 12 {
        return None;
    }
    let page_code = u16::from_be_bytes([resp[0], resp[1]]);
    if page_code != PAGE_DATA_ENCRYPTION_STATUS {
        return None;
    }
    let page_len = usize::from(u16::from_be_bytes([resp[2], resp[3]]));
    let avail = resp.len().min(4usize.saturating_add(page_len));
    if page_len < 8 || avail < 12 {
        return None;
    }
    let encryption_mode = EncryptionMode::from_raw(resp[5]);
    let decryption_mode = DecryptionMode::from_raw(resp[6]);
    let algorithm_index = resp[7];
    let key_instance_counter = u32::from_be_bytes([resp[8], resp[9], resp[10], resp[11]]);
    Some(EncryptionStatus::Reported {
        encryption_mode,
        decryption_mode,
        algorithm_index,
        key_instance_counter,
    })
}

fn is_permission_error(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES))
}

fn is_unsupported_ioctl_error(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOTTY | libc::EINVAL | libc::ENOSYS)
    )
}

fn exec_retry_unit_attention<F>(
    exec: &mut F,
    cdb: &[u8],
    buf: &mut [u8],
) -> io::Result<SgIoOutcome>
where
    F: FnMut(&[u8], &mut [u8]) -> io::Result<SgIoOutcome>,
{
    for attempt in 0..3 {
        buf.fill(0);
        let outcome = exec(cdb, buf)?;
        if matches!(
            outcome,
            SgIoOutcome::CheckCondition {
                sense_key: Some(SCSI_SENSE_UNIT_ATTENTION),
                ..
            }
        ) && attempt < 2
        {
            continue;
        }
        return Ok(outcome);
    }
    unreachable!("loop returns on final attempt")
}

/// Query hardware compression and encryption state using an injectable `SG_IO` transport.
pub fn query_tape_hardware_status_with<F>(mut exec: F) -> DriveHardwareStatus
where
    F: FnMut(&[u8], &mut [u8]) -> io::Result<SgIoOutcome>,
{
    // Leave DBD=0 for broad tape-drive compatibility; both parsers skip any returned
    // block descriptors using header byte 3 (`block_descriptor_length`).
    const MODE_SENSE_0F: [u8; 6] = [
        MODE_SENSE6_OPCODE,
        0x00,
        MODE_PAGE_DATA_COMPRESSION,
        0x00,
        64,
        0x00,
    ];
    const MODE_SENSE_10: [u8; 6] = [
        MODE_SENSE6_OPCODE,
        0x00,
        MODE_PAGE_DEVICE_CONFIG,
        0x00,
        64,
        0x00,
    ];
    const SPIN_ENC_STATUS: [u8; 12] = [
        SECURITY_PROTOCOL_IN_OPCODE,
        SECURITY_PROTOCOL_TAPE_DATA_ENCRYPTION,
        0x00,
        0x20,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00,
        64,
        0x00,
        0x00,
    ];

    let mut buf = [0u8; 64];
    let compression = match exec_retry_unit_attention(&mut exec, &MODE_SENSE_0F, &mut buf) {
        Err(e) if is_permission_error(&e) => return DriveHardwareStatus::PermissionDenied,
        Err(e) if is_unsupported_ioctl_error(&e) => return DriveHardwareStatus::Unsupported,
        Ok(SgIoOutcome::Ok { transferred }) => {
            parse_mode_sense6_compression_page_0f(&buf[..transferred])
                .unwrap_or(CompressionStatus::Unavailable)
        }
        Ok(SgIoOutcome::CheckCondition {
            sense_key: Some(SCSI_SENSE_ILLEGAL_REQUEST),
            ..
        }) => match exec_retry_unit_attention(&mut exec, &MODE_SENSE_10, &mut buf) {
            Err(e) if is_permission_error(&e) => return DriveHardwareStatus::PermissionDenied,
            Err(e) if is_unsupported_ioctl_error(&e) => return DriveHardwareStatus::Unsupported,
            Ok(SgIoOutcome::Ok { transferred }) => {
                parse_mode_sense6_dev_config_page_10(&buf[..transferred])
                    .unwrap_or(CompressionStatus::Unavailable)
            }
            Ok(SgIoOutcome::CheckCondition {
                sense_key: Some(SCSI_SENSE_ILLEGAL_REQUEST),
                ..
            }) => CompressionStatus::Unsupported,
            Err(_) | Ok(_) => CompressionStatus::Unavailable,
        },
        Err(_) | Ok(_) => CompressionStatus::Unavailable,
    };

    let encryption = match exec_retry_unit_attention(&mut exec, &SPIN_ENC_STATUS, &mut buf) {
        Err(e) if is_permission_error(&e) => EncryptionStatus::PermissionDenied,
        Ok(SgIoOutcome::Ok { transferred }) => {
            parse_tape_encryption_status_page_0020(&buf[..transferred])
                .unwrap_or(EncryptionStatus::Unavailable)
        }
        Ok(SgIoOutcome::CheckCondition {
            sense_key: Some(SCSI_SENSE_ILLEGAL_REQUEST),
            ..
        }) => EncryptionStatus::Unsupported,
        Err(_) | Ok(_) => EncryptionStatus::Unavailable,
    };

    DriveHardwareStatus::Queried {
        compression,
        encryption,
    }
}

/// Query hardware compression and encryption state directly via read-only `SG_IO` on `fd`.
#[must_use]
pub fn query_tape_hardware_status(fd: RawFd) -> DriveHardwareStatus {
    query_tape_hardware_status_with(|cdb, buf| sg_io_read(fd, cdb, buf, SCSI_QUERY_TIMEOUT_MS))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_mode_sense_page_0f(bdl: usize, dce: bool, dcc: bool, alg: u32) -> Vec<u8> {
        let mut resp = vec![0u8; 4 + bdl + 16];
        resp[0] = u8::try_from(resp.len() - 1).unwrap();
        resp[3] = u8::try_from(bdl).unwrap();
        let p = 4 + bdl;
        resp[p] = 0x80 | MODE_PAGE_DATA_COMPRESSION; // PS=1, SPF=0, Page=0x0F
        resp[p + 1] = 0x0E;
        resp[p + 2] = (u8::from(dce) << 7) | (u8::from(dcc) << 6);
        resp[p + 3] = 0x80; // DDE=1
        resp[p + 4..p + 8].copy_from_slice(&alg.to_be_bytes());
        resp[p + 8..p + 12].copy_from_slice(&alg.to_be_bytes());
        resp
    }

    fn build_mode_sense_page_10(sdca: u8) -> Vec<u8> {
        let mut resp = vec![0u8; 4 + 16];
        resp[0] = u8::try_from(resp.len() - 1).unwrap();
        let p = 4;
        resp[p] = MODE_PAGE_DEVICE_CONFIG;
        resp[p + 1] = 0x0E;
        resp[p + 14] = sdca;
        resp
    }

    fn build_encryption_page_0020(
        enc_mode: u8,
        dec_mode: u8,
        alg_idx: u8,
        key_inst: u32,
    ) -> Vec<u8> {
        let mut resp = vec![0u8; 20];
        resp[0..2].copy_from_slice(&PAGE_DATA_ENCRYPTION_STATUS.to_be_bytes());
        resp[2..4].copy_from_slice(&16u16.to_be_bytes());
        resp[4] = 0x42; // scope
        resp[5] = enc_mode;
        resp[6] = dec_mode;
        resp[7] = alg_idx;
        resp[8..12].copy_from_slice(&key_inst.to_be_bytes());
        resp
    }

    #[test]
    fn parses_mode_sense_page_0f_with_and_without_block_descriptor() {
        let enabled = build_mode_sense_page_0f(0, true, true, 0x01);
        assert_eq!(
            parse_mode_sense6_compression_page_0f(&enabled),
            Some(CompressionStatus::Enabled {
                algorithm: Some(0x01),
                capable: Some(true),
            })
        );
        assert_eq!(
            parse_mode_sense6_compression_page_0f(&enabled)
                .unwrap()
                .to_string(),
            "enabled (alg=0x01)"
        );

        // Drive ignores DBD=1 and returns an 8-byte block descriptor.
        let disabled_with_bd = build_mode_sense_page_0f(8, false, true, 0x00);
        assert_eq!(
            parse_mode_sense6_compression_page_0f(&disabled_with_bd),
            Some(CompressionStatus::Disabled {
                capable: Some(true),
            })
        );

        let not_cap = build_mode_sense_page_0f(0, false, false, 0x00);
        assert_eq!(
            parse_mode_sense6_compression_page_0f(&not_cap),
            Some(CompressionStatus::NotCapable)
        );

        // Reject SPF=1 subpage format and truncated pages.
        let mut spf = enabled;
        spf[4] |= 0x40;
        assert_eq!(parse_mode_sense6_compression_page_0f(&spf), None);
        assert_eq!(parse_mode_sense6_compression_page_0f(&[0x03, 0, 0, 0]), None);
    }

    #[test]
    fn parses_encryption_status_page_0020_and_formats_modes() {
        let off = build_encryption_page_0020(0x00, 0x00, 0x00, 0);
        let parsed_off = parse_tape_encryption_status_page_0020(&off).unwrap();
        assert!(!parsed_off.is_write_encryption_active());
        assert_eq!(parsed_off.to_string(), "disabled");

        let on = build_encryption_page_0020(0x02, 0x03, 0x01, 7);
        let parsed_on = parse_tape_encryption_status_page_0020(&on).unwrap();
        assert!(parsed_on.is_write_encryption_active());
        assert_eq!(
            parsed_on.to_string(),
            "encrypt (alg_idx=0x01, key_instance=7, decrypt=mixed)"
        );

        let mixed_read = build_encryption_page_0020(0x00, 0x03, 0x01, 2);
        let parsed_mixed = parse_tape_encryption_status_page_0020(&mixed_read).unwrap();
        assert!(!parsed_mixed.is_write_encryption_active());
        assert_eq!(parsed_mixed.to_string(), "disabled (decrypt=mixed)");

        // Wrong page code or truncated buffer rejected cleanly.
        let mut wrong = off;
        wrong[1] = 0x21;
        assert_eq!(parse_tape_encryption_status_page_0020(&wrong), None);
        assert_eq!(parse_tape_encryption_status_page_0020(&wrong[..8]), None);
    }

    #[test]
    fn query_handles_ua_retry_page10_fallback_eperm_and_unsupported() {
        // 1. UNIT ATTENTION retry + Page 0x0F unsupported -> Page 0x10 fallback + encryption unsupported.
        let mut calls = 0usize;
        let st = query_tape_hardware_status_with(|cdb, buf| {
            calls += 1;
            match (calls, cdb[0], cdb[2]) {
                (1, MODE_SENSE6_OPCODE, MODE_PAGE_DATA_COMPRESSION) => {
                    Ok(SgIoOutcome::CheckCondition {
                        sense_key: Some(SCSI_SENSE_UNIT_ATTENTION),
                        asc: Some(0x28),
                        ascq: Some(0x00),
                    })
                }
                (2, MODE_SENSE6_OPCODE, MODE_PAGE_DATA_COMPRESSION) => {
                    Ok(SgIoOutcome::CheckCondition {
                        sense_key: Some(SCSI_SENSE_ILLEGAL_REQUEST),
                        asc: Some(0x24),
                        ascq: Some(0x00),
                    })
                }
                (3, MODE_SENSE6_OPCODE, MODE_PAGE_DEVICE_CONFIG) => {
                    let resp = build_mode_sense_page_10(0x01);
                    buf[..resp.len()].copy_from_slice(&resp);
                    Ok(SgIoOutcome::Ok {
                        transferred: resp.len(),
                    })
                }
                (4, SECURITY_PROTOCOL_IN_OPCODE, 0x00) => Ok(SgIoOutcome::CheckCondition {
                    sense_key: Some(SCSI_SENSE_ILLEGAL_REQUEST),
                    asc: Some(0x20),
                    ascq: Some(0x00),
                }),
                other => panic!("unexpected SCSI call {other:?}"),
            }
        });
        assert_eq!(
            st,
            DriveHardwareStatus::Queried {
                compression: CompressionStatus::Enabled {
                    algorithm: Some(0x01),
                    capable: None,
                },
                encryption: EncryptionStatus::Unsupported,
            }
        );

        // 2. EPERM short-circuits to PermissionDenied on first SG_IO call.
        let mut perm_calls = 0usize;
        let denied = query_tape_hardware_status_with(|_, _| {
            perm_calls += 1;
            Err(io::Error::from_raw_os_error(libc::EPERM))
        });
        assert_eq!(denied, DriveHardwareStatus::PermissionDenied);
        assert_eq!(perm_calls, 1);

        // 3. ENOTTY short-circuits to Unsupported.
        let unsup = query_tape_hardware_status_with(|_, _| {
            Err(io::Error::from_raw_os_error(libc::ENOTTY))
        });
        assert_eq!(unsup, DriveHardwareStatus::Unsupported);
    }
}
