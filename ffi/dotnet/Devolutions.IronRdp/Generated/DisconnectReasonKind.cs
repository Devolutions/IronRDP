namespace Devolutions.IronRdp;

public enum DisconnectReasonKind : int
{
    UserInitiated = 0,
    ServerInitiated = 1,
    Other = 2,
    Error = 3,
}