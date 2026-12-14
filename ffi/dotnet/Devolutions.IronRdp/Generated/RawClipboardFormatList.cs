using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct ClipboardFormatList
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClipboardFormatList_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ClipboardFormatList* New();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClipboardFormatList_add_format", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void AddFormat(ClipboardFormatList* handle, uint id);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClipboardFormatList_add_named_format", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void AddNamedFormat(ClipboardFormatList* handle, uint id, DiplomatSliceU8 name);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClipboardFormatList_get_count", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern nuint GetCount(ClipboardFormatList* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClipboardFormatList_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(ClipboardFormatList* handle);
}