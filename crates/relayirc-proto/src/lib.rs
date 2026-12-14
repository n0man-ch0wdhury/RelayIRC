//! Wire protocol for RelayIRC: message parsing and serialization, line framing
//! with hard size limits, numeric reply constants, and identifier rules.

pub mod codec;
pub mod error;
pub mod message;
pub mod names;
pub mod numerics;

pub use codec::{Frame, Limits, LineCodec, MAX_BODY};
pub use error::{EncodeError, FrameError, ParseError};
pub use message::{Message, MessageRef, Params, Prefix, PrefixRef, Tag, Tags};
pub use names::{irc_eq, irc_lower, is_valid_channel, is_valid_nick, truncate_utf8};
