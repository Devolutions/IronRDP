#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]
#![no_std]

extern crate alloc;

pub mod monitor_config;
pub mod named_pipe;
pub mod notify;
pub mod remoteapp_aux;
pub mod shell_execute;

use ironrdp_core::ReadCursor;

/// Takes the rest of a structure whose `length` field counts the whole structure, of which `read` bytes were read.
///
/// Returns `None`, consuming nothing, when `length` is below `read` or runs past the end of `src`.
fn rest_of<'de>(src: &mut ReadCursor<'de>, length: usize, read: usize) -> Option<&'de [u8]> {
    let rest = length.checked_sub(read)?;
    (rest <= src.len()).then(|| src.read_slice(rest))
}
