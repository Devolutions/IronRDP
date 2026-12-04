#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]

extern crate alloc;

/// Name of the dynamic virtual channel.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::RemoteAppGraphicsRedirection";

pub mod client;
pub mod pdu;

pub use client::{GfxRedirBackend, GfxRedirClient, SharedMemoryPool, WindowPresentation};
pub use pdu::GfxRedirPdu;
