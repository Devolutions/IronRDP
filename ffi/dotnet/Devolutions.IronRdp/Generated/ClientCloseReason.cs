namespace Devolutions.IronRdp;

public enum ClientCloseReason : int
{
    Local = 0,
    TakenOver = 1,
    Disconnected = 2,
    LoggedOff = 3,
    ServerStops = 4,
    Other = 5,
}