//! Core models shared by every other crate: what a photo *is* on disk, how
//! RAW+JPEG pairs are grouped, the culling marks a photographer applies, and a
//! small TIFF/IFD reader that both preview extraction and metadata use.
//!
//! This crate has no I/O beyond directory scanning and never touches image
//! pixels.

pub mod fileops;
pub mod folder;
pub mod item;
pub mod marks;
pub mod paths;
pub mod sidecars;
pub mod tiff;

pub use folder::{scan, ScanError, ScanOptions, ScanResult};
pub use item::{Kind, PhotoItem, Variant};
pub use marks::{ColorClass, ColorClassScheme, Marks, Rating};
pub use paths::{open_private_append, project_dirs, tighten_private, write_private};
