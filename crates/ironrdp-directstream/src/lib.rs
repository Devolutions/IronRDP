#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

pub mod dsgfx;
pub mod ic3;
pub mod media;
pub mod ngc;
pub mod orchestration;
pub mod pin;
pub mod rtp;
pub mod sdp;
pub mod session;
pub mod trouter;
pub mod xdata;

pub use ironrdp_srtp as srtp;
