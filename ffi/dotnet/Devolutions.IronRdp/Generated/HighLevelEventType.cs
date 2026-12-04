namespace Devolutions.IronRdp;

public enum HighLevelEventType : int
{
    Connected = 0,
    Image = 1,
    ConnectionFailure = 2,
    Terminated = 3,
    LoginComplete = 4,
    RemoteSessionId = 5,
    ServerRedirected = 6,
    PointerDefault = 7,
    PointerHidden = 8,
    PointerPosition = 9,
    PointerBitmap = 10,
    ResizeFallback = 11,
    MonitorLayoutRejected = 12,
    Other = 13,
    DesktopUpdate = 14,
}