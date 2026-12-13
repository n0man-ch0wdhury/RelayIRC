//! Protocol parse, framing and serialization errors.

use thiserror::Error;

/// A complete line that is not a valid IRC message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ParseError {
    #[error("empty message")]
    Empty,
    #[error("message is not valid UTF-8")]
    InvalidUtf8,
    #[error("message contains a NUL, CR or LF byte")]
    ForbiddenByte,
    #[error("tags or prefix not followed by a command")]
    MissingCommand,
    #[error("command must be ASCII letters or exactly three digits")]
    InvalidCommand,
}

/// A message that cannot be represented on the wire without changing its meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EncodeError {
    #[error("message contains a NUL, CR or LF byte")]
    ForbiddenByte,
    #[error("command must be ASCII letters or exactly three digits")]
    InvalidCommand,
    #[error("only the final parameter may be empty, contain spaces, or start with ':'")]
    InvalidMiddleParam,
    #[error("prefix is empty or contains a space")]
    InvalidPrefix,
    #[error("tag key is empty or contains a reserved character")]
    InvalidTagKey,
}

/// A framing failure the connection cannot recover from.
#[derive(Debug, Error)]
pub enum FrameError {
    #[error("unterminated line exceeded the discard limit")]
    Unterminated,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
