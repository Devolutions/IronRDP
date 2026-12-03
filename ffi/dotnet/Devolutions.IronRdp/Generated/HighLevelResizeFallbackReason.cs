namespace Devolutions.IronRdp;

public enum HighLevelResizeFallbackReason : int
{
    DisplayControlUnavailable = 0,
    CapabilitiesTimedOut = 1,
    ReactivationTimedOut = 2,
}