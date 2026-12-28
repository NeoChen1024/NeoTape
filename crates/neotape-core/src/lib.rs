//! Core NeoTape data formats, validation, cryptography, and protocol codecs.
//!
//! This crate is 100% safe Rust with no OS device or network dependencies.

pub mod common;
pub mod format;
pub mod plan;
pub mod protocol;
pub mod resume;
pub mod signature;
pub mod summary;
pub mod validate;
