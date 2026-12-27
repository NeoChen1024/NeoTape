//! Shared CLI argument helpers, signature loading, and exit-code handling for NeoTape binaries.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::ArgMatches;
use neotape_core::common::{hex_encode, parse_byte_size};
use neotape_core::format::{ChannelType, PayloadKind};
use neotape_core::signature::{TrustedKeyRing, load_signify_public_key};
use neotape_core::validate::SignaturePolicy;
use neotape_media::tape::MediaSource;

/// Shared exit status codes matching the NeoTape CLI contract.
pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_VOLUME_FULL: u8 = 3;

/// Structured CLI error distinguishing exit status 2 (usage) from status 1 (runtime).
#[derive(Debug)]
pub enum CliError {
    Usage(String),
    Runtime(String),
}

impl CliError {
    pub fn usage(msg: impl Into<String>) -> Self {
        Self::Usage(msg.into())
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self::Runtime(msg.into())
    }
}

/// Run a CLI body and map [`CliError`] to standardized stderr diagnostics and exit codes.
pub fn run_cli(program: &str, body: impl FnOnce() -> Result<u8, CliError>) -> ExitCode {
    match body() {
        Ok(code) => ExitCode::from(code),
        Err(CliError::Usage(msg)) => {
            eprintln!("{program}: {msg}");
            ExitCode::from(EXIT_USAGE)
        }
        Err(CliError::Runtime(msg)) => {
            eprintln!("{program}: error: {msg}");
            ExitCode::from(EXIT_ERROR)
        }
    }
}

/// Temporary placeholder entrypoint for binaries not yet migrated to Rust.
pub fn unimplemented_bin(name: &str) -> ExitCode {
    eprintln!("{name}: Rust implementation pending");
    ExitCode::from(EXIT_ERROR)
}

/// Extract repeatable `--tape` and `--spool` arguments in exact command-line order.
#[must_use]
pub fn collect_ordered_media_sources(matches: &ArgMatches) -> Vec<MediaSource> {
    let mut indexed: Vec<(usize, MediaSource)> = Vec::new();
    if let (Some(indices), Some(values)) = (
        matches.indices_of("tape"),
        matches.get_many::<PathBuf>("tape"),
    ) {
        for (idx, path) in indices.zip(values) {
            indexed.push((idx, MediaSource::Tape(path.clone())));
        }
    }
    if let (Some(indices), Some(values)) = (
        matches.indices_of("spool"),
        matches.get_many::<PathBuf>("spool"),
    ) {
        for (idx, path) in indices.zip(values) {
            indexed.push((idx, MediaSource::Spool(path.clone())));
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    indexed.into_iter().map(|(_, src)| src).collect()
}

/// Build a [`SignaturePolicy`] from repeatable `--verify-key` paths and `--require-signed`.
pub fn load_signature_policy(
    verify_keys: &[PathBuf],
    require_signed: bool,
) -> Result<SignaturePolicy, CliError> {
    if require_signed && verify_keys.is_empty() {
        return Err(CliError::usage(
            "--require-signed requires at least one --verify-key",
        ));
    }
    if verify_keys.is_empty() {
        return Ok(SignaturePolicy::IntegrityOnly);
    }
    let mut ring = TrustedKeyRing::new();
    for path in verify_keys {
        let key = load_signify_public_key(path)
            .map_err(|e| CliError::runtime(format!("load verify key {}: {e}", path.display())))?;
        ring.insert(key)
            .map_err(|e| CliError::runtime(format!("load verify key {}: {e}", path.display())))?;
    }
    if require_signed {
        Ok(SignaturePolicy::RequireSigned(ring))
    } else {
        Ok(SignaturePolicy::Verify(ring))
    }
}

/// `clap`-compatible value parser for positive byte-size strings (`K`/`M`/`G`/`T`).
pub fn parse_size_arg(text: &str, name: &str, min: u64, max: u64) -> Result<u64, String> {
    parse_byte_size(text, name, min, max).map_err(|e| e.to_string())
}

/// Open an output file or stdout (`None` or `"-"`).
pub fn open_output_writer(path: Option<&Path>) -> io::Result<Box<dyn Write>> {
    match path {
        None => Ok(Box::new(BufWriter::new(io::stdout().lock()))),
        Some(p) if p.as_os_str() == "-" => Ok(Box::new(BufWriter::new(io::stdout().lock()))),
        Some(p) => Ok(Box::new(BufWriter::new(File::create(p)?))),
    }
}

/// Canonical display name for `payload_kind`.
#[must_use]
pub fn payload_kind_name(kind: PayloadKind) -> &'static str {
    match kind {
        PayloadKind::Raw => "payload_raw",
        PayloadKind::Pax => "payload_pax",
    }
}

/// Canonical display name for `channel_type`.
#[must_use]
pub fn channel_type_name(ch: ChannelType) -> &'static str {
    match ch {
        ChannelType::Content => "ch_content",
        ChannelType::Catalog => "ch_catalog",
        ChannelType::ArchiveEnd => "archive_end",
    }
}

/// Format a 32-byte UID as `"none"` when all zero, or 64 lowercase hex digits otherwise.
#[must_use]
pub fn format_uid_or_none(uid: &[u8; 32]) -> String {
    if uid.iter().all(|&b| b == 0) {
        "none".to_owned()
    } else {
        hex_encode(uid)
    }
}
