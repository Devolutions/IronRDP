//! A SlimCore endpoint that declines to load the media engine.
//!
//! SlimCore is Microsoft's proprietary Teams media engine, which Windows App downloads as MSIX packages and runs on
//! the endpoint.
//! [`DecliningSlimCore`] never downloads or runs it: it answers the session's `VMHello` with a `ClientHello` reporting
//! that loading failed, and reports SlimCore as not loaded in every `Pong`, so that the Teams client in the session
//! keeps its media in the session or uses WebRTC redirection instead.

use std::sync::Arc;

use ironrdp_dvc::{DvcChannelListener, DvcClientProcessor};
use ironrdp_teamsredir::slimcore::{
    CHANNEL_NAME, ClientHello, ClientMessage, PongState, SlimCoreClient, SlimCoreHandler, VmHello,
};
use tracing::{debug, info, trace};

use crate::{ChannelOutput, ChannelSender, ClientIdentity};

/// `load_errc` reported for the declined load: error code 1 in category 7, which Windows App uses for errors outside
/// its named categories.
///
/// The members pack `(code << 3) | category`.
pub const DECLINED_LOAD_ERROR: i32 = (1 << 3) | 7;

/// [`SlimCoreHandler`] that reports every load request as failed.
#[derive(Debug)]
pub struct DecliningSlimCore {
    output: ChannelOutput,
    identity: ClientIdentity,
}

impl DecliningSlimCore {
    pub(crate) fn new(output: ChannelOutput, identity: ClientIdentity) -> Self {
        Self { output, identity }
    }

    /// Builds the `ClientHello` that answers `hello`.
    fn client_hello(identity: &ClientIdentity, hello: &VmHello) -> ClientHello {
        ClientHello {
            request_id: hello.request_id,
            platform: platform().to_owned(),
            // UNTESTED: the vendor value Windows App reports was not recovered; 0 names no vendor, and a session that
            // rejects it still sees a failed load.
            vdi_vendor: 0,
            load_errc: Some(DECLINED_LOAD_ERROR),
            rd_client_version: identity.app_version.clone(),
            rd_client_product_name: identity.app_name.clone(),
            rd_client_process_name: identity.process_name.clone(),
            client_os_version: identity.os_version.clone(),
            // No SlimCore means no SlimCore screen sharing either.
            screen_share_fallback: false,
            ..ClientHello::default()
        }
    }
}

impl SlimCoreHandler for DecliningSlimCore {
    fn vm_hello(&mut self, hello: VmHello) {
        // UNTESTED: the Teams client in the session falls back to WebRTC redirection, or to media in the session,
        // when `ClientHello` reports a load error; this needs a live session to confirm.
        info!(
            request_id = hello.request_id,
            version = %hello.version,
            "Declining to load SlimCore, the Teams media engine"
        );
        let reply = Self::client_hello(&self.identity, &hello);
        self.output
            .send(ClientMessage::Hello(Box::new(reply)).into_dvc_message());
    }

    fn load_state(&mut self) -> PongState {
        PongState::NOT_LOADED
    }

    fn vm_goodbye(&mut self) {
        debug!("SlimCore released; it was never loaded");
    }

    fn slimcore_message(&mut self, message: Vec<u8>) {
        trace!(
            length = message.len(),
            "Dropping a SlimCore message because SlimCore is not loaded"
        );
    }
}

/// Creates a [`SlimCoreClient`] backed by [`DecliningSlimCore`] for every channel the session opens.
pub struct DecliningSlimCoreListener {
    sender: ChannelSender,
    identity: ClientIdentity,
}

impl DecliningSlimCoreListener {
    pub fn new(sender: ChannelSender, identity: ClientIdentity) -> Self {
        Self { sender, identity }
    }
}

impl core::fmt::Debug for DecliningSlimCoreListener {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DecliningSlimCoreListener")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl DvcChannelListener for DecliningSlimCoreListener {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn create(&mut self, channel_id: u32) -> Option<Box<dyn DvcClientProcessor>> {
        let output = ChannelOutput::new(channel_id, Arc::clone(&self.sender));
        let handler = DecliningSlimCore::new(output.clone(), self.identity.clone());
        Some(output.bind(Box::new(SlimCoreClient::new(Box::new(handler)))))
    }
}

/// `platform` member of `ClientHello`.
///
/// UNTESTED: the values Windows App writes were not recovered; these are the Node.js platform names the Teams client
/// itself uses.
fn platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}
