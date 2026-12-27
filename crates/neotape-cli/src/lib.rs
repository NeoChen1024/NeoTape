//! Shared CLI argument helpers, signature loading, and exit-code handling for NeoTape binaries.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::ArgMatches;
use neotape_core::common::{
    hex_decode_fixed, hex_decode_lower, hex_encode, parse_byte_size, parse_created_utc_arg,
};
use neotape_core::format::{
    ARCHIVE_UID_SIZE, ArchiveUid, ChannelType, MAX_BLOCK_SIZE, MIN_BLOCK_SIZE, PayloadKind,
    derive_archive_uid, derive_random_archive_uid, encode_archive_name, validate_archive_uid,
};
use neotape_core::signature::{
    SignifySecretKey, TrustedKeyRing, load_signify_public_key, load_signify_secret_key,
    read_passphrase_file,
};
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

/// Output writer that publishes regular files atomically via a sibling temp file + rename
/// (preventing truncated outputs on error and avoiding in-place self-truncation such as `-p X -o X`).
pub struct AtomicOutputWriter {
    inner: Option<BufWriter<Box<dyn Write>>>,
    temp_path: Option<PathBuf>,
    final_path: Option<PathBuf>,
}

impl std::fmt::Debug for AtomicOutputWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AtomicOutputWriter")
            .field("temp_path", &self.temp_path)
            .field("final_path", &self.final_path)
            .finish_non_exhaustive()
    }
}

static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl AtomicOutputWriter {
    /// Open stdout (`None` or `"-"`), a non-regular device directly, or a sibling temp file
    /// that will be atomically renamed to `path` on [`Self::finish`].
    pub fn open(path: Option<&Path>) -> io::Result<Self> {
        let Some(dest) = path.filter(|p| p.as_os_str() != "-") else {
            return Ok(Self {
                inner: Some(BufWriter::with_capacity(
                    256 * 1024,
                    Box::new(io::stdout().lock()),
                )),
                temp_path: None,
                final_path: None,
            });
        };

        // Write directly to non-regular destinations (for example /dev/null or a FIFO).
        if let Ok(meta) = fs::symlink_metadata(dest)
            && !meta.is_file()
        {
            let file = OpenOptions::new().write(true).open(dest)?;
            return Ok(Self {
                inner: Some(BufWriter::with_capacity(256 * 1024, Box::new(file))),
                temp_path: None,
                final_path: None,
            });
        }

        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("neotape");
        let pid = std::process::id();
        let mut attempt = 0u64;
        loop {
            let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
            match OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(file) => {
                    return Ok(Self {
                        inner: Some(BufWriter::with_capacity(256 * 1024, Box::new(file))),
                        temp_path: Some(tmp),
                        final_path: Some(dest.to_path_buf()),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 32 => {
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Flush buffered bytes and atomically rename the temporary file to its destination.
    pub fn finish(mut self) -> io::Result<()> {
        if let Some(mut w) = self.inner.take() {
            w.flush()?;
        }
        if let (Some(tmp), Some(dest)) = (self.temp_path.take(), self.final_path.take()) {
            // Best-effort fsync before publish so power loss does not yield a 0-byte renamed file.
            if let Ok(f) = File::open(&tmp) {
                let _ = f.sync_all();
            }
            if let Err(err) = fs::rename(&tmp, &dest) {
                let _ = fs::remove_file(&tmp);
                return Err(err);
            }
        }
        Ok(())
    }
}

impl Write for AtomicOutputWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner
            .as_mut()
            .expect("writer open")
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.as_mut().expect("writer open").flush()
    }
}

impl Drop for AtomicOutputWriter {
    fn drop(&mut self) {
        self.inner = None;
        if let Some(tmp) = self.temp_path.take() {
            let _ = fs::remove_file(tmp);
        }
    }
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

/// Return current UTC Unix epoch seconds.
#[must_use]
pub fn current_utc_seconds() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_secs()).unwrap_or(0),
    }
}

/// Parse `--block-size <SIZE>` (`4K..=8M`, multiple of 1 KiB) into `volume_block_size_kib`.
pub fn parse_block_size_kib_arg(text: &str) -> Result<u16, String> {
    let min = u64::try_from(MIN_BLOCK_SIZE).expect("fits");
    let max = u64::try_from(MAX_BLOCK_SIZE).expect("fits");
    let bytes = parse_byte_size(text, "block size", min, max).map_err(|e| e.to_string())?;
    if !bytes.is_multiple_of(1024) {
        return Err("block size must be a multiple of 1 KiB".to_owned());
    }
    u16::try_from(bytes / 1024).map_err(|_| "block size KiB out of range".to_owned())
}

/// Parse `--created-utc <EPOCH|YYYY-MM-DDTHH:MM:SSZ|none>`.
pub fn parse_created_utc_cli(text: &str) -> Result<i64, String> {
    parse_created_utc_arg(text).map_err(|e| e.to_string())
}

/// Parse a 64-character lowercase hexadecimal 32-byte UID argument.
pub fn parse_uid_hex_arg(text: &str) -> Result<ArchiveUid, String> {
    hex_decode_fixed::<ARCHIVE_UID_SIZE>(text, "archive UID").map_err(|e| e.to_string())
}

/// Raw salt bytes parsed from `--uid-salt` (wrapped in a newtype so `clap` does not
/// interpret `Option<Vec<u8>>` as a repeatable `u8` option).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UidSalt(pub Vec<u8>);

impl UidSalt {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Parse `--uid-salt <STR>`: `hex:<HEX>` decodes raw bytes; any other value uses raw UTF-8 bytes.
pub fn parse_uid_salt_arg(text: &str) -> Result<UidSalt, String> {
    if let Some(hex_str) = text.strip_prefix("hex:") {
        hex_decode_lower(hex_str, "uid-salt")
            .map(UidSalt)
            .map_err(|e| e.to_string())
    } else {
        Ok(UidSalt(text.as_bytes().to_vec()))
    }
}

/// Resolve the 32-byte `archive_uid` from explicit `--archive-uid`, `--uid-salt`, or CSPRNG.
pub fn resolve_archive_uid(
    explicit_uid: Option<ArchiveUid>,
    uid_salt: Option<&[u8]>,
    payload_kind: PayloadKind,
    block_size_kib: u16,
    archive_name: &str,
    base_archive_uid: &ArchiveUid,
    created_utc: i64,
) -> Result<ArchiveUid, CliError> {
    encode_archive_name(archive_name).map_err(|e| CliError::usage(e.to_string()))?;
    if explicit_uid.is_some() && uid_salt.is_some() {
        return Err(CliError::usage(
            "--archive-uid and --uid-salt are mutually exclusive",
        ));
    }
    if let Some(uid) = explicit_uid {
        validate_archive_uid(&uid, base_archive_uid)
            .map_err(|e| CliError::usage(e.to_string()))?;
        return Ok(uid);
    }
    if let Some(salt) = uid_salt {
        derive_archive_uid(
            payload_kind,
            block_size_kib,
            archive_name,
            base_archive_uid,
            created_utc,
            salt,
        )
        .map_err(|e| CliError::runtime(e.to_string()))
    } else {
        derive_random_archive_uid(
            payload_kind,
            block_size_kib,
            archive_name,
            base_archive_uid,
            created_utc,
        )
        .map_err(|e| CliError::runtime(e.to_string()))
    }
}

/// Load an optional signify secret signing key (`--sign-key` + optional `--sign-passphrase-file`).
pub fn load_optional_signer(
    sign_key: Option<&Path>,
    passphrase_file: Option<&Path>,
) -> Result<Option<SignifySecretKey>, CliError> {
    if passphrase_file.is_some() && sign_key.is_none() {
        return Err(CliError::usage(
            "--sign-passphrase-file requires --sign-key",
        ));
    }
    let Some(key_path) = sign_key else {
        return Ok(None);
    };
    let pass = if let Some(pf) = passphrase_file {
        Some(
            read_passphrase_file(pf).map_err(|e| {
                CliError::runtime(format!("read passphrase file {}: {e}", pf.display()))
            })?,
        )
    } else {
        None
    };
    let key = load_signify_secret_key(key_path, pass.as_ref().map(|z| z.as_slice()))
        .map_err(|e| CliError::runtime(format!("load sign key {}: {e}", key_path.display())))?;
    Ok(Some(key))
}
