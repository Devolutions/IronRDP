using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct MacCliprdr
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "MacCliprdr_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultMacCliprdrIronRdpError New();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "MacCliprdr_poll", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Poll(MacCliprdr* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "MacCliprdr_next_clipboard_message", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultClipboardMessageIronRdpError NextClipboardMessage(MacCliprdr* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "MacCliprdr_backend_factory", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern CliprdrBackendFactory* BackendFactory(MacCliprdr* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "MacCliprdr_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(MacCliprdr* handle);
}