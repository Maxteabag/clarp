//! What a dashboard request can refuse, said without any transport.

/// The kind of a refusal; the Host answers it with the HTTP status of the same meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The request was wrong: a bad id, bad JSON, an asset path that leaves its folder.
    BadRequest,
    /// The dashboard or asset named does not exist.
    NotFound,
    /// The asset resolves outside its dashboard's folder, or is not a file.
    Forbidden,
    /// The asset is larger than [`crate::MAX_ASSET_BYTES`].
    TooLarge,
    /// The disk could not be written or read.
    Internal,
}

/// A refusal: its kind and one sentence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub(crate) fn bad(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::BadRequest, message)
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }

    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
