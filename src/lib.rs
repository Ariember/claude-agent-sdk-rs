#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod callbacks;
mod client;
mod control;
mod error;
mod message;
mod options;
mod transport;

pub use callbacks::*;
pub use client::{ClaudeClient, MessageStream, query};
pub use error::{ControlError, Error, Result};
pub use message::*;
pub use options::{ClaudeOptions, ClaudeOptionsBuilder, PermissionMode};
