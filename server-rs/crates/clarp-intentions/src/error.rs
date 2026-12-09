//! What a change to the tracked list can refuse, said without any transport.

use serde_json::Value;

/// The kind of a refusal; the Host answers it with the HTTP status of the same meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The request was wrong: a bad id, a missing title, `done` without evidence.
    BadRequest,
    /// The intention named does not exist.
    NotFound,
    /// The store could not be written.
    Internal,
}

/// A refusal: its kind, one sentence, and optionally the whole JSON body to answer with.
#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    body: Option<Value>,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            body: None,
        }
    }

    /// A refusal answered with a body of its own instead of `{"error": message}`.
    pub fn with_body(kind: ErrorKind, message: impl Into<String>, body: Value) -> Self {
        Self {
            body: Some(body),
            ..Self::new(kind, message)
        }
    }

    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub const fn body(&self) -> Option<&Value> {
        self.body.as_ref()
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
