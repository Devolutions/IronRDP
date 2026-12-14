namespace Devolutions.IronRdp;

public partial class RdpPropertySet
{
    public RdpPropertySet Set(string key, string value)
    {
        SetString(key, value);
        return this;
    }

    public RdpPropertySet Set(string key, long value)
    {
        SetInt(key, value);
        return this;
    }

    public RdpPropertySet Set(string key, bool value)
    {
        SetBool(key, value);
        return this;
    }
}
