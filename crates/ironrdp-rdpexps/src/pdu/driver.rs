//! Printer Driver Interface messages ([MS-RDPEXPS 2.2.4]), carried on the `XPSRD` channel.
//!
//! DEVMODEs, device capability buffers, and printer property values are driver-defined and carried as opaque bytes.
//! The asynchronous printer and document properties requests hand the client a server callback interface,
//! which the client calls with [`CallbackRequest`] once the dialog closes.
//!
//! [MS-RDPEXPS 2.2.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/

use alloc::vec::Vec;

use ironrdp_core::{Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size};

use super::{
    DeviceCapability, MessageHeader, PrinterProperty, QueryInterfaceReply, REQUEST_HEADER_SIZE, RESPONSE_HEADER_SIZE,
    RIMCALL_QUERYINTERFACE, RIMCALL_RELEASE, blob_size, guid_size, interface_size, read_blob, read_guid,
    read_interface, read_list, read_u16, read_u32, read_u64, write_blob, write_interface,
};

/// INIT_PRINTER_REQ FunctionId.
pub const INIT_PRINTER_REQ: u32 = 0x0000_0100;
/// GET_ALL_DEV_CAPS_REQ FunctionId.
pub const GET_ALL_DEV_CAPS_REQ: u32 = 0x0000_0101;
/// CONVERT_DEVMODE_REQ FunctionId.
pub const CONVERT_DEVMODE_REQ: u32 = 0x0000_0102;
/// FunctionId 0x103, which no specification defines.
///
/// Windows App's stub reads no payload and answers with a 32-bit byte count, that many bytes, and an HRESULT;
/// its implementation returns no bytes and `E_NOTIMPL`.
pub const UNDOCUMENTED_0X103_REQ: u32 = 0x0000_0103;
/// GET_DEVICE_CAP_REQ FunctionId.
pub const GET_DEVICE_CAP_REQ: u32 = 0x0000_0104;
/// DOC_PROPERTIES_REQ FunctionId.
pub const DOC_PROPERTIES_REQ: u32 = 0x0000_0105;
/// ASYNC_DOC_PROPS_REQ FunctionId.
pub const ASYNC_DOC_PROPS_REQ: u32 = 0x0000_0106;
/// ASYNC_PRINTER_PROPS_REQ FunctionId.
pub const ASYNC_PRINTER_PROPS_REQ: u32 = 0x0000_0107;
/// FunctionId 0x108, the synchronous printer properties call, which no specification defines.
///
/// Windows App names it `PrinterProperties`.
pub const PRINTER_PROPS_REQ: u32 = 0x0000_0108;
/// CANCEL_ASYNC_DOC_PROPS_REQ FunctionId.
pub const CANCEL_ASYNC_DOC_PROPS_REQ: u32 = 0x0000_0109;
/// CANCEL_ASYNC_PRINTER_PROPS_REQ FunctionId.
pub const CANCEL_ASYNC_PRINTER_PROPS_REQ: u32 = 0x0000_010A;
/// MOVE_DOC_PROPERTIES_REQ FunctionId.
pub const MOVE_DOC_PROPERTIES_REQ: u32 = 0x0000_010B;
/// MXDC_GETPDEV_ADJUSTMENT_REQ FunctionId.
pub const MXDC_GETPDEV_ADJUSTMENT_REQ: u32 = 0x0000_010C;

/// PRINTER_PROPS_CALLBACK_REQ and DOC_PROPS_CALLBACK_REQ FunctionId, each on its own callback interface.
pub const PROPS_CALLBACK_REQ: u32 = 0x0000_0100;

/// ASYNC_PRINTER_PROPS_REQ and PRINTER_PROPS_REQ flag: open the printer with the user's rights rather than administrative ones.
pub const XPSREDIR_PRINTER_PROPERTIES_FLAGS_NO_PERMISSION: u32 = 0x0000_0001;

/// Server Convert Devmode Request (CONVERT_DEVMODE_REQ, [MS-RDPEXPS 2.2.4.2.3]).
///
/// [MS-RDPEXPS 2.2.4.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertDevmodeRequest {
    /// The `fMode` of `DrvConvertDevMode`, such as `CDM_DRIVER_DEFAULT` (4).
    pub mode: u32,
    pub devmode_in: Vec<u8>,
    pub devmode_out: Vec<u8>,
    /// Largest output the server accepts, in bytes (`cbProvided`).
    pub output_size: u32,
}

/// Server Get Device Capability Request (GET_DEVICE_CAP_REQ, [MS-RDPEXPS 2.2.4.2.5]).
///
/// [MS-RDPEXPS 2.2.4.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCapabilityRequest {
    pub devmode: Vec<u8>,
    /// The `DC_*` capability index of `DeviceCapabilities`.
    pub capability: u16,
    /// Largest output the server accepts, in bytes (`InputBufferSize`).
    pub output_size: u32,
}

/// Server Document Properties Request (DOC_PROPERTIES_REQ, [MS-RDPEXPS 2.2.4.2.7]), also the start of ASYNC_DOC_PROPS_REQ.
///
/// [MS-RDPEXPS 2.2.4.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentPropertiesRequest {
    /// The `fMode` of `DocumentProperties`, such as `DM_OUT_BUFFER` (2) or `DM_IN_PROMPT` (4).
    pub mode: u32,
    /// The server window that parents any dialog; its low 32 bits are a RAIL WindowId when RemoteApp is active.
    pub server_window: u64,
    pub devmode: Vec<u8>,
    /// Largest output DEVMODE the server accepts, in bytes.
    pub output_size: u32,
}

impl DocumentPropertiesRequest {
    fn size(&self) -> usize {
        4 /* fMode */ + 8 /* hServerWindow */ + blob_size(&self.devmode) + 4 /* OutputDevModeSize */
    }

    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        dst.write_u32(self.mode);
        dst.write_u64(self.server_window);
        write_blob(dst, &self.devmode, "cbDevmodeIn")?;
        dst.write_u32(self.output_size);
        Ok(())
    }

    fn decode(src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        Ok(Self {
            mode: read_u32(src, "fMode")?,
            server_window: read_u64(src, "hServerWindow")?,
            devmode: read_blob(src, "cbDevmodeIn")?,
            output_size: read_u32(src, "OutputDevModeSize")?,
        })
    }
}

/// Server Get Device Adjustment Request (MXDC_GETPDEV_ADJUSTMENT_REQ, [MS-RDPEXPS 2.2.4.2.9]).
///
/// [MS-RDPEXPS 2.2.4.2.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdevAdjustmentRequest {
    pub devmode: Vec<u8>,
    pub input: Vec<u8>,
    pub properties: Vec<PrinterProperty>,
}

/// A server request on the `XPSRD` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverRequest {
    pub header: MessageHeader,
    pub call: DriverCall,
}

/// The call a [`DriverRequest`] makes, selected by its FunctionId.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverCall {
    /// IFACE_RELEASE ([MS-RDPEXPS 2.2.2.2]); it has no response.
    ///
    /// [MS-RDPEXPS 2.2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    Release,
    /// QI_REQ ([MS-RDPEXPS 2.2.2.1.1]).
    ///
    /// [MS-RDPEXPS 2.2.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    QueryInterface { interface_guid: [u8; 16] },
    /// INIT_PRINTER_REQ ([MS-RDPEXPS 2.2.4.1.1]).
    ///
    /// [MS-RDPEXPS 2.2.4.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    InitializePrinter { client_printer_id: u32 },
    /// GET_ALL_DEV_CAPS_REQ ([MS-RDPEXPS 2.2.4.2.1]).
    ///
    /// [MS-RDPEXPS 2.2.4.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    GetAllDeviceCapabilities,
    /// CONVERT_DEVMODE_REQ ([MS-RDPEXPS 2.2.4.2.3]).
    ///
    /// [MS-RDPEXPS 2.2.4.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    ConvertDevmode(ConvertDevmodeRequest),
    /// FunctionId 0x103, which carries no payload.
    Undocumented0x103,
    /// GET_DEVICE_CAP_REQ ([MS-RDPEXPS 2.2.4.2.5]).
    ///
    /// [MS-RDPEXPS 2.2.4.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    GetDeviceCapability(DeviceCapabilityRequest),
    /// DOC_PROPERTIES_REQ ([MS-RDPEXPS 2.2.4.2.7]).
    ///
    /// [MS-RDPEXPS 2.2.4.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    DocumentProperties(DocumentPropertiesRequest),
    /// ASYNC_DOC_PROPS_REQ ([MS-RDPEXPS 2.2.4.3.2.1]).
    ///
    /// `callback` is the server interface for DOC_PROPS_CALLBACK_REQ; the field the specification calls Reserved is the interface count.
    ///
    /// [MS-RDPEXPS 2.2.4.3.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    AsyncDocumentProperties {
        request: DocumentPropertiesRequest,
        callback: Option<u32>,
    },
    /// ASYNC_PRINTER_PROPS_REQ ([MS-RDPEXPS 2.2.4.3.1.1]).
    ///
    /// `callback` is the server interface for PRINTER_PROPS_CALLBACK_REQ; the field the specification calls Reserved is the interface count.
    ///
    /// [MS-RDPEXPS 2.2.4.3.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    AsyncPrinterProperties {
        flags: u32,
        server_window: u64,
        callback: Option<u32>,
    },
    /// FunctionId 0x108: show the printer properties and answer when the dialog closes.
    PrinterProperties { flags: u32, server_window: u64 },
    /// CANCEL_ASYNC_DOC_PROPS_REQ ([MS-RDPEXPS 2.2.4.3.2.5]).
    ///
    /// [MS-RDPEXPS 2.2.4.3.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    CancelAsyncDocumentProperties,
    /// CANCEL_ASYNC_PRINTER_PROPS_REQ ([MS-RDPEXPS 2.2.4.3.1.5]).
    ///
    /// [MS-RDPEXPS 2.2.4.3.1.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    CancelAsyncPrinterProperties,
    /// MOVE_DOC_PROPERTIES_REQ ([MS-RDPEXPS 2.2.4.3.2.7]): an offset relative to the window the dialog belongs to.
    ///
    /// [MS-RDPEXPS 2.2.4.3.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    MoveDocumentProperties { x: u32, y: u32 },
    /// MXDC_GETPDEV_ADJUSTMENT_REQ ([MS-RDPEXPS 2.2.4.2.9]).
    ///
    /// [MS-RDPEXPS 2.2.4.2.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    GetPdevAdjustment(PdevAdjustmentRequest),
    /// A FunctionId this interface does not define; its payload is ignored.
    Unsupported { function_id: u32 },
}

impl DriverCall {
    pub fn function_id(&self) -> u32 {
        match self {
            Self::Release => RIMCALL_RELEASE,
            Self::QueryInterface { .. } => RIMCALL_QUERYINTERFACE,
            Self::InitializePrinter { .. } => INIT_PRINTER_REQ,
            Self::GetAllDeviceCapabilities => GET_ALL_DEV_CAPS_REQ,
            Self::ConvertDevmode(_) => CONVERT_DEVMODE_REQ,
            Self::Undocumented0x103 => UNDOCUMENTED_0X103_REQ,
            Self::GetDeviceCapability(_) => GET_DEVICE_CAP_REQ,
            Self::DocumentProperties(_) => DOC_PROPERTIES_REQ,
            Self::AsyncDocumentProperties { .. } => ASYNC_DOC_PROPS_REQ,
            Self::AsyncPrinterProperties { .. } => ASYNC_PRINTER_PROPS_REQ,
            Self::PrinterProperties { .. } => PRINTER_PROPS_REQ,
            Self::CancelAsyncDocumentProperties => CANCEL_ASYNC_DOC_PROPS_REQ,
            Self::CancelAsyncPrinterProperties => CANCEL_ASYNC_PRINTER_PROPS_REQ,
            Self::MoveDocumentProperties { .. } => MOVE_DOC_PROPERTIES_REQ,
            Self::GetPdevAdjustment(_) => MXDC_GETPDEV_ADJUSTMENT_REQ,
            Self::Unsupported { function_id } => *function_id,
        }
    }

    fn payload_size(&self) -> usize {
        match self {
            Self::Release
            | Self::GetAllDeviceCapabilities
            | Self::Undocumented0x103
            | Self::CancelAsyncDocumentProperties
            | Self::CancelAsyncPrinterProperties
            | Self::Unsupported { .. } => 0,
            Self::QueryInterface { .. } => guid_size(),
            Self::InitializePrinter { .. } => {
                4 /* ClientPrinterId */
            }
            Self::ConvertDevmode(request) => {
                4 /* fMode */ + blob_size(&request.devmode_in) + blob_size(&request.devmode_out) + 4 /* cbProvided */
            }
            Self::GetDeviceCapability(request) => {
                blob_size(&request.devmode) + 2 /* DeviceCap */ + 4 /* InputBufferSize */
            }
            Self::DocumentProperties(request) => request.size(),
            Self::AsyncDocumentProperties { request, callback } => request.size() + interface_size(*callback),
            Self::AsyncPrinterProperties { callback, .. } => {
                4 /* Flags */ + 8 /* hServerWindow */ + interface_size(*callback)
            }
            Self::PrinterProperties { .. } => {
                4 /* Flags */ + 8 /* hServerWindow */
            }
            Self::MoveDocumentProperties { .. } => {
                4 /* xPos */ + 4 /* yPos */
            }
            Self::GetPdevAdjustment(request) => {
                blob_size(&request.devmode)
                    + blob_size(&request.input)
                    + 4 /* numInProps */
                    + request.properties.iter().map(PrinterProperty::size).sum::<usize>()
            }
        }
    }
}

impl DriverRequest {
    const NAME: &'static str = "DriverRequest";
}

impl Encode for DriverRequest {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.header.encode(dst);
        dst.write_u32(self.call.function_id());
        match &self.call {
            DriverCall::Release
            | DriverCall::GetAllDeviceCapabilities
            | DriverCall::Undocumented0x103
            | DriverCall::CancelAsyncDocumentProperties
            | DriverCall::CancelAsyncPrinterProperties
            | DriverCall::Unsupported { .. } => {}
            DriverCall::QueryInterface { interface_guid } => dst.write_array(*interface_guid),
            DriverCall::InitializePrinter { client_printer_id } => dst.write_u32(*client_printer_id),
            DriverCall::ConvertDevmode(request) => {
                dst.write_u32(request.mode);
                write_blob(dst, &request.devmode_in, "cbDevmodeIn")?;
                write_blob(dst, &request.devmode_out, "cbDevmodeOut")?;
                dst.write_u32(request.output_size);
            }
            DriverCall::GetDeviceCapability(request) => {
                write_blob(dst, &request.devmode, "cbDevmodeIn")?;
                dst.write_u16(request.capability);
                dst.write_u32(request.output_size);
            }
            DriverCall::DocumentProperties(request) => request.encode(dst)?,
            DriverCall::AsyncDocumentProperties { request, callback } => {
                request.encode(dst)?;
                write_interface(dst, *callback);
            }
            DriverCall::AsyncPrinterProperties {
                flags,
                server_window,
                callback,
            } => {
                dst.write_u32(*flags);
                dst.write_u64(*server_window);
                write_interface(dst, *callback);
            }
            DriverCall::PrinterProperties { flags, server_window } => {
                dst.write_u32(*flags);
                dst.write_u64(*server_window);
            }
            DriverCall::MoveDocumentProperties { x, y } => {
                dst.write_u32(*x);
                dst.write_u32(*y);
            }
            DriverCall::GetPdevAdjustment(request) => {
                write_blob(dst, &request.devmode, "cbDevModeIn")?;
                write_blob(dst, &request.input, "cbInBuffer")?;
                dst.write_u32(cast_length!(Self::NAME, "numInProps", request.properties.len())?);
                for property in &request.properties {
                    property.encode(dst)?;
                }
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        REQUEST_HEADER_SIZE + self.call.payload_size()
    }
}

impl<'de> Decode<'de> for DriverRequest {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let header = MessageHeader::decode(src)?;
        let function_id = read_u32(src, "FunctionId")?;
        let call = match function_id {
            RIMCALL_RELEASE => DriverCall::Release,
            RIMCALL_QUERYINTERFACE => DriverCall::QueryInterface {
                interface_guid: read_guid(src)?,
            },
            INIT_PRINTER_REQ => DriverCall::InitializePrinter {
                client_printer_id: read_u32(src, "ClientPrinterId")?,
            },
            GET_ALL_DEV_CAPS_REQ => DriverCall::GetAllDeviceCapabilities,
            CONVERT_DEVMODE_REQ => DriverCall::ConvertDevmode(ConvertDevmodeRequest {
                mode: read_u32(src, "fMode")?,
                devmode_in: read_blob(src, "cbDevmodeIn")?,
                devmode_out: read_blob(src, "cbDevmodeOut")?,
                output_size: read_u32(src, "cbProvided")?,
            }),
            UNDOCUMENTED_0X103_REQ => DriverCall::Undocumented0x103,
            GET_DEVICE_CAP_REQ => DriverCall::GetDeviceCapability(DeviceCapabilityRequest {
                devmode: read_blob(src, "cbDevmodeIn")?,
                capability: read_u16(src, "DeviceCap")?,
                output_size: read_u32(src, "InputBufferSize")?,
            }),
            DOC_PROPERTIES_REQ => DriverCall::DocumentProperties(DocumentPropertiesRequest::decode(src)?),
            ASYNC_DOC_PROPS_REQ => DriverCall::AsyncDocumentProperties {
                request: DocumentPropertiesRequest::decode(src)?,
                callback: read_interface(src, "Callback")?,
            },
            ASYNC_PRINTER_PROPS_REQ => DriverCall::AsyncPrinterProperties {
                flags: read_u32(src, "Flags")?,
                server_window: read_u64(src, "hServerWindow")?,
                callback: read_interface(src, "Callback")?,
            },
            PRINTER_PROPS_REQ => DriverCall::PrinterProperties {
                flags: read_u32(src, "Flags")?,
                server_window: read_u64(src, "hServerWindow")?,
            },
            CANCEL_ASYNC_DOC_PROPS_REQ => DriverCall::CancelAsyncDocumentProperties,
            CANCEL_ASYNC_PRINTER_PROPS_REQ => DriverCall::CancelAsyncPrinterProperties,
            MOVE_DOC_PROPERTIES_REQ => DriverCall::MoveDocumentProperties {
                x: read_u32(src, "xPos")?,
                y: read_u32(src, "yPos")?,
            },
            MXDC_GETPDEV_ADJUSTMENT_REQ => DriverCall::GetPdevAdjustment(PdevAdjustmentRequest {
                devmode: read_blob(src, "cbDevModeIn")?,
                input: read_blob(src, "cbInBuffer")?,
                properties: read_properties(src, "numInProps")?,
            }),
            function_id => DriverCall::Unsupported { function_id },
        };
        Ok(Self { header, call })
    }
}

impl ironrdp_dvc::DvcEncode for DriverRequest {}

/// Client Get All Dev Caps Response (GET_ALL_DEV_CAPS_RSP, [MS-RDPEXPS 2.2.4.2.2]).
///
/// [MS-RDPEXPS 2.2.4.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllDeviceCapabilitiesReply {
    pub capabilities: Vec<DeviceCapability>,
    pub result: u32,
}

/// Client Convert Devmode Response (CONVERT_DEVMODE_RSP, [MS-RDPEXPS 2.2.4.2.4]).
///
/// [MS-RDPEXPS 2.2.4.2.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertDevmodeReply {
    pub output: Vec<u8>,
    /// Size of the whole driver output, which exceeds `output` when the server's buffer is too small.
    pub needed: u32,
    /// `TRUE` (1) on success, `FALSE` (0) on failure.
    pub return_value: u32,
    pub error_code: u32,
    pub result: u32,
}

/// The response to FunctionId 0x103: a byte buffer and an HRESULT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undocumented0x103Reply {
    pub data: Vec<u8>,
    pub result: u32,
}

/// Client Get Device Capability Response (GET_DEVICE_CAP_RSP, [MS-RDPEXPS 2.2.4.2.6]).
///
/// [MS-RDPEXPS 2.2.4.2.6]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCapabilityReply {
    pub return_value: u32,
    pub output: Vec<u8>,
    pub result: u32,
}

/// Client Document Properties Response (DOC_PROPERTIES_RSP, [MS-RDPEXPS 2.2.4.2.8]).
///
/// [MS-RDPEXPS 2.2.4.2.8]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentPropertiesReply {
    pub return_value: u32,
    pub error_code: u32,
    pub devmode: Vec<u8>,
    pub result: u32,
}

/// The response to FunctionId 0x108: the outcome of the printer properties dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrinterPropertiesReply {
    pub return_value: u32,
    pub error_code: u32,
    pub result: u32,
}

/// Client Get Device Adjustment Reply (MXDC_GETPDEV_ADJUSTMENT_RSP, [MS-RDPEXPS 2.2.4.2.10]).
///
/// [MS-RDPEXPS 2.2.4.2.10]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdevAdjustmentReply {
    pub properties: Vec<PrinterProperty>,
    pub result: u32,
}

/// A client response on the `XPSRD` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverResponse {
    pub header: MessageHeader,
    pub reply: DriverReply,
}

/// The payload of a [`DriverResponse`], which depends on the FunctionId of the request it answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverReply {
    /// The failure response to a FunctionId the client does not support ([MS-RDPEXPS 3.1.5.1]): no payload.
    ///
    /// [MS-RDPEXPS 3.1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    NotSupported,
    QueryInterface(QueryInterfaceReply),
    /// A response that carries only an HRESULT: INIT_PRINTER_RSP, ASYNC_DOC_PROPS_RSP, ASYNC_PRINTER_PROPS_RSP,
    /// CANCEL_ASYNC_DOC_PROPS_RSP, CANCEL_ASYNC_PRINTER_PROPS_RSP, or MOVE_DOC_PROPERTIES_RSP.
    Status {
        result: u32,
    },
    AllDeviceCapabilities(AllDeviceCapabilitiesReply),
    ConvertDevmode(ConvertDevmodeReply),
    Undocumented0x103(Undocumented0x103Reply),
    DeviceCapability(DeviceCapabilityReply),
    DocumentProperties(DocumentPropertiesReply),
    PrinterProperties(PrinterPropertiesReply),
    PdevAdjustment(PdevAdjustmentReply),
}

impl DriverReply {
    fn payload_size(&self) -> usize {
        match self {
            Self::NotSupported => 0,
            Self::QueryInterface(reply) => reply.size(),
            Self::Status { .. } => {
                4 /* Result */
            }
            Self::AllDeviceCapabilities(reply) => {
                4 /* numCaps */ + reply.capabilities.iter().map(DeviceCapability::size).sum::<usize>() + 4 /* Result */
            }
            Self::ConvertDevmode(reply) => {
                blob_size(&reply.output) + 4 /* cbNeeded */ + 4 /* ReturnValue */ + 4 /* ErrorCode */ + 4 /* Result */
            }
            Self::Undocumented0x103(reply) => {
                blob_size(&reply.data) + 4 /* Result */
            }
            Self::DeviceCapability(reply) => {
                4 /* ReturnValue */ + blob_size(&reply.output) + 4 /* Result */
            }
            Self::DocumentProperties(reply) => {
                4 /* ReturnValue */ + 4 /* ErrorCode */ + blob_size(&reply.devmode) + 4 /* Result */
            }
            Self::PrinterProperties(_) => {
                4 /* ReturnValue */ + 4 /* ErrorCode */ + 4 /* Result */
            }
            Self::PdevAdjustment(reply) => {
                4 /* numOutProps */ + reply.properties.iter().map(PrinterProperty::size).sum::<usize>() + 4 /* Result */
            }
        }
    }
}

impl DriverResponse {
    const NAME: &'static str = "DriverResponse";

    /// Decodes the response to a request with `function_id`.
    ///
    /// A response without payload decodes as [`DriverReply::NotSupported`].
    pub fn decode_reply(function_id: u32, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        let header = MessageHeader::decode(src)?;
        if src.is_empty() {
            return Ok(Self {
                header,
                reply: DriverReply::NotSupported,
            });
        }
        let reply = match function_id {
            RIMCALL_QUERYINTERFACE => DriverReply::QueryInterface(QueryInterfaceReply::decode(src)?),
            INIT_PRINTER_REQ
            | ASYNC_DOC_PROPS_REQ
            | ASYNC_PRINTER_PROPS_REQ
            | CANCEL_ASYNC_DOC_PROPS_REQ
            | CANCEL_ASYNC_PRINTER_PROPS_REQ
            | MOVE_DOC_PROPERTIES_REQ => DriverReply::Status {
                result: read_u32(src, "Result")?,
            },
            GET_ALL_DEV_CAPS_REQ => {
                let count = read_u32(src, "numCaps")?;
                let capabilities = read_list(src, count, DeviceCapability::decode)?;
                DriverReply::AllDeviceCapabilities(AllDeviceCapabilitiesReply {
                    capabilities,
                    result: read_u32(src, "Result")?,
                })
            }
            CONVERT_DEVMODE_REQ => DriverReply::ConvertDevmode(ConvertDevmodeReply {
                output: read_blob(src, "cbOutputBufferSize")?,
                needed: read_u32(src, "cbNeeded")?,
                return_value: read_u32(src, "ReturnValue")?,
                error_code: read_u32(src, "ErrorCode")?,
                result: read_u32(src, "Result")?,
            }),
            UNDOCUMENTED_0X103_REQ => DriverReply::Undocumented0x103(Undocumented0x103Reply {
                data: read_blob(src, "cbData")?,
                result: read_u32(src, "Result")?,
            }),
            GET_DEVICE_CAP_REQ => DriverReply::DeviceCapability(DeviceCapabilityReply {
                return_value: read_u32(src, "ReturnValue")?,
                output: read_blob(src, "cbOutputBufferSize")?,
                result: read_u32(src, "Result")?,
            }),
            DOC_PROPERTIES_REQ => DriverReply::DocumentProperties(DocumentPropertiesReply {
                return_value: read_u32(src, "ReturnValue")?,
                error_code: read_u32(src, "ErrorCode")?,
                devmode: read_blob(src, "cbOutDevModeSize")?,
                result: read_u32(src, "Result")?,
            }),
            PRINTER_PROPS_REQ => DriverReply::PrinterProperties(PrinterPropertiesReply {
                return_value: read_u32(src, "ReturnValue")?,
                error_code: read_u32(src, "ErrorCode")?,
                result: read_u32(src, "Result")?,
            }),
            MXDC_GETPDEV_ADJUSTMENT_REQ => DriverReply::PdevAdjustment(PdevAdjustmentReply {
                properties: read_properties(src, "numOutProps")?,
                result: read_u32(src, "Result")?,
            }),
            _ => DriverReply::NotSupported,
        };
        Ok(Self { header, reply })
    }
}

impl Encode for DriverResponse {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.header.encode(dst);
        match &self.reply {
            DriverReply::NotSupported => {}
            DriverReply::QueryInterface(reply) => reply.encode(dst),
            DriverReply::Status { result } => dst.write_u32(*result),
            DriverReply::AllDeviceCapabilities(reply) => {
                dst.write_u32(cast_length!(Self::NAME, "numCaps", reply.capabilities.len())?);
                for capability in &reply.capabilities {
                    capability.encode(dst)?;
                }
                dst.write_u32(reply.result);
            }
            DriverReply::ConvertDevmode(reply) => {
                write_blob(dst, &reply.output, "cbOutputBufferSize")?;
                dst.write_u32(reply.needed);
                dst.write_u32(reply.return_value);
                dst.write_u32(reply.error_code);
                dst.write_u32(reply.result);
            }
            DriverReply::Undocumented0x103(reply) => {
                write_blob(dst, &reply.data, "cbData")?;
                dst.write_u32(reply.result);
            }
            DriverReply::DeviceCapability(reply) => {
                dst.write_u32(reply.return_value);
                write_blob(dst, &reply.output, "cbOutputBufferSize")?;
                dst.write_u32(reply.result);
            }
            DriverReply::DocumentProperties(reply) => {
                dst.write_u32(reply.return_value);
                dst.write_u32(reply.error_code);
                write_blob(dst, &reply.devmode, "cbOutDevModeSize")?;
                dst.write_u32(reply.result);
            }
            DriverReply::PrinterProperties(reply) => {
                dst.write_u32(reply.return_value);
                dst.write_u32(reply.error_code);
                dst.write_u32(reply.result);
            }
            DriverReply::PdevAdjustment(reply) => {
                dst.write_u32(cast_length!(Self::NAME, "numOutProps", reply.properties.len())?);
                for property in &reply.properties {
                    property.encode(dst)?;
                }
                dst.write_u32(reply.result);
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        RESPONSE_HEADER_SIZE + self.reply.payload_size()
    }
}

impl ironrdp_dvc::DvcEncode for DriverResponse {}

/// The client's call on a server callback interface once a properties dialog closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackCall {
    /// PRINTER_PROPS_CALLBACK_REQ ([MS-RDPEXPS 2.2.4.3.1.3]).
    ///
    /// [MS-RDPEXPS 2.2.4.3.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    PrinterProperties { return_value: u32, error_code: u32 },
    /// DOC_PROPS_CALLBACK_REQ ([MS-RDPEXPS 2.2.4.3.2.3]).
    ///
    /// [MS-RDPEXPS 2.2.4.3.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    DocumentProperties {
        return_value: u32,
        error_code: u32,
        devmode: Vec<u8>,
    },
}

/// A client request on a server callback interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackRequest {
    /// The callback InterfaceId and a MessageId.
    pub header: MessageHeader,
    pub call: CallbackCall,
}

impl CallbackRequest {
    const NAME: &'static str = "CallbackRequest";
}

impl Encode for CallbackRequest {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.header.encode(dst);
        dst.write_u32(PROPS_CALLBACK_REQ);
        match &self.call {
            CallbackCall::PrinterProperties {
                return_value,
                error_code,
            } => {
                dst.write_u32(*return_value);
                dst.write_u32(*error_code);
            }
            CallbackCall::DocumentProperties {
                return_value,
                error_code,
                devmode,
            } => {
                dst.write_u32(*return_value);
                dst.write_u32(*error_code);
                write_blob(dst, devmode, "cbDevmode")?;
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        REQUEST_HEADER_SIZE
            + 4 /* ReturnValue */
            + 4 /* ErrorCode */
            + match &self.call {
                CallbackCall::PrinterProperties { .. } => 0,
                CallbackCall::DocumentProperties { devmode, .. } => blob_size(devmode),
            }
    }
}

impl ironrdp_dvc::DvcEncode for CallbackRequest {}

/// Server Printer or Document Properties Callback Response (PRINTER_PROPS_CALLBACK_RSP, DOC_PROPS_CALLBACK_RSP).
///
/// The specification names the 32-bit field Reserved; Windows App reads it as the HRESULT of the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallbackResponse {
    pub header: MessageHeader,
    pub result: u32,
}

impl CallbackResponse {
    const NAME: &'static str = "CallbackResponse";
}

impl Encode for CallbackResponse {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.header.encode(dst);
        dst.write_u32(self.result);
        Ok(())
    }

    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn size(&self) -> usize {
        RESPONSE_HEADER_SIZE + 4 /* Result */
    }
}

impl<'de> Decode<'de> for CallbackResponse {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        Ok(Self {
            header: MessageHeader::decode(src)?,
            result: read_u32(src, "Result")?,
        })
    }
}

fn read_properties(src: &mut ReadCursor<'_>, field: &'static str) -> DecodeResult<Vec<PrinterProperty>> {
    let count = read_u32(src, field)?;
    read_list(src, count, PrinterProperty::decode)
}
