using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct ActiveStage
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageIronRdpError New(ConnectionResult* connectionResult);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_create_connection_activation", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ConnectionActivationSequence* CreateConnectionActivation(ActiveStage* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_process", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageOutputIteratorIronRdpError Process(ActiveStage* handle, DecodedImage* image, Action* action, DiplomatSliceU8 payload);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_poll_rdpdr_deferred", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageOutputIteratorIronRdpError PollRdpdrDeferred(ActiveStage* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_poll_audio", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageOutputIteratorIronRdpError PollAudio(ActiveStage* handle, NativeAudio* audio);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_stop_audio", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageOutputIteratorIronRdpError StopAudio(ActiveStage* handle, NativeAudio* audio);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_process_fastpath_input", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageOutputIteratorIronRdpError ProcessFastpathInput(ActiveStage* handle, DecodedImage* image, FastPathInputEventIterator* fastpathInput);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_initiate_clipboard_copy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError InitiateClipboardCopy(ActiveStage* handle, ClipboardFormatIterator* formats);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_initiate_clipboard_paste", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError InitiateClipboardPaste(ActiveStage* handle, ClipboardFormatId* formatId);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_submit_clipboard_format_data", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError SubmitClipboardFormatData(ActiveStage* handle, FormatDataResponse* formatDataResponse);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_submit_clipboard_message", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError SubmitClipboardMessage(ActiveStage* handle, ClipboardMessage* message);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_drive_clipboard_timeouts", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError DriveClipboardTimeouts(ActiveStage* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_send_dvc_pipe_proxy_message", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError SendDvcPipeProxyMessage(ActiveStage* handle, DvcPipeProxyMessage* message);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_send_direct_dvc_data", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError SendDirectDvcData(ActiveStage* handle, uint channelId, ulong endpointId, DiplomatSliceU8 data);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_close_direct_dvc_channel", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError CloseDirectDvcChannel(ActiveStage* handle, uint channelId, ulong endpointId);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_graceful_shutdown", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageOutputIteratorIronRdpError GracefulShutdown(ActiveStage* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_get_rdpei_input_state", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern RdpeiInputState GetRdpeiInputState(ActiveStage* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_encode_rdpei_touch", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError EncodeRdpeiTouch(ActiveStage* handle, TouchFrameBuilder* touches);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_encode_rdpei_pen", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError EncodeRdpeiPen(ActiveStage* handle, PenFrameBuilder* pens);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_encode_rdpei_dismiss_hovering", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError EncodeRdpeiDismissHovering(ActiveStage* handle, byte contactId);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_get_display_control_state", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DisplayControlState GetDisplayControlState(ActiveStage* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_get_display_control_capabilities", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DisplayControlCapabilities* GetDisplayControlCapabilities(ActiveStage* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_encoded_resize", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageOutputIteratorIronRdpError EncodedResize(ActiveStage* handle, uint width, uint height);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_encoded_resize_with_scale", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultActiveStageOutputIteratorIronRdpError EncodedResizeWithScale(ActiveStage* handle, uint width, uint height, uint scaleFactor);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_take_graphics_output_reset", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DesktopSize* TakeGraphicsOutputReset(ActiveStage* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_set_fastpath_processor", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetFastpathProcessor(ActiveStage* handle, ushort ioChannelId, ushort userChannelId, uint shareId, [MarshalAs(UnmanagedType.U1)] bool enableServerPointer, [MarshalAs(UnmanagedType.U1)] bool pointerSoftwareRendering);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_reactivate", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Reactivate(ActiveStage* handle, ushort ioChannelId, ushort userChannelId, uint shareId, [MarshalAs(UnmanagedType.U1)] bool enableServerPointer, [MarshalAs(UnmanagedType.U1)] bool pointerSoftwareRendering, nuint staticChannelChunkSize, sbyte windowSupportLevel);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_set_enable_server_pointer", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetEnableServerPointer(ActiveStage* handle, [MarshalAs(UnmanagedType.U1)] bool enableServerPointer);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ActiveStage_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(ActiveStage* handle);
}