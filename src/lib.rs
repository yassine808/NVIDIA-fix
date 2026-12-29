//! NVIDIA-Fix recovery engine.
//!
//! Everything the app does runs in Rust: the engine inspects MP4 samples
//! itself and shells out to ffmpeg/ffprobe only for probing, stream-copy
//! cutting and decode verification. No Node, Electron or Python at runtime.

pub mod analyze;
pub mod cancel;
pub mod cli;
pub mod duplication;
pub mod errors;
pub mod probe;
pub mod process;
pub mod rebuild;
pub mod tools;
pub mod types;
pub mod verify;
