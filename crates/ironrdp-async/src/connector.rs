use ironrdp_connector::credssp::{CredsspAuth, CredsspProcessGenerator, CredsspSequence, KerberosConfig};
use ironrdp_connector::sspi::credssp::ClientState;
use ironrdp_connector::sspi::generator::GeneratorState;
use ironrdp_connector::{
    ClientConnector, ConnectionOutcome, ConnectorError, ConnectorResult, ServerName, State as _, general_err,
};
use ironrdp_core::WriteBuf;
use tracing::{debug, info, instrument, trace, warn};

use crate::framed::{Framed, FramedRead, FramedWrite, single_sequence_step_read, single_sequence_step_write};
use crate::{NetworkClient, single_sequence_step};

#[non_exhaustive]
pub struct ShouldUpgrade;

#[instrument(skip_all)]
pub async fn connect_begin<S>(framed: &mut Framed<S>, connector: &mut ClientConnector) -> ConnectorResult<ShouldUpgrade>
where
    S: FramedRead + FramedWrite,
{
    let mut buf = WriteBuf::new();

    info!("Begin connection procedure");

    while !connector.should_perform_security_upgrade() {
        single_sequence_step(framed, connector, &mut buf).await?;
    }

    Ok(ShouldUpgrade)
}

/// # Panics
///
/// Panics if connector state is not [ClientConnectorState::EnhancedSecurityUpgrade].
pub fn skip_connect_begin(connector: &mut ClientConnector) -> ShouldUpgrade {
    assert!(connector.should_perform_security_upgrade());
    ShouldUpgrade
}

#[non_exhaustive]
pub struct Upgraded;

#[instrument(skip_all)]
pub fn mark_as_upgraded(_: ShouldUpgrade, connector: &mut ClientConnector) -> Upgraded {
    trace!("Marked as upgraded");
    connector.mark_security_upgrade_as_done();
    Upgraded
}

#[instrument(skip_all)]
pub async fn connect_finalize<S, N>(
    upgraded: Upgraded,
    connector: ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
) -> ConnectorResult<ConnectionOutcome>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
{
    Box::pin(connect_finalize_with_multitransport(
        upgraded,
        connector,
        framed,
        network_client,
        server_name,
        server_public_key,
        kerberos_config,
        |_, _| async {
            Ok(ironrdp_connector::MultitransportResult::Failure(
                ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT,
            ))
        },
    ))
    .await
}

/// Completes the connection sequence with application-owned multitransport setup.
///
/// The handler receives one Initiate Multitransport Request at a time and returns the result to send over the main RDP connection.
///
/// Returning `MultitransportResult::Failure` reports setup failure and continues connection finalization over TCP.
/// Returning an error aborts connection finalization after attempting to report `E_ABORT` to the server.
/// Store each successfully established transport in application state that outlives this call.
#[expect(
    clippy::too_many_arguments,
    reason = "extends the established connection-finalization API with a multitransport callback"
)]
#[instrument(skip_all)]
pub async fn connect_finalize_with_multitransport<S, N, H>(
    upgraded: Upgraded,
    connector: ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
    mut multitransport_handler: H,
) -> ConnectorResult<ConnectionOutcome>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
    H: AsyncFnMut(
        ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu,
        bool,
    ) -> ConnectorResult<ironrdp_connector::MultitransportResult>,
{
    Box::pin(finalize_with_multitransport(
        upgraded,
        connector,
        framed,
        network_client,
        server_name,
        server_public_key,
        kerberos_config,
        async move |request, _data, soft_sync| multitransport_handler(request, soft_sync).await,
    ))
    .await
}

/// Like [`connect_finalize_with_multitransport`], but also hands the handler the request's body as it arrived, after
/// its security header: the `reserved` field and any data after the security cookie, which the decoded PDU drops.
///
/// # Errors
///
/// Besides the errors of [`connect_finalize_with_multitransport`], fails, after attempting to report `E_ABORT`, when
/// the connector holds a pending request but not the body it was decoded from.
#[expect(
    clippy::too_many_arguments,
    reason = "extends the established connection-finalization API with a multitransport callback"
)]
#[instrument(skip_all)]
pub async fn connect_finalize_with_multitransport_data<S, N, H>(
    upgraded: Upgraded,
    connector: ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
    mut multitransport_handler: H,
) -> ConnectorResult<ConnectionOutcome>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
    H: AsyncFnMut(
        ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu,
        Vec<u8>,
        bool,
    ) -> ConnectorResult<ironrdp_connector::MultitransportResult>,
{
    Box::pin(finalize_with_multitransport(
        upgraded,
        connector,
        framed,
        network_client,
        server_name,
        server_public_key,
        kerberos_config,
        async move |request, data, soft_sync| {
            let data = data.ok_or_else(|| general_err!("multitransport is pending without its request data"))?;
            multitransport_handler(request, data, soft_sync).await
        },
    ))
    .await
}

/// Shared body of the two multitransport finalizations; the handler gets the request body, or `None` when the
/// connector did not keep it.
#[expect(
    clippy::too_many_arguments,
    reason = "extends the established connection-finalization API with a multitransport callback"
)]
async fn finalize_with_multitransport<S, N, H>(
    _: Upgraded,
    mut connector: ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
    mut multitransport_handler: H,
) -> ConnectorResult<ConnectionOutcome>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
    H: AsyncFnMut(
        ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu,
        Option<Vec<u8>>,
        bool,
    ) -> ConnectorResult<ironrdp_connector::MultitransportResult>,
{
    let mut buf = WriteBuf::new();

    if connector.should_perform_credssp() {
        perform_credssp_step(
            &mut connector,
            framed,
            network_client,
            &mut buf,
            server_name,
            server_public_key,
            kerberos_config,
        )
        .await?;
    }

    let outcome = loop {
        if connector.should_perform_multitransport() {
            let request = connector
                .multitransport_request()
                .cloned()
                .ok_or_else(|| general_err!("multitransport is pending without a request"))?;
            // A decoded request is at least 24 bytes long, so an empty body was never received: the connector
            // reached the pending state without going through the request.
            let request_data = connector
                .multitransport_request_data()
                .filter(|data| !data.is_empty())
                .map(<[u8]>::to_vec);
            let soft_sync = connector
                .multitransport_soft_sync_negotiated()
                .ok_or_else(|| general_err!("multitransport is pending without Soft-Sync state"))?;
            let result = match multitransport_handler(request, request_data, soft_sync).await {
                Ok(result) => result,
                Err(error) => {
                    if let Err(response_error) = complete_multitransport(
                        &mut connector,
                        framed,
                        ironrdp_connector::MultitransportResult::Failure(
                            ironrdp_pdu::rdp::multitransport::MultitransportResponsePdu::E_ABORT,
                        ),
                    )
                    .await
                    {
                        warn!(%response_error, "Failed to send multitransport abort response");
                    }

                    return Err(error);
                }
            };
            complete_multitransport(&mut connector, framed, result).await?;
            continue;
        }

        single_sequence_step(framed, &mut connector, &mut buf).await?;

        if let Some(outcome) = connector.state.take_outcome() {
            break outcome;
        }
    };

    log_outcome(&outcome);

    Ok(outcome)
}

/// Sets up multitransport connections beside the connection sequence.
///
/// See [`connect_finalize_with_background_multitransport`].
pub trait MultitransportSetup {
    /// Starts setting up the transport `request` asks for, without waiting for the network.
    ///
    /// `request_data` is the body of the request as it arrived, after its security header.
    /// Returns `None` once a setup is running, and otherwise the result to report at once.
    fn start(
        &mut self,
        request: ironrdp_pdu::rdp::multitransport::MultitransportRequestPdu,
        request_data: &[u8],
        soft_sync: bool,
    ) -> Option<ironrdp_connector::MultitransportResult>;

    /// Waits for a running setup and returns the ID of its request with the result.
    ///
    /// Stays pending while no setup is running.
    /// The returned future is dropped and requested again whenever the main connection makes progress, which must not
    /// disturb a running setup.
    fn finished(&mut self) -> impl Future<Output = (u32, ironrdp_connector::MultitransportResult)>;
}

/// Like [`connect_finalize_with_multitransport`], but never waits for a multitransport connection.
///
/// A sideband connection is created out of band ([Connection Sequence]), and its setup can take seconds to fail when a
/// firewall drops UDP.
/// Each result `setup` reports before the session is ready is sent to the server.
/// A setup still running at that point stays in `setup`, and the caller sends its [response] during the session.
///
/// [Connection Sequence]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/023f1e69-cfe8-4ee6-9ee0-7e759fb4e4ee
/// [response]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/fbf85772-51e9-4458-931d-c05b1d561e08
#[expect(
    clippy::too_many_arguments,
    reason = "extends the established connection-finalization API with a multitransport setup"
)]
#[instrument(skip_all)]
pub async fn connect_finalize_with_background_multitransport<S, N, M>(
    _: Upgraded,
    mut connector: ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
    setup: &mut M,
) -> ConnectorResult<ConnectionOutcome>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
    M: MultitransportSetup,
{
    let mut buf = WriteBuf::new();

    if connector.should_perform_credssp() {
        perform_credssp_step(
            &mut connector,
            framed,
            network_client,
            &mut buf,
            server_name,
            server_public_key,
            kerberos_config,
        )
        .await?;
    }

    let mut replies = Vec::new();
    let outcome = loop {
        let result = if connector.should_perform_multitransport() {
            let request = connector
                .multitransport_request()
                .cloned()
                .ok_or_else(|| general_err!("multitransport is pending without a request"))?;
            let soft_sync = connector
                .multitransport_soft_sync_negotiated()
                .ok_or_else(|| general_err!("multitransport is pending without Soft-Sync state"))?;
            let request_id = request.request_id;
            let result = setup.start(
                request,
                connector.multitransport_request_data().unwrap_or_default(),
                soft_sync,
            );
            replies.push((request_id, connector.defer_multitransport()?));
            result.map(|result| (request_id, result))
        } else {
            step_or_finished_setup(framed, &mut connector, &mut buf, setup).await?
        };

        if let Some((request_id, result)) = result
            && let Some(index) = replies.iter().position(|(id, _)| *id == request_id)
        {
            buf.clear();
            let written = replies.swap_remove(index).1.encode(result, &mut buf)?;
            single_sequence_step_write(framed, &mut buf, written).await?;
        }

        if let Some(outcome) = connector.state.take_outcome() {
            break outcome;
        }
    };

    log_outcome(&outcome);
    debug!(
        pending_multitransport = replies.len(),
        "Finished without waiting for multitransport"
    );

    Ok(outcome)
}

/// Takes one step of the connection sequence, unless a setup finishes first.
///
/// A finished setup only interrupts the cancel-safe read, so its response cannot split a PDU.
async fn step_or_finished_setup<S>(
    framed: &mut Framed<S>,
    connector: &mut ClientConnector,
    buf: &mut WriteBuf,
    setup: &mut impl MultitransportSetup,
) -> ConnectorResult<Option<(u32, ironrdp_connector::MultitransportResult)>>
where
    S: FramedRead + FramedWrite,
{
    use core::future::poll_fn;
    use core::ops::ControlFlow;
    use core::pin::pin;
    use core::task::Poll;

    let step = {
        let mut finished = pin!(setup.finished());
        let mut read = pin!(single_sequence_step_read(framed, connector, buf));
        poll_fn(|cx| {
            if let Poll::Ready(result) = finished.as_mut().poll(cx) {
                return Poll::Ready(ControlFlow::Break(result));
            }
            read.as_mut().poll(cx).map(ControlFlow::Continue)
        })
        .await
    };
    match step {
        ControlFlow::Break(result) => Ok(Some(result)),
        ControlFlow::Continue(written) => {
            single_sequence_step_write(framed, buf, written?).await?;
            Ok(None)
        }
    }
}

fn log_outcome(outcome: &ConnectionOutcome) {
    match outcome {
        ConnectionOutcome::Connected(_) => info!("Connected with success"),
        ConnectionOutcome::Redirected(redirection) => {
            info!(session_id = redirection.session_id, "Server redirected the connection");
        }
    }
}

/// Sends the response for the connector's pending multitransport request.
#[instrument(skip_all)]
pub async fn complete_multitransport<S>(
    connector: &mut ClientConnector,
    framed: &mut Framed<S>,
    result: ironrdp_connector::MultitransportResult,
) -> ConnectorResult<()>
where
    S: FramedRead + FramedWrite,
{
    let mut buf = WriteBuf::new();
    let written = connector.complete_multitransport(result, &mut buf)?;
    if written.size().is_some() {
        framed
            .write_all(buf.filled())
            .await
            .map_err(|e| ironrdp_connector::custom_err!("write multitransport response", e))?;
    }
    Ok(())
}

async fn resolve_generator(
    generator: &mut CredsspProcessGenerator<'_>,
    network_client: &mut impl NetworkClient,
) -> ConnectorResult<ClientState> {
    let mut state = generator.start();

    loop {
        match state {
            GeneratorState::Suspended(request) => {
                let response = network_client.send(&request).await?;
                state = generator.resume(Ok(response));
            }
            GeneratorState::Completed(client_state) => {
                break client_state
                    .map_err(|e| ConnectorError::new("CredSSP", ironrdp_connector::ConnectorErrorKind::Credssp(e)));
            }
        }
    }
}

/// Run the CredSSP/NLA exchange on an already-TLS stream.
///
/// Does not touch [`ClientConnector`] state; callers that drive a connector should call
/// [`ClientConnector::mark_credssp_as_done`] afterwards when appropriate.
#[instrument(level = "trace", skip_all)]
pub async fn perform_credssp<S, N>(
    framed: &mut Framed<S>,
    network_client: &mut N,
    buf: &mut WriteBuf,
    sequence: CredsspSequence,
    ts_request: ironrdp_connector::sspi::credssp::TsRequest,
) -> ConnectorResult<()>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
{
    if sequence.remote_guard_enabled() {
        return Err(general_err!(
            "RCG requires perform_credssp_with_context and complete_credssp"
        ));
    }
    perform_credssp_with_context(framed, network_client, buf, sequence, ts_request).await?;
    Ok(())
}

/// Runs NLA without discarding the authenticated context.
///
/// Pass the returned sequence to [`ClientConnector::complete_credssp`] before continuing RDP.
/// A sequence that [uses a security provider](CredsspSequence::uses_security_provider) processes each server message
/// through [`NetworkClient::run_blocking`].
#[instrument(level = "trace", skip_all)]
pub async fn perform_credssp_with_context<S, N>(
    framed: &mut Framed<S>,
    network_client: &mut N,
    buf: &mut WriteBuf,
    mut sequence: CredsspSequence,
    mut ts_request: ironrdp_connector::sspi::credssp::TsRequest,
) -> ConnectorResult<CredsspSequence>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
{
    loop {
        let client_state = if sequence.uses_security_provider() {
            let (returned, client_state) = network_client
                .run_blocking(move || {
                    let client_state = match sequence.process_ts_request(ts_request).start() {
                        GeneratorState::Completed(client_state) => client_state.map_err(|e| {
                            ConnectorError::new("CredSSP", ironrdp_connector::ConnectorErrorKind::Credssp(e))
                        }),
                        GeneratorState::Suspended(_) => {
                            Err(general_err!("CredSSP security provider requested a network request"))
                        }
                    };
                    (sequence, client_state)
                })
                .await?;
            sequence = returned;
            client_state?
        } else {
            let mut generator = sequence.process_ts_request(ts_request);
            trace!("resolving network");
            resolve_generator(&mut generator, network_client).await?
        }; // drop generator

        buf.clear();
        let written = sequence.handle_process_result(client_state, buf)?;

        if let Some(response_len) = written.size() {
            let response = &buf[..response_len];
            trace!(response_len, "Send response");
            framed
                .write_all(response)
                .await
                .map_err(|e| ironrdp_connector::custom_err!("write all", e))?;
        }

        let Some(next_pdu_hint) = sequence.next_pdu_hint() else {
            break;
        };

        debug!(hint = ?next_pdu_hint, "Wait for PDU");

        let pdu = framed
            .read_by_hint(next_pdu_hint)
            .await
            .map_err(|e| ironrdp_connector::custom_err!("read frame by hint", e))?;

        trace!(length = pdu.len(), "PDU received");

        if let Some(next_request) = sequence.decode_server_message(&pdu)? {
            ts_request = next_request;
        } else {
            break;
        }
    }

    Ok(sequence)
}

#[instrument(level = "trace", skip_all)]
async fn perform_credssp_step<S, N>(
    connector: &mut ClientConnector,
    framed: &mut Framed<S>,
    network_client: &mut N,
    buf: &mut WriteBuf,
    server_name: ServerName,
    server_public_key: Vec<u8>,
    kerberos_config: Option<KerberosConfig>,
) -> ConnectorResult<()>
where
    S: FramedRead + FramedWrite,
    N: NetworkClient,
{
    assert!(connector.should_perform_credssp());

    debug!(connector.state = connector.state.name(), "Begin CredSSP");

    let (sequence, ts_request) = CredsspSequence::init_for_connector(
        connector,
        server_name,
        server_public_key,
        kerberos_config.map_or(CredsspAuth::Ntlm, |config| CredsspAuth::Negotiate(Some(config))),
    )?;

    let sequence = perform_credssp_with_context(framed, network_client, buf, sequence, ts_request).await?;
    connector.complete_credssp(sequence)?;

    Ok(())
}
