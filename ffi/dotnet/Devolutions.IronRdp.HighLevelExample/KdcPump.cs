using System.Net;
using Devolutions.IronRdp;

sealed class KdcPump : IAsyncDisposable
{
    private const int MaxResponseBytes = 1024 * 1024;
    private readonly Uri allowed;
    private readonly HttpClient http = new(new SocketsHttpHandler { AllowAutoRedirect = false, UseProxy = false, UseCookies = false });
    private CancellationTokenSource? activeCancellation;
    private Task<KdcResult>? active;
    private ulong activeId;

    public sealed record KdcResult(byte[]? Response, bool Cancelled);

    public KdcPump(string allowedUrl)
    {
        allowed = new Uri(allowedUrl, UriKind.Absolute);
        if ((allowed.Scheme != Uri.UriSchemeHttps && allowed.Scheme != Uri.UriSchemeHttp) ||
            allowed.UserInfo.Length != 0 || allowed.Fragment.Length != 0)
            throw new ArgumentException("KDC URL must be an HTTP(S) URL without user info or fragment");
    }

    public void Service(HighLevelSession session)
    {
        if (active is not null && !session.KdcRequestPending(activeId))
            activeCancellation!.Cancel();
        if (active is not null && active.IsCompleted)
        {
            KdcResult result = active.GetAwaiter().GetResult();
            if (session.KdcRequestPending(activeId))
            {
                if (result.Response is { } response) session.RespondKdc(activeId, response);
                else session.FailKdc(activeId, result.Cancelled);
            }
            activeCancellation!.Dispose();
            activeCancellation = null;
            active = null;
        }
        if (active is not null) return;
        using var request = session.PollKdcRequest(1);
        if (request is null) return;
        string url = request.Url();
        bool protocolMatches = (request.Protocol() == HighLevelKdcProtocol.Http && allowed.Scheme == Uri.UriSchemeHttp) ||
            (request.Protocol() == HighLevelKdcProtocol.Https && allowed.Scheme == Uri.UriSchemeHttps);
        if (!protocolMatches || !string.Equals(url, allowed.AbsoluteUri, StringComparison.Ordinal))
        {
            session.FailKdc(request.Id(), false);
            return;
        }
        var data = new byte[checked((int)request.DataLen())];
        request.CopyData(data);
        activeId = request.Id();
        activeCancellation = new CancellationTokenSource(TimeSpan.FromSeconds(10));
        active = ForwardAsync(data, activeCancellation.Token);
    }

    public async Task<KdcResult> ForwardAsync(byte[] data, CancellationToken cancellation)
    {
        try
        {
            using var request = new HttpRequestMessage(HttpMethod.Post, allowed) { Content = new ByteArrayContent(data) };
            using var response = await http.SendAsync(request, HttpCompletionOption.ResponseHeadersRead, cancellation);
            if (response.StatusCode != HttpStatusCode.OK ||
                response.Content.Headers.ContentLength is > MaxResponseBytes)
                return new KdcResult(null, false);
            await using var stream = await response.Content.ReadAsStreamAsync(cancellation);
            using var buffer = new MemoryStream();
            var chunk = new byte[8192];
            while (true)
            {
                int count = await stream.ReadAsync(chunk, cancellation);
                if (count == 0) return new KdcResult(buffer.ToArray(), false);
                if (buffer.Length + count > MaxResponseBytes) return new KdcResult(null, false);
                buffer.Write(chunk, 0, count);
            }
        }
        catch (OperationCanceledException)
        {
            return new KdcResult(null, true);
        }
        catch (HttpRequestException)
        {
            return new KdcResult(null, false);
        }
        catch (IOException)
        {
            return new KdcResult(null, false);
        }
    }

    public async ValueTask DisposeAsync()
    {
        if (active is not null)
        {
            activeCancellation!.Cancel();
            await active;
            activeCancellation.Dispose();
        }
        http.Dispose();
    }
}
