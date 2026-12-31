using System.Net;
using System.Net.Security;
using System.Net.Sockets;

namespace Devolutions.IronRdp;

/// <summary>
/// Direct Hyper-V VMConnect connection driver (PCB V2 -> TLS -> Pre-X.224 CredSSP -> X.224 HYBRID -> RDP finalize).
/// </summary>
public static class VmConnectConnection
{
    /// <summary>Default TCP port used by Hyper-V VMConnect.</summary>
    public const int DefaultPort = 2179;

    // SecurityProtocol::HYBRID (MS-RDPBCGR 2.2.1.1.1)
    private const uint SecurityProtocolHybrid = 0x0000_0002;

    /// <summary>
    /// Opens a Hyper-V VMConnect console connection on <paramref name="host"/>:<paramref name="port"/> for <paramref name="vmId"/>.
    /// </summary>
    public static async Task<(ConnectionResult Result, Framed<SslStream> Framed)> ConnectAsync(
        Config config,
        string host,
        string vmId,
        bool enhancedMode = true,
        bool useCurrentUser = true,
        bool enableEgfx = true,
        int port = DefaultPort,
        CliprdrBackendFactory? cliprdrFactory = null,
        CredsspPackage package = CredsspPackage.Ntlm,
        KerberosConfig? kerberosConfig = null,
        HttpClient? kdcProxyClient = null,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(config);
        ArgumentException.ThrowIfNullOrWhiteSpace(host);
        ArgumentException.ThrowIfNullOrWhiteSpace(vmId);

        var trimmedHost = host.Trim();
        var tcp = await ConnectTcpFastAsync(trimmedHost, port, cancellationToken).ConfigureAwait(false);
        SslStream? sslStream = null;
        try
        {
            var localAddr = tcp.Client.LocalEndPoint?.ToString()
                ?? throw new InvalidOperationException("TCP connection has no local endpoint");

            var netStream = tcp.GetStream();

            // 1. Send Hyper-V Preconnection Blob (PCB V2) before TLS within MS-RDPEPS 10s deadline.
            var pcbVec = VmConnectHelpers.EncodePreconnectionBlob(vmId, enhancedMode);
            var pcbBytes = Utils.VecU8ToByte(pcbVec);
            await netStream.WriteAsync(pcbBytes, cancellationToken).ConfigureAwait(false);
            await netStream.FlushAsync(cancellationToken).ConfigureAwait(false);

            // 2. Upgrade to TLS and extract server public key for CredSSP binding.
            var pubKeyTcs = new TaskCompletionSource<byte[]>(TaskCreationOptions.RunContinuationsAsynchronously);
            sslStream = new SslStream(netStream, false, (_, certificate, _, _) =>
            {
                if (certificate is null)
                {
                    pubKeyTcs.TrySetException(new InvalidOperationException("Hyper-V server presented no TLS certificate."));
                    return false;
                }

                pubKeyTcs.TrySetResult(certificate.GetPublicKey());
                return true;
            });

            await sslStream.AuthenticateAsClientAsync(new SslClientAuthenticationOptions
            {
                TargetHost = trimmedHost,
                AllowTlsResume = false,
            }, cancellationToken).ConfigureAwait(false);

            var serverPublicKey = await pubKeyTcs.Task.ConfigureAwait(false);
            var framedSsl = new Framed<SslStream>(sslStream);

            // 3. Configure IronRDP connector and dynamic virtual channels.
            var connector = ClientConnector.New(config, localAddr);
            ConnectionHelpers.SetupConnector(connector, config, cliprdrFactory);
            connector.WithDynamicChannelEcho();
            if (enableEgfx)
            {
                connector.WithDynamicChannelEgfx();
            }

            // 4. Perform pre-X.224 host CredSSP authentication.
            var writeBuf = WriteBuf.New();
            bool kerberosAuthenticated;
            if (useCurrentUser)
            {
                kerberosAuthenticated = await PerformNativeCurrentUserCredsspAsync(
                    trimmedHost, serverPublicKey, framedSsl, cancellationToken).ConfigureAwait(false);
            }
            else
            {
                await ConnectionHelpers.PerformCredsspSteps(
                    connector,
                    trimmedHost,
                    writeBuf,
                    framedSsl,
                    serverPublicKey,
                    selectedProtocol: SecurityProtocolHybrid,
                    cancellationToken: cancellationToken,
                    package: package,
                    kerberosConfig: kerberosConfig,
                    kdcProxyClient: kdcProxyClient).ConfigureAwait(false);
                kerberosAuthenticated = package != CredsspPackage.Ntlm;
            }

            // 5. Clear host credentials and run post-CredSSP X.224 HYBRID initiation.
            connector.ClearCredentialsAfterHostAuth();

            writeBuf.Clear();
            var initWritten = connector.InitiateWithSecurityProtocol(SecurityProtocolHybrid, writeBuf);
            if (initWritten.Size.IsSome())
            {
                var initBytes = new byte[(int)initWritten.Size.Get()];
                writeBuf.ReadIntoBuf(initBytes);
                await framedSsl.Write(initBytes).ConfigureAwait(false);
            }

            while (!connector.ShouldPerformSecurityUpgrade())
            {
                await Connection.SingleSequenceStep(connector, writeBuf, framedSsl, cancellationToken).ConfigureAwait(false);
            }

            connector.EnsureSelectedHybrid();
            connector.MarkSecurityUpgradeAsDone();
            connector.MarkCredsspAsDoneWithKerberos(kerberosAuthenticated);

            // 6. Finalize MCS, Licensing, Capabilities, and Activation.
            var result = await ConnectionHelpers.ConnectFinalize(
                trimmedHost,
                connector,
                serverPublicKey,
                framedSsl,
                cancellationToken,
                package,
                kerberosConfig,
                kdcProxyClient).ConfigureAwait(false);

            return (result, framedSsl);
        }
        catch
        {
            sslStream?.Dispose();
            tcp.Dispose();
            throw;
        }
    }

    private static async Task<bool> PerformNativeCurrentUserCredsspAsync(
        string serverName,
        byte[] serverPublicKey,
        Framed<SslStream> framedSsl,
        CancellationToken cancellationToken)
    {
        var sequence = VmConnectNativeCredssp.New(serverName, serverPublicKey);
        try
        {
            byte[] incoming = [];

            while (true)
            {
                var outgoingVec = await Task.Run(() => sequence.Step(incoming), cancellationToken).ConfigureAwait(false);
                var outgoing = Utils.VecU8ToByte(outgoingVec);
                await framedSsl.Write(outgoing).ConfigureAwait(false);

                if (sequence.IsFinished())
                {
                    return sequence.KerberosAuthenticated();
                }

                var hint = sequence.NextPduHint()
                    ?? throw new InvalidOperationException("Native VMConnect CredSSP ended without a PDU hint.");
                incoming = await framedSsl.ReadByHint(hint, cancellationToken).ConfigureAwait(false);
            }
        }
        finally
        {
            sequence.Close();
        }
    }

    private static async Task<TcpClient> ConnectTcpFastAsync(
        string host, int port, CancellationToken cancellationToken)
    {
        if (host.Equals("localhost", StringComparison.OrdinalIgnoreCase) || host == ".")
        {
            var v4 = new TcpClient(AddressFamily.InterNetwork) { NoDelay = true };
            try
            {
                await v4.ConnectAsync(IPAddress.Loopback, port, cancellationToken).ConfigureAwait(false);
                return v4;
            }
            catch
            {
                v4.Dispose();
            }
        }

        var client = new TcpClient { NoDelay = true };
        try
        {
            if (IPAddress.TryParse(host, out var ip))
            {
                await client.ConnectAsync(ip, port, cancellationToken).ConfigureAwait(false);
            }
            else
            {
                await client.ConnectAsync(host, port, cancellationToken).ConfigureAwait(false);
            }

            return client;
        }
        catch
        {
            client.Dispose();
            throw;
        }
    }
}
