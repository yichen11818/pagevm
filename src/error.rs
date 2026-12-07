use std::fmt;
use std::io;

/// Unified error type for PageVM operations.
#[derive(Debug)]
pub enum PageVmError {
    Io(io::Error),
    Format(String),
    ChecksumMismatch { expected: u32, actual: u32 },
    NotFound(String),
    InvalidQuery(String),
    BudgetExceeded(String),
    Llm(String),
    Json(serde_json::Error),
    Regex(regex::Error),
}

impl fmt::Display for PageVmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Format(msg) => write!(f, "invalid .pvm format: {msg}"),
            Self::ChecksumMismatch { expected, actual } => {
                write!(
                    f,
                    "checksum mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
                )
            }
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::InvalidQuery(msg) => write!(f, "invalid query: {msg}"),
            Self::BudgetExceeded(msg) => write!(f, "memory budget exceeded: {msg}"),
            Self::Llm(msg) => write!(f, "LLM error: {msg}"),
            Self::Json(e) => write!(f, "JSON error: {e}"),
            Self::Regex(e) => write!(f, "regex error: {e}"),
        }
    }
}

impl std::error::Error for PageVmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            Self::Regex(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for PageVmError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for PageVmError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

impl From<regex::Error> for PageVmError {
    fn from(e: regex::Error) -> Self {
        Self::Regex(e)
    }
}

pub type Result<T> = std::result::Result<T, PageVmError>;
