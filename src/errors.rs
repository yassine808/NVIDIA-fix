//! Errors with messages suitable for the CLI and the UI.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    General,
    UnsupportedMedia,
    NoCleanKeyframe,
    Processing,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NvidiaFixError {
    pub kind: ErrorKind,
    pub message: String,
}

impl NvidiaFixError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::General,
            message: message.into(),
        }
    }

    pub fn unsupported_media(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::UnsupportedMedia,
            message: message.into(),
        }
    }

    pub fn no_clean_keyframe(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::NoCleanKeyframe,
            message: message.into(),
        }
    }

    pub fn processing(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Processing,
            message: message.into(),
        }
    }

    pub fn cancelled() -> Self {
        Self {
            kind: ErrorKind::Cancelled,
            message: "Recovery cancelled.".to_string(),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.kind == ErrorKind::Cancelled
    }
}

impl fmt::Display for NvidiaFixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NvidiaFixError {}

pub type Result<T> = std::result::Result<T, NvidiaFixError>;
