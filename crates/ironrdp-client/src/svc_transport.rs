//! Static channel protocols that a session can carry on a dynamic virtual channel instead.
//!
//! Windows App can move the clipboard to `CLIPRDR_DVC` and device redirection to `RDPDR`, where
//! each DVC message carries one static channel PDU, and RAIL to `Microsoft::Windows::RDS::RAIL`.
//! The protocol processors stay the same on either transport: [`with_processor`] finds one where
//! it lives, and the returned [`SvcRoute`] encodes its messages for the transport it is on.

#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(feature = "clipboard")]
use ironrdp_cliprdr::backend::CliprdrBackendFactory;
#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
use ironrdp_connector::ClientConnector;
#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
use ironrdp_dvc::{DrdynvcClient, SvcOverDvc};
use ironrdp_dvc::{DvcMessageBatch, DynamicChannelId, encode_dvc_messages, svc_messages_to_dvc};
use ironrdp_pdu::gcc::ChannelName;
#[cfg(feature = "rdpdr")]
use ironrdp_rdpdr::backend::{RdpdrBackendFactory, RdpdrBackendFactoryResult, RdpdrBackendProduct};
use ironrdp_session::{ActiveStage, ActiveStageOutput, SessionError, SessionErrorExt as _, SessionResult};
#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
use ironrdp_svc::SvcClientProcessor;
use ironrdp_svc::{ChannelFlags, SvcMessage, SvcProcessor as _};

use crate::rail::RailClient;

/// The transport carrying a static channel protocol in this session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SvcRoute {
    /// The protocol's static virtual channel.
    Static(ChannelName),
    /// A dynamic virtual channel carrying one static channel PDU per message.
    Dynamic(DynamicChannelId),
}

/// Messages encoded for their transport.
#[derive(Debug)]
pub(crate) enum Outgoing {
    /// A frame for the main connection.
    Frame(Vec<u8>),
    /// Messages of a dynamic channel that Soft-Sync moved to a multitransport tunnel.
    Tunneled(DvcMessageBatch),
}

impl SvcRoute {
    /// Encodes `messages` for this route, or returns `None` when there is nothing to send.
    pub(crate) fn encode(
        &self,
        active_stage: &mut ActiveStage,
        messages: Vec<SvcMessage>,
    ) -> SessionResult<Option<Outgoing>> {
        if messages.is_empty() {
            return Ok(None);
        }

        match self {
            Self::Static(channel_name) => {
                let frame = active_stage.process_svc_messages_by_name(channel_name, messages)?;
                Ok((!frame.is_empty()).then_some(Outgoing::Frame(frame)))
            }
            Self::Dynamic(channel_id) => {
                let channel_id = *channel_id;
                let messages = svc_messages_to_dvc(messages)
                    .and_then(|messages| encode_dvc_messages(channel_id, messages, ChannelFlags::empty()))
                    .map_err(|error| {
                        ironrdp_session::custom_err!("encode static channel PDUs for a dynamic channel", error)
                    })?;
                if active_stage.dvc_tunnel_for_channel(channel_id).is_some() {
                    let batch = DvcMessageBatch::try_new(channel_id, messages).map_err(SessionError::pdu)?;
                    Ok(Some(Outgoing::Tunneled(batch)))
                } else {
                    Ok(Some(Outgoing::Frame(active_stage.encode_dvc_messages(messages)?)))
                }
            }
        }
    }
}

/// Runs `f` on the session's `P` processor, on its static channel or on a dynamic channel through [`SvcOverDvc`].
///
/// Returns `None` when neither is present, such as before the server opens the dynamic channel.
/// The route carries the messages `f` produced to the server.
#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
pub(crate) fn with_processor<P, T>(active_stage: &mut ActiveStage, f: impl FnOnce(&mut P) -> T) -> Option<(T, SvcRoute)>
where
    P: SvcClientProcessor + 'static,
{
    if let Some(processor) = active_stage.get_svc_processor_mut::<P>() {
        let route = SvcRoute::Static(processor.channel_name());
        return Some((f(processor), route));
    }

    let mut channel = active_stage.get_dvc_mut::<SvcOverDvc<P>>()?;
    let route = SvcRoute::Dynamic(channel.channel_id());
    Some((f(channel.processor_mut().processor_mut()), route))
}

/// Runs `f` on the session's RAIL processor.
///
/// The processor always lives on the `rail` static channel, but once the server confirmed the
/// capabilities on the `Microsoft::Windows::RDS::RAIL` dynamic channel, its messages go there.
pub(crate) fn with_rail<T>(
    active_stage: &mut ActiveStage,
    f: impl FnOnce(&mut RailClient) -> T,
) -> Option<(T, SvcRoute)> {
    #[cfg(feature = "rail-dvc")]
    let dynamic = crate::rail_dvc::established_channel(active_stage);
    #[cfg(not(feature = "rail-dvc"))]
    let dynamic = None;

    let processor = active_stage.get_svc_processor_mut::<RailClient>()?;
    let route = match dynamic {
        Some(channel_id) => SvcRoute::Dynamic(channel_id),
        None => SvcRoute::Static(processor.channel_name()),
    };
    Some((f(processor), route))
}

/// Registers `first` on the dynamic channel `channel_name`, which then carries `P` instead of its static channel.
///
/// The first opening of the channel gets `first`; each later opening gets a new processor from `rebuild`,
/// so that it starts a new session.
/// Returns `first` back when the connector has no dynamic channel client.
#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
pub(crate) fn attach_over_dvc<P>(
    connector: &mut ClientConnector,
    channel_name: &'static str,
    first: P,
    mut rebuild: impl FnMut() -> P + Send + 'static,
) -> Result<(), P>
where
    P: SvcClientProcessor + 'static,
{
    let Some(drdynvc) = connector.get_static_channel_processor_mut::<DrdynvcClient>() else {
        return Err(first);
    };
    let mut first = Some(first);
    drdynvc.attach_dynamic_channel_factory(channel_name, move || {
        SvcOverDvc::new(channel_name.to_owned(), first.take().unwrap_or_else(&mut rebuild))
    });
    Ok(())
}

/// Adds `outgoing` to the outputs and the dynamic channel batches of one session loop iteration.
///
/// A tunneled batch takes `dvc_batch` when it is free, and otherwise goes to `more_dvc_batches`, sent after it.
/// Returns whether it took `dvc_batch`, in which case the batch must be routed for its own channel rather than
/// for the request that produced the iteration.
pub(crate) fn push(
    outgoing: Option<Outgoing>,
    outputs: &mut Vec<ActiveStageOutput>,
    dvc_batch: &mut Option<DvcMessageBatch>,
    more_dvc_batches: &mut Vec<DvcMessageBatch>,
) -> bool {
    match outgoing {
        None => false,
        Some(Outgoing::Frame(frame)) => {
            outputs.push(ActiveStageOutput::ResponseFrame(frame));
            false
        }
        Some(Outgoing::Tunneled(batch)) if dvc_batch.is_none() => {
            *dvc_batch = Some(batch);
            true
        }
        Some(Outgoing::Tunneled(batch)) => {
            more_dvc_batches.push(batch);
            false
        }
    }
}

/// A backend factory that the session and a dynamic channel carrying its protocol share.
///
/// The dynamic channel builds a backend each time the server opens it again, after the connector is built,
/// from a rebuild closure that must be `Send`.
/// The configured factories are `Send` but not `Sync`, and an `Arc` is `Send` only over a `Sync` value,
/// so the factory sits behind a `Mutex`.
#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
pub(crate) struct SharedFactory<F: ?Sized>(Arc<Mutex<Box<F>>>);

#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
impl<F: ?Sized> SharedFactory<F> {
    pub(crate) fn new(factory: Box<F>) -> Self {
        Self(Arc::new(Mutex::new(factory)))
    }

    fn with<T>(&self, f: impl FnOnce(&F) -> T) -> T {
        f(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(any(feature = "clipboard", feature = "rdpdr"))]
impl<F: ?Sized> Clone for SharedFactory<F> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// The clipboard backend factory that the session and the `CLIPRDR_DVC` channel share.
#[cfg(feature = "clipboard")]
pub(crate) type SharedCliprdrFactory = SharedFactory<dyn CliprdrBackendFactory + Send>;

#[cfg(feature = "clipboard")]
impl CliprdrBackendFactory for SharedCliprdrFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn ironrdp_cliprdr::backend::CliprdrBackend> {
        self.with(|factory| factory.build_cliprdr_backend())
    }
}

/// The device redirection backend factory that the session and the `RDPDR` dynamic channel share.
#[cfg(feature = "rdpdr")]
pub(crate) type SharedRdpdrFactory = SharedFactory<dyn RdpdrBackendFactory + Send>;

#[cfg(feature = "rdpdr")]
impl RdpdrBackendFactory for SharedRdpdrFactory {
    fn build_rdpdr_backend(&self) -> RdpdrBackendFactoryResult<RdpdrBackendProduct> {
        self.with(|factory| factory.build_rdpdr_backend())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tunneled(channel_id: DynamicChannelId) -> Option<Outgoing> {
        Some(Outgoing::Tunneled(
            DvcMessageBatch::try_new(channel_id, Vec::new()).expect("empty batch"),
        ))
    }

    // oracle: regression Devolutions/IronRDP#2731 (a second tunneled batch in one iteration was dropped)
    #[test]
    fn a_second_tunneled_batch_follows_the_first() {
        let mut outputs = Vec::new();
        let mut dvc_batch = None;
        let mut more_dvc_batches = Vec::new();

        assert!(push(tunneled(7), &mut outputs, &mut dvc_batch, &mut more_dvc_batches));
        assert!(!push(tunneled(9), &mut outputs, &mut dvc_batch, &mut more_dvc_batches));

        assert!(outputs.is_empty());
        assert_eq!(dvc_batch.map(|batch| batch.channel_id()), Some(7));
        let more: Vec<_> = more_dvc_batches.iter().map(DvcMessageBatch::channel_id).collect();
        assert_eq!(more, [9]);
    }
}
