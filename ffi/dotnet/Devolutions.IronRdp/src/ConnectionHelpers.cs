using System.Net.Sockets;

namespace Devolutions.IronRdp;

/// <summary>
/// Internal helper class providing shared connection logic for both direct and RDCleanPath connections.
/// </summary>
internal static class ConnectionHelpers
{
    /// <summary>
    /// Sets up common connector configuration including dynamic channels and clipboard.
    /// </summary>
    internal static void SetupConnector(ClientConnector connector, Config config, CliprdrBackendFactory? factory)
    {
        connector.WithDynamicChannelDisplayControl();

        var directDvc = config.DirectDvc;
        if (directDvc != null)
        {
            connector.WithDynamicChannelDirect(directDvc);
        }

        var dvcPipeProxy = config.DvcPipeProxy;
        if (dvcPipeProxy != null)
        {
            connector.WithDynamicChannelPipeProxy(dvcPipeProxy);
        }

        if (factory != null)
        {
            var cliprdr = factory.BuildCliprdr();
            connector.AttachStaticCliprdr(cliprdr);
        }
    }

    /// <summary>
    /// Performs CredSSP authentication steps over any stream type.
    /// </summary>
    internal static async Task PerformCredsspSteps<T>(
        ClientConnector connector,
        string serverName,
        WriteBuf writeBuf,
        Framed<T> framed,
        byte[] serverpubkey,
        uint? selectedProtocol = null,
        CancellationToken cancellationToken = default,
        CredsspPackage package = CredsspPackage.Ntlm,
        KerberosConfig? kerberosConfig = null,
        HttpClient? kdcProxyClient = null) where T : Stream
    {
        // Extract hostname from "hostname:port" format if needed
        // CredSSP needs just the hostname for the service principal name (TERMSRV/hostname)
        var hostname = serverName;
        var colonIndex = serverName.IndexOf(':');
        if (colonIndex > 0)
        {
            hostname = serverName.Substring(0, colonIndex);
        }

        CredsspSequence credsspSequence;
        TsRequest tsRequest;
        using (var credsspSequenceInitResult = selectedProtocol is uint protocol
            ? CredsspSequence.InitWithProtocol(connector, hostname, serverpubkey, protocol, package, kerberosConfig)
            : CredsspSequence.Init(connector, hostname, serverpubkey, package, kerberosConfig))
        {
            credsspSequence = credsspSequenceInitResult.GetCredsspSequence();
            tsRequest = credsspSequenceInitResult.GetTsRequest();
        }

        while (true)
        {
            ClientState clientState;
            // UNTESTED: the Windows SSPI authenticates inside ProcessTsRequest and may wait for a KDC or a smart card, so
            // it runs on the thread pool; calling it directly would block the caller's synchronization context.
            using (var generator = await Task.Run(() => credsspSequence.ProcessTsRequest(tsRequest), cancellationToken))
            {
                clientState = await Connection.ResolveGenerator(generator, cancellationToken, kdcProxyClient);
            }

            writeBuf.Clear();
            var written = credsspSequence.HandleProcessResult(clientState, writeBuf);

            if (written.Size.IsSome())
            {
                var actualSize = (int)written.Size.Get();
                var response = new byte[actualSize];
                writeBuf.ReadIntoBuf(response);
                await framed.Write(response);
            }

            var pduHint = credsspSequence.NextPduHint();
            if (pduHint == null)
            {
                break;
            }

            var pdu = await framed.ReadByHint(pduHint, cancellationToken);
            var decoded = credsspSequence.DecodeServerMessage(pdu);

            // Don't remove, DecodeServerMessage is generated, and it can return null
            if (null == decoded)
            {
                break;
            }

            tsRequest = decoded;
        }
    }

    /// <summary>
    /// Finalizes the RDP connection after security upgrade, performing CredSSP if needed
    /// and completing the connection sequence.
    /// </summary>
    internal static async Task<ConnectionResult> ConnectFinalize<T>(
        string serverName,
        ClientConnector connector,
        byte[] serverPubKey,
        Framed<T> framedSsl,
        CancellationToken cancellationToken = default,
        CredsspPackage package = CredsspPackage.Ntlm,
        KerberosConfig? kerberosConfig = null,
        HttpClient? kdcProxyClient = null) where T : Stream
    {
        var writeBuf = WriteBuf.New();

        if (connector.ShouldPerformCredssp())
        {
            await PerformCredsspSteps(connector, serverName, writeBuf, framedSsl, serverPubKey,
                cancellationToken: cancellationToken, package: package, kerberosConfig: kerberosConfig,
                kdcProxyClient: kdcProxyClient);
        }

        while (!connector.DynState.IsTerminal())
        {
            await Connection.SingleSequenceStep(connector, writeBuf, framedSsl, cancellationToken);
        }

        ClientConnectorState state = connector.ConsumeAndCastToClientConnectorState();

        if (state.EnumType == ClientConnectorStateType.Connected)
        {
            return state.GetConnectedResult();
        }
        else if (state.EnumType == ClientConnectorStateType.Redirected)
        {
            // The redirecting server waits for the client to close this connection (MS-RDPBCGR 3.2.5.13.1).
            // The connection sequence owns the framed stream alone: no session reader or writer exists yet.
            var (stream, _) = framedSsl.GetInner();
            stream.Dispose();
            throw new ServerRedirectionException(state.GetRedirectedResult());
        }
        else
        {
            throw new IronRdpLibException(IronRdpLibExceptionType.ConnectionFailed, "Connection failed");
        }
    }
}
