#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]

extern crate alloc;

pub mod autodetect;
pub mod heartbeat;

mod active_stage;
mod ainput;
mod fast_path;
mod input;
mod schedule;
mod x224;

use alloc::string::String;
use core::fmt;

pub use active_stage::{
    AutoDetectMeasurement, NegotiatedActivation, ServerActiveStage, ServerActiveStageBuilder, ServerActiveStageOutput,
};
pub use ainput::AInputHandler;
pub use fast_path::{MAX_FASTPATH_UPDATE_SIZE, UpdateFragmenter};
pub use input::{KeyboardEvent, MouseButton, MouseEvent};
pub use schedule::{LinkState, TimerConfig};
pub use x224::encode_disconnect_provider_ultimatum;

pub type ServerSessionResult<T> = Result<T, ServerSessionError>;

#[non_exhaustive]
#[derive(Debug)]
pub enum ServerSessionErrorKind {
    Pdu(ironrdp_pdu::PduError),
    Encode(ironrdp_core::EncodeError),
    Decode(ironrdp_core::DecodeError),
    Reason(String),
    General,
    Custom,
}

impl fmt::Display for ServerSessionErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self {
            ServerSessionErrorKind::Pdu(_) => write!(f, "PDU error"),
            ServerSessionErrorKind::Encode(_) => write!(f, "encode error"),
            ServerSessionErrorKind::Decode(_) => write!(f, "decode error"),
            ServerSessionErrorKind::Reason(description) => write!(f, "reason: {description}"),
            ServerSessionErrorKind::General => write!(f, "general error"),
            ServerSessionErrorKind::Custom => write!(f, "custom error"),
        }
    }
}

impl core::error::Error for ServerSessionErrorKind {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match &self {
            ServerSessionErrorKind::Pdu(e) => Some(e),
            ServerSessionErrorKind::Encode(e) => Some(e),
            ServerSessionErrorKind::Decode(e) => Some(e),
            ServerSessionErrorKind::Reason(_) => None,
            ServerSessionErrorKind::General => None,
            ServerSessionErrorKind::Custom => None,
        }
    }
}

pub type ServerSessionError = ironrdp_error::Error<ServerSessionErrorKind>;

pub trait ServerSessionErrorExt {
    fn pdu(error: ironrdp_pdu::PduError) -> Self;
    fn encode(error: ironrdp_core::EncodeError) -> Self;
    fn decode(error: ironrdp_core::DecodeError) -> Self;
    fn general(context: &'static str) -> Self;
    fn reason(context: &'static str, reason: impl Into<String>) -> Self;
    fn custom<E>(context: &'static str, e: E) -> Self
    where
        E: core::error::Error + Sync + Send + 'static;
}

impl ServerSessionErrorExt for ServerSessionError {
    #[track_caller]
    fn pdu(error: ironrdp_pdu::PduError) -> Self {
        Self::new("payload error", ServerSessionErrorKind::Pdu(error))
    }

    #[track_caller]
    fn encode(error: ironrdp_core::EncodeError) -> Self {
        Self::new("encode error", ServerSessionErrorKind::Encode(error))
    }

    #[track_caller]
    fn decode(error: ironrdp_core::DecodeError) -> Self {
        Self::new("decode error", ServerSessionErrorKind::Decode(error))
    }

    #[track_caller]
    fn general(context: &'static str) -> Self {
        Self::new(context, ServerSessionErrorKind::General)
    }

    #[track_caller]
    fn reason(context: &'static str, reason: impl Into<String>) -> Self {
        Self::new(context, ServerSessionErrorKind::Reason(reason.into()))
    }

    #[track_caller]
    fn custom<E>(context: &'static str, e: E) -> Self
    where
        E: core::error::Error + Sync + Send + 'static,
    {
        Self::new(context, ServerSessionErrorKind::Custom).with_source(e)
    }
}

pub trait ServerSessionResultExt {
    #[must_use]
    fn with_context(self, context: &'static str) -> Self;
    #[must_use]
    fn with_source<E>(self, source: E) -> Self
    where
        E: core::error::Error + Sync + Send + 'static;
}

impl<T> ServerSessionResultExt for ServerSessionResult<T> {
    fn with_context(self, context: &'static str) -> Self {
        self.map_err(|mut e| {
            e.set_context(context);
            e
        })
    }

    fn with_source<E>(self, source: E) -> Self
    where
        E: core::error::Error + Sync + Send + 'static,
    {
        self.map_err(|e| e.with_source(source))
    }
}
