namespace Devolutions.IronRdp;

public enum HighLevelEventType : int
{
    Connected = 0,
    Image = 1,
    DesktopUpdate = 2,
    ConnectionFailure = 3,
    Terminated = 4,
    LoginComplete = 5,
    RemoteSessionId = 6,
    ServerRedirected = 7,
    PointerDefault = 8,
    PointerHidden = 9,
    PointerPosition = 10,
    PointerBitmap = 11,
    ResizeFallback = 12,
    MonitorLayoutRejected = 13,
    Other = 14,
}