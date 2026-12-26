//! OpenBSD `signify`-compatible Ed25519 key loading, frame signing, and 104-byte
//! challenge-response authentication.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha512};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::common::hex_encode;
use crate::format::{
    ARCHIVE_UID_SIZE, ArchiveUid, DOMAIN_AUTH, DOMAIN_FRAME, ED25519_SIG_SIZE, Hash, KEY_ID_SIZE,
    KeyId, SIGNATURE_SIZE, SignatureBytes,
};

const COMMENT_HEADER: &str = "untrusted comment: ";
const PK_ALG: &[u8; 2] = b"Ed";
const KDF_ALG: &[u8; 2] = b"BK";
const PUBKEY_BLOB_SIZE: usize = 42;
const SECKEY_BLOB_SIZE: usize = 104;
const SALT_SIZE: usize = 16;
const CHECKSUM_SIZE: usize = 8;

/// Size of an `auth_challenge` nonce (32 bytes).
pub const AUTH_NONCE_SIZE: usize = 32;
/// Size of an `auth_response` payload (`32B archive_uid || 8B key_id || 64B Ed25519 sig`).
pub const AUTH_RESPONSE_SIZE: usize = ARCHIVE_UID_SIZE + KEY_ID_SIZE + ED25519_SIG_SIZE;

pub type AuthNonce = [u8; AUTH_NONCE_SIZE];
pub type AuthResponseBytes = [u8; AUTH_RESPONSE_SIZE];

/// Errors produced when loading signify keys or verifying signatures.
#[derive(Debug, Error)]
pub enum SignatureError {
    #[error("I/O error reading {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid signify key format: {0}")]
    InvalidFormat(String),
    #[error("encrypted secret key requires a passphrase")]
    PassphraseRequired,
    #[error("empty passphrase for encrypted secret key")]
    EmptyPassphrase,
    #[error("incorrect passphrase or corrupted secret key")]
    IncorrectPassphrase,
    #[error("bcrypt_pbkdf failed: {0}")]
    KdfFailed(String),
    #[error("duplicate key ID {0} with conflicting public key")]
    DuplicateKeyId(String),
    #[error("unknown signing key ID {0}")]
    UnknownKeyId(String),
    #[error("invalid Ed25519 signature")]
    InvalidSignature,
    #[error("auth_response contains all-zero archive_uid")]
    ZeroAuthArchiveUid,
    #[error("CSPRNG failure: {0}")]
    RandomFailed(String),
}

/// Parsed OpenBSD `signify` Ed25519 public key.
#[derive(Clone, PartialEq, Eq)]
pub struct SignifyPublicKey {
    pub key_id: KeyId,
    pub verifying_key: VerifyingKey,
    pub comment: String,
}

impl fmt::Debug for SignifyPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignifyPublicKey")
            .field("key_id", &hex_encode(&self.key_id))
            .field("comment", &self.comment)
            .finish_non_exhaustive()
    }
}

/// Parsed OpenBSD `signify` Ed25519 secret key. Key bytes are zeroized on drop.
pub struct SignifySecretKey {
    pub key_id: KeyId,
    signing_key: SigningKey,
    pub comment: String,
}

impl fmt::Debug for SignifySecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignifySecretKey")
            .field("key_id", &hex_encode(&self.key_id))
            .field("comment", &self.comment)
            .finish_non_exhaustive()
    }
}

impl SignifySecretKey {
    #[must_use]
    pub fn public_key(&self) -> SignifyPublicKey {
        SignifyPublicKey {
            key_id: self.key_id,
            verifying_key: self.signing_key.verifying_key(),
            comment: self.comment.clone(),
        }
    }
}

/// Collection of trusted public keys indexed by 8-byte key ID.
///
/// Per `04-validation.md` and `07-tcp-protocol.md`, inserting two distinct public keys
/// that share an 8-byte key ID is rejected.
#[derive(Debug, Clone, Default)]
pub struct TrustedKeyRing {
    keys: HashMap<KeyId, SignifyPublicKey>,
}

impl TrustedKeyRing {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, key: SignifyPublicKey) -> Result<(), SignatureError> {
        if let Some(existing) = self.keys.get(&key.key_id) {
            if existing.verifying_key.to_bytes() != key.verifying_key.to_bytes() {
                return Err(SignatureError::DuplicateKeyId(hex_encode(&key.key_id)));
            }
            return Ok(());
        }
        self.keys.insert(key.key_id, key);
        Ok(())
    }

    #[must_use]
    pub fn get(&self, key_id: &KeyId) -> Option<&SignifyPublicKey> {
        self.keys.get(key_id)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }
}

fn parse_armored_blob<const N: usize>(text: &str) -> Result<(String, [u8; N]), SignatureError> {
    let (first_line, rest) = text
        .split_once('\n')
        .ok_or_else(|| SignatureError::InvalidFormat("missing newline after comment".to_owned()))?;
    let first_line = first_line.strip_suffix('\r').unwrap_or(first_line);
    let comment = first_line
        .strip_prefix(COMMENT_HEADER)
        .ok_or_else(|| SignatureError::InvalidFormat("invalid signify comment header".to_owned()))?;

    let (b64_line, trailing) = match rest.split_once('\n') {
        Some((line, tail)) => (line, tail),
        None => (rest, ""),
    };
    let b64_line = b64_line.strip_suffix('\r').unwrap_or(b64_line);
    if b64_line.is_empty() {
        return Err(SignatureError::InvalidFormat(
            "missing base64 payload".to_owned(),
        ));
    }
    if b64_line.len() > 2048 {
        return Err(SignatureError::InvalidFormat(
            "base64 payload too large".to_owned(),
        ));
    }
    if !trailing.bytes().all(|b| b == b'\r' || b == b'\n') {
        return Err(SignatureError::InvalidFormat(
            "unexpected trailing data after base64 payload".to_owned(),
        ));
    }

    let decoded = Zeroizing::new(
        BASE64_STANDARD
            .decode(b64_line)
            .map_err(|e| SignatureError::InvalidFormat(format!("invalid base64 payload: {e}")))?,
    );
    if decoded.len() != N {
        return Err(SignatureError::InvalidFormat(format!(
            "expected {N}-byte decoded blob, got {}",
            decoded.len()
        )));
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&decoded);
    Ok((comment.to_owned(), out))
}

/// Parse an OpenBSD `signify` `.pub` text blob.
pub fn parse_signify_public_key(text: &str) -> Result<SignifyPublicKey, SignatureError> {
    let (comment, blob) = parse_armored_blob::<PUBKEY_BLOB_SIZE>(text)?;
    if &blob[0..2] != PK_ALG {
        return Err(SignatureError::InvalidFormat(
            "unsupported public key algorithm".to_owned(),
        ));
    }
    let key_id: KeyId = blob[2..10].try_into().expect("8 bytes");
    let pk_bytes: [u8; 32] = blob[10..42].try_into().expect("32 bytes");
    let verifying_key = VerifyingKey::from_bytes(&pk_bytes)
        .map_err(|e| SignatureError::InvalidFormat(format!("invalid Ed25519 public key: {e}")))?;
    Ok(SignifyPublicKey {
        key_id,
        verifying_key,
        comment,
    })
}

/// Load an OpenBSD `signify` `.pub` file from disk.
pub fn load_signify_public_key(path: &Path) -> Result<SignifyPublicKey, SignatureError> {
    let text = fs::read_to_string(path).map_err(|source| SignatureError::Io {
        path: path.display().to_string(),
        source,
    })?;
    parse_signify_public_key(&text)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Parse an OpenBSD `signify` `.sec` text blob, decrypting with `passphrase` if `rounds > 0`.
pub fn parse_signify_secret_key(
    text: &str,
    passphrase: Option<&[u8]>,
) -> Result<SignifySecretKey, SignatureError> {
    let (comment, raw_blob) = parse_armored_blob::<SECKEY_BLOB_SIZE>(text)?;
    let blob = Zeroizing::new(raw_blob);
    if &blob[0..2] != PK_ALG {
        return Err(SignatureError::InvalidFormat(
            "unsupported secret key algorithm".to_owned(),
        ));
    }
    if &blob[2..4] != KDF_ALG {
        return Err(SignatureError::InvalidFormat(
            "unsupported secret key KDF".to_owned(),
        ));
    }

    let rounds = u32::from_be_bytes(blob[4..8].try_into().expect("4 bytes"));
    let salt = &blob[8..8 + SALT_SIZE];
    let expected_checksum = &blob[24..24 + CHECKSUM_SIZE];
    let key_id: KeyId = blob[32..40].try_into().expect("8 bytes");

    let mut xor_key = Zeroizing::new([0u8; 64]);
    if rounds != 0 {
        let Some(pass) = passphrase else {
            return Err(SignatureError::PassphraseRequired);
        };
        if pass.is_empty() {
            return Err(SignatureError::EmptyPassphrase);
        }
        bcrypt_pbkdf::bcrypt_pbkdf(pass, salt, rounds, xor_key.as_mut())
            .map_err(|e| SignatureError::KdfFailed(e.to_string()))?;
    }

    let mut keypair = Zeroizing::new([0u8; 64]);
    for i in 0..64 {
        keypair[i] = blob[40 + i] ^ xor_key[i];
    }

    let digest = Sha512::digest(keypair.as_ref());
    if !ct_eq(&digest[..CHECKSUM_SIZE], expected_checksum) {
        return Err(SignatureError::IncorrectPassphrase);
    }

    let signing_key = SigningKey::from_keypair_bytes(&keypair)
        .map_err(|e| SignatureError::InvalidFormat(format!("invalid Ed25519 keypair: {e}")))?;

    Ok(SignifySecretKey {
        key_id,
        signing_key,
        comment,
    })
}

/// Load an OpenBSD `signify` `.sec` file from disk.
pub fn load_signify_secret_key(
    path: &Path,
    passphrase: Option<&[u8]>,
) -> Result<SignifySecretKey, SignatureError> {
    let text = Zeroizing::new(fs::read_to_string(path).map_err(|source| SignatureError::Io {
        path: path.display().to_string(),
        source,
    })?);
    parse_signify_secret_key(&text, passphrase)
}

/// Read a single-line passphrase file (stripping one trailing `\n` or `\r\n`), rejecting NULs.
pub fn read_passphrase_file(path: &Path) -> Result<Zeroizing<Vec<u8>>, SignatureError> {
    let mut bytes = Zeroizing::new(fs::read(path).map_err(|source| SignatureError::Io {
        path: path.display().to_string(),
        source,
    })?);
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if bytes.contains(&0) {
        return Err(SignatureError::InvalidFormat(
            "passphrase file must not contain NUL bytes".to_owned(),
        ));
    }
    Ok(bytes)
}

/// Extract the 8-byte key ID from a 72-byte frame signature field.
#[must_use]
pub fn signature_key_id(signature: &SignatureBytes) -> KeyId {
    signature[0..KEY_ID_SIZE].try_into().expect("8 bytes")
}

/// Produce a 72-byte frame signature (`key_id || Ed25519("NeoTape-frame\0" || frame_hash)`).
#[must_use]
pub fn sign_frame_hash(key: &SignifySecretKey, frame_hash: &Hash) -> SignatureBytes {
    let mut msg = [0u8; DOMAIN_FRAME.len() + 32];
    msg[..DOMAIN_FRAME.len()].copy_from_slice(DOMAIN_FRAME);
    msg[DOMAIN_FRAME.len()..].copy_from_slice(frame_hash);
    let sig: Signature = key.signing_key.sign(&msg);
    let mut out = [0u8; SIGNATURE_SIZE];
    out[0..KEY_ID_SIZE].copy_from_slice(&key.key_id);
    out[KEY_ID_SIZE..SIGNATURE_SIZE].copy_from_slice(&sig.to_bytes());
    out
}

/// Verify a 72-byte frame signature against `key`.
#[must_use]
pub fn verify_frame_hash_signature(
    signature: &SignatureBytes,
    frame_hash: &Hash,
    key: &SignifyPublicKey,
) -> bool {
    if signature[0..KEY_ID_SIZE] != key.key_id {
        return false;
    }
    let sig_bytes: [u8; ED25519_SIG_SIZE] = signature[KEY_ID_SIZE..SIGNATURE_SIZE]
        .try_into()
        .expect("64 bytes");
    let sig = Signature::from_bytes(&sig_bytes);
    let mut msg = [0u8; DOMAIN_FRAME.len() + 32];
    msg[..DOMAIN_FRAME.len()].copy_from_slice(DOMAIN_FRAME);
    msg[DOMAIN_FRAME.len()..].copy_from_slice(frame_hash);
    key.verifying_key.verify_strict(&msg, &sig).is_ok()
}

/// Generate a fresh 32-byte CSPRNG challenge nonce.
pub fn random_auth_nonce() -> Result<AuthNonce, SignatureError> {
    let mut nonce = [0u8; AUTH_NONCE_SIZE];
    getrandom::fill(&mut nonce).map_err(|e| SignatureError::RandomFailed(e.to_string()))?;
    Ok(nonce)
}

/// Produce a 104-byte `auth_response` (`archive_uid || key_id || Ed25519("NeoTape-auth\0" || nonce || archive_uid)`).
pub fn sign_auth_response(
    key: &SignifySecretKey,
    nonce: &AuthNonce,
    archive_uid: &ArchiveUid,
) -> Result<AuthResponseBytes, SignatureError> {
    if *archive_uid == [0u8; ARCHIVE_UID_SIZE] {
        return Err(SignatureError::ZeroAuthArchiveUid);
    }
    let mut msg = [0u8; DOMAIN_AUTH.len() + AUTH_NONCE_SIZE + ARCHIVE_UID_SIZE];
    msg[..DOMAIN_AUTH.len()].copy_from_slice(DOMAIN_AUTH);
    msg[DOMAIN_AUTH.len()..DOMAIN_AUTH.len() + AUTH_NONCE_SIZE].copy_from_slice(nonce);
    msg[DOMAIN_AUTH.len() + AUTH_NONCE_SIZE..].copy_from_slice(archive_uid);

    let sig: Signature = key.signing_key.sign(&msg);
    let mut out = [0u8; AUTH_RESPONSE_SIZE];
    out[0..ARCHIVE_UID_SIZE].copy_from_slice(archive_uid);
    out[ARCHIVE_UID_SIZE..ARCHIVE_UID_SIZE + KEY_ID_SIZE].copy_from_slice(&key.key_id);
    out[ARCHIVE_UID_SIZE + KEY_ID_SIZE..].copy_from_slice(&sig.to_bytes());
    Ok(out)
}

/// Verify a 104-byte `auth_response` against `keyring` and return `(archive_uid, key_id)`.
pub fn verify_auth_response(
    response: &AuthResponseBytes,
    nonce: &AuthNonce,
    keyring: &TrustedKeyRing,
) -> Result<(ArchiveUid, KeyId), SignatureError> {
    let archive_uid: ArchiveUid = response[0..ARCHIVE_UID_SIZE].try_into().expect("32 bytes");
    if archive_uid == [0u8; ARCHIVE_UID_SIZE] {
        return Err(SignatureError::ZeroAuthArchiveUid);
    }
    let key_id: KeyId = response[ARCHIVE_UID_SIZE..ARCHIVE_UID_SIZE + KEY_ID_SIZE]
        .try_into()
        .expect("8 bytes");
    let key = keyring
        .get(&key_id)
        .ok_or_else(|| SignatureError::UnknownKeyId(hex_encode(&key_id)))?;
    let sig_bytes: [u8; ED25519_SIG_SIZE] = response[ARCHIVE_UID_SIZE + KEY_ID_SIZE..]
        .try_into()
        .expect("64 bytes");
    let sig = Signature::from_bytes(&sig_bytes);

    let mut msg = [0u8; DOMAIN_AUTH.len() + AUTH_NONCE_SIZE + ARCHIVE_UID_SIZE];
    msg[..DOMAIN_AUTH.len()].copy_from_slice(DOMAIN_AUTH);
    msg[DOMAIN_AUTH.len()..DOMAIN_AUTH.len() + AUTH_NONCE_SIZE].copy_from_slice(nonce);
    msg[DOMAIN_AUTH.len() + AUTH_NONCE_SIZE..].copy_from_slice(&archive_uid);

    key.verifying_key
        .verify_strict(&msg, &sig)
        .map_err(|_| SignatureError::InvalidSignature)?;
    Ok((archive_uid, key_id))
}
