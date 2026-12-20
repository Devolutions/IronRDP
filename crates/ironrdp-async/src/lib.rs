#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![doc(html_logo_url = "https://cdnweb.devolutions.net/images/projects/devolutions/logos/devolutions-icon-shadow.svg")]

pub use bytes;

mod connector;
mod framed;
mod session;

use ironrdp_connector::ConnectorResult;
use ironrdp_connector::sspi::generator::NetworkRequest;

pub use self::connector::*;
pub use self::framed::*;
// pub use self::session::*;

pub trait NetworkClient {
    fn send(&mut self, network_request: &NetworkRequest) -> impl Future<Output = ConnectorResult<Vec<u8>>>;

    /// Runs `f`, which may block the calling thread, where blocking does not stall the caller's executor.
    ///
    /// The connection sequence runs a [`CredsspSecurityProvider`] through it, because the provider may wait for a KDC
    /// or a smart card while it authenticates.
    /// The default runs `f` on the polling thread, which suits a single-threaded environment without worker threads.
    ///
    /// [`CredsspSecurityProvider`]: ironrdp_connector::credssp::CredsspSecurityProvider
    fn run_blocking<F, T>(&mut self, f: F) -> impl Future<Output = ConnectorResult<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        async move { Ok(f()) }
    }
}
