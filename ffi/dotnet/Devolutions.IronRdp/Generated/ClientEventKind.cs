namespace Devolutions.IronRdp;

public enum ClientEventKind : int
{
    Authentication = 0,
    Connected = 1,
    AutoReconnected = 2,
    InputMode = 3,
    DesktopSize = 4,
    LoginComplete = 5,
    Frame = 6,
    PointerDefault = 7,
    PointerHidden = 8,
    PointerPosition = 9,
    PointerBitmap = 10,
    DisplayResizeFallback = 11,
    AutoReconnecting = 12,
    Ended = 13,
}