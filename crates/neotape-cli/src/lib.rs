//! Shared CLI argument helpers and exit-code handling for NeoTape binaries.

use std::process::ExitCode;

/// Shared exit status codes matching the NeoTape CLI contract.
pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const EXIT_VOLUME_FULL: u8 = 3;

/// Temporary placeholder entrypoint for binaries not yet migrated to Rust.
#[must_use]
pub fn unimplemented_bin(name: &str) -> ExitCode {
    eprintln!("{name}: Rust implementation pending");
    ExitCode::from(EXIT_ERROR)
}
