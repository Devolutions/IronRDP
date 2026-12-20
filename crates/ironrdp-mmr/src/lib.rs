#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]

extern crate alloc;

mod pb;

pub mod client;
pub mod frame;
pub mod msg;
pub mod remoting;
pub mod webrtc;

/// Dynamic virtual channel name.
pub const CHANNEL_NAME: &str = "com.microsoft.rdc.dvc.mmr.1";
