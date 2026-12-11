using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct LinuxCliprdr
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LinuxCliprdr_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultLinuxCliprdrIronRdpError New();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LinuxCliprdr_next_clipboard_message", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultClipboardMessageIronRdpError NextClipboardMessage(LinuxCliprdr* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LinuxCliprdr_backend_factory", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern CliprdrBackendFactory* BackendFactory(LinuxCliprdr* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LinuxCliprdr_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(LinuxCliprdr* handle);
}