//! Internal utilities shared across crates of the library.
//!
//! Not part of the public API.

pub mod json_error;
pub mod normal;

pub use json_error::JsonParseError;
