#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]

extern crate alloc;

mod client;
pub mod pdu;
pub mod twain;

pub use client::{TwainClient, TwainHandler, encode_response};

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::TWAINRedirection";

/// Protocol version Windows App sends in its client ready PDU.
pub const PROTOCOL_VERSION_1: u32 = 0x0001_0000;
