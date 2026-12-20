//! Printer Ticket Interface messages ([MS-RDPEXPS 2.2.3]), carried on the `TSVCTKT` channel.
//!
//! Print tickets and print capabilities are XML documents and DEVMODEs are driver-defined binary structures;
//! the protocol carries both as opaque bytes.
//!
//! [MS-RDPEXPS 2.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/

use alloc::string::String;
use alloc::vec::Vec;

use ironrdp_core::{Decode, DecodeResult, Encode, EncodeResult, ReadCursor, WriteCursor, cast_length, ensure_size};

use super::{
    MessageHeader, QueryInterfaceReply, REQUEST_HEADER_SIZE, RESPONSE_HEADER_SIZE, RIMCALL_QUERYINTERFACE,
    RIMCALL_RELEASE, blob_size, guid_size, nullable_blob_size, nullable_wide_string_size, read_blob, read_guid,
    read_list, read_nullable_blob, read_nullable_wide_string, read_u32, read_wide_string, wide_string_size, write_blob,
    write_nullable_blob, write_nullable_wide_string, write_wide_string,
};

/// GET_SUPPORTED_VERSIONS_REQ FunctionId.
pub const GET_SUPPORTED_VERSIONS_REQ: u32 = 0x0000_0100;
/// BIND_PRINTER_REQ FunctionId.
pub const BIND_PRINTER_REQ: u32 = 0x0000_0101;
/// QUERY_DEV_NS_REQ FunctionId.
pub const QUERY_DEV_NS_REQ: u32 = 0x0000_0102;
/// PRINT_TKT_TO_DEVMODE_REQ FunctionId.
pub const PRINT_TKT_TO_DEVMODE_REQ: u32 = 0x0000_0103;
/// DEVMODE_TO_PRINT_TKT_REQ FunctionId.
pub const DEVMODE_TO_PRINT_TKT_REQ: u32 = 0x0000_0104;
/// PRINT_CAPS_REQ FunctionId.
pub const PRINT_CAPS_REQ: u32 = 0x0000_0105;
/// PRINT_CAPS_FROM_PRINT_TKT_REQ FunctionId.
pub const PRINT_CAPS_FROM_PRINT_TKT_REQ: u32 = 0x0000_0106;
/// VALIDATE_PRINT_TKT_REQ FunctionId.
pub const VALIDATE_PRINT_TKT_REQ: u32 = 0x0000_0107;

/// A server request on the `TSVCTKT` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketRequest {
    pub header: MessageHeader,
    pub call: TicketCall,
}

/// The call a [`TicketRequest`] makes, selected by its FunctionId.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketCall {
    /// IFACE_RELEASE ([MS-RDPEXPS 2.2.2.2]); it has no response.
    ///
    /// [MS-RDPEXPS 2.2.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    Release,
    /// QI_REQ ([MS-RDPEXPS 2.2.2.1.1]).
    ///
    /// [MS-RDPEXPS 2.2.2.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    QueryInterface { interface_guid: [u8; 16] },
    /// GET_SUPPORTED_VERSIONS_REQ ([MS-RDPEXPS 2.2.3.1.1]).
    ///
    /// [MS-RDPEXPS 2.2.3.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    GetSupportedVersions { client_printer_id: u32 },
    /// BIND_PRINTER_REQ ([MS-RDPEXPS 2.2.3.1.3]).
    ///
    /// [MS-RDPEXPS 2.2.3.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    BindPrinter { client_printer_id: u32, version: u32 },
    /// QUERY_DEV_NS_REQ ([MS-RDPEXPS 2.2.3.2.1]).
    ///
    /// [MS-RDPEXPS 2.2.3.2.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    QueryDeviceNamespace,
    /// PRINT_TKT_TO_DEVMODE_REQ ([MS-RDPEXPS 2.2.3.2.3]).
    ///
    /// [MS-RDPEXPS 2.2.3.2.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    PrintTicketToDevmode { print_ticket: Vec<u8>, devmode: Vec<u8> },
    /// DEVMODE_TO_PRINT_TKT_REQ ([MS-RDPEXPS 2.2.3.2.5]).
    ///
    /// [MS-RDPEXPS 2.2.3.2.5]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    DevmodeToPrintTicket { devmode: Vec<u8>, print_ticket: Vec<u8> },
    /// PRINT_CAPS_REQ ([MS-RDPEXPS 2.2.3.2.7]).
    ///
    /// [MS-RDPEXPS 2.2.3.2.7]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    PrintCapabilities,
    /// PRINT_CAPS_FROM_PRINT_TKT_REQ ([MS-RDPEXPS 2.2.3.2.9]).
    ///
    /// [MS-RDPEXPS 2.2.3.2.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    PrintCapabilitiesFromPrintTicket { print_ticket: Vec<u8> },
    /// VALIDATE_PRINT_TKT_REQ ([MS-RDPEXPS 2.2.3.2.11]).
    ///
    /// [MS-RDPEXPS 2.2.3.2.11]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    ValidatePrintTicket { print_ticket: Vec<u8> },
    /// A FunctionId this interface does not define; its payload is ignored.
    Unsupported { function_id: u32 },
}

impl TicketCall {
    pub fn function_id(&self) -> u32 {
        match self {
            Self::Release => RIMCALL_RELEASE,
            Self::QueryInterface { .. } => RIMCALL_QUERYINTERFACE,
            Self::GetSupportedVersions { .. } => GET_SUPPORTED_VERSIONS_REQ,
            Self::BindPrinter { .. } => BIND_PRINTER_REQ,
            Self::QueryDeviceNamespace => QUERY_DEV_NS_REQ,
            Self::PrintTicketToDevmode { .. } => PRINT_TKT_TO_DEVMODE_REQ,
            Self::DevmodeToPrintTicket { .. } => DEVMODE_TO_PRINT_TKT_REQ,
            Self::PrintCapabilities => PRINT_CAPS_REQ,
            Self::PrintCapabilitiesFromPrintTicket { .. } => PRINT_CAPS_FROM_PRINT_TKT_REQ,
            Self::ValidatePrintTicket { .. } => VALIDATE_PRINT_TKT_REQ,
            Self::Unsupported { function_id } => *function_id,
        }
    }

    fn payload_size(&self) -> usize {
        match self {
            Self::Release | Self::QueryDeviceNamespace | Self::PrintCapabilities | Self::Unsupported { .. } => 0,
            Self::QueryInterface { .. } => guid_size(),
            Self::GetSupportedVersions { .. } => {
                4 /* ClientPrinterId */
            }
            Self::BindPrinter { .. } => {
                4 /* ClientPrinterId */ + 4 /* Version */
            }
            Self::PrintTicketToDevmode { print_ticket, devmode }
            | Self::DevmodeToPrintTicket { devmode, print_ticket } => blob_size(print_ticket) + blob_size(devmode),
            Self::PrintCapabilitiesFromPrintTicket { print_ticket } | Self::ValidatePrintTicket { print_ticket } => {
                blob_size(print_ticket)
            }
        }
    }
}

impl TicketRequest {
    const NAME: &'static str = "TicketRequest";
}

impl Encode for TicketRequest {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.header.encode(dst);
        dst.write_u32(self.call.function_id());
        match &self.call {
            TicketCall::Release
            | TicketCall::QueryDeviceNamespace
            | TicketCall::PrintCapabilities
            | TicketCall::Unsupported { .. } => {}
            TicketCall::QueryInterface { interface_guid } => dst.write_array(*interface_guid),
            TicketCall::GetSupportedVersions { client_printer_id } => dst.write_u32(*client_printer_id),
            TicketCall::BindPrinter {
                client_printer_id,
                version,
            } => {
                dst.write_u32(*client_printer_id);
                dst.write_u32(*version);
            }
            TicketCall::PrintTicketToDevmode { print_ticket, devmode } => {
                write_blob(dst, print_ticket, "cbXMLSize")?;
                write_blob(dst, devmode, "cbDevmodeIn")?;
            }
            TicketCall::DevmodeToPrintTicket { devmode, print_ticket } => {
                write_blob(dst, devmode, "cbDevmodeIn")?;
                write_blob(dst, print_ticket, "cbXMLSize")?;
            }
            TicketCall::PrintCapabilitiesFromPrintTicket { print_ticket }
            | TicketCall::ValidatePrintTicket { print_ticket } => write_blob(dst, print_ticket, "cbXMLSize")?,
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

impl<'de> Decode<'de> for TicketRequest {
    fn decode(src: &mut ReadCursor<'de>) -> DecodeResult<Self> {
        let header = MessageHeader::decode(src)?;
        let function_id = read_u32(src, "FunctionId")?;
        let call = match function_id {
            RIMCALL_RELEASE => TicketCall::Release,
            RIMCALL_QUERYINTERFACE => TicketCall::QueryInterface {
                interface_guid: read_guid(src)?,
            },
            GET_SUPPORTED_VERSIONS_REQ => TicketCall::GetSupportedVersions {
                client_printer_id: read_u32(src, "ClientPrinterId")?,
            },
            BIND_PRINTER_REQ => TicketCall::BindPrinter {
                client_printer_id: read_u32(src, "ClientPrinterId")?,
                version: read_u32(src, "Version")?,
            },
            QUERY_DEV_NS_REQ => TicketCall::QueryDeviceNamespace,
            PRINT_TKT_TO_DEVMODE_REQ => TicketCall::PrintTicketToDevmode {
                print_ticket: read_blob(src, "cbXMLSize")?,
                devmode: read_blob(src, "cbDevmodeIn")?,
            },
            DEVMODE_TO_PRINT_TKT_REQ => TicketCall::DevmodeToPrintTicket {
                devmode: read_blob(src, "cbDevmodeIn")?,
                print_ticket: read_blob(src, "cbXMLSize")?,
            },
            PRINT_CAPS_REQ => TicketCall::PrintCapabilities,
            PRINT_CAPS_FROM_PRINT_TKT_REQ => TicketCall::PrintCapabilitiesFromPrintTicket {
                print_ticket: read_blob(src, "cbXMLSize")?,
            },
            VALIDATE_PRINT_TKT_REQ => TicketCall::ValidatePrintTicket {
                print_ticket: read_blob(src, "cbXMLSize")?,
            },
            function_id => TicketCall::Unsupported { function_id },
        };
        Ok(Self { header, call })
    }
}

impl ironrdp_dvc::DvcEncode for TicketRequest {}

/// Client Get Supported Versions Response (GET_SUPPORTED_VERSIONS_RSP, [MS-RDPEXPS 2.2.3.1.2]).
///
/// [MS-RDPEXPS 2.2.3.1.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupportedVersionsReply {
    pub versions: Vec<u32>,
    pub result: u32,
}

/// Client Bind Printer Response (BIND_PRINTER_RSP, [MS-RDPEXPS 2.2.3.1.4]).
///
/// [MS-RDPEXPS 2.2.3.1.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindPrinterReply {
    pub options: u32,
    pub devmode_flags: u32,
    pub namespaces: Vec<String>,
    pub result: u32,
}

/// Client Query Device Namespace Response (QUERY_DEV_NS_RSP, [MS-RDPEXPS 2.2.3.2.2]).
///
/// [MS-RDPEXPS 2.2.3.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceNamespaceReply {
    pub default_namespace: Option<String>,
    pub result: u32,
}

/// Client Print Ticket to Devmode Response (PRINT_TKT_TO_DEVMODE_RSP, [MS-RDPEXPS 2.2.3.2.4]).
///
/// [MS-RDPEXPS 2.2.3.2.4]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevmodeReply {
    pub devmode: Vec<u8>,
    pub result: u32,
}

/// A response carrying an optional XML document: DEVMODE_TO_PRINT_TKT_RSP, PRINT_CAPS_RSP, PRINT_CAPS_FROM_PRINT_TKT_RSP, or VALIDATE_PRINT_TKT_RSP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlReply {
    pub document: Option<Vec<u8>>,
    pub result: u32,
}

/// A client response on the `TSVCTKT` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketResponse {
    pub header: MessageHeader,
    pub reply: TicketReply,
}

/// The payload of a [`TicketResponse`], which depends on the FunctionId of the request it answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketReply {
    /// The failure response to a FunctionId the client does not support ([MS-RDPEXPS 3.1.5.1]): no payload.
    ///
    /// [MS-RDPEXPS 3.1.5.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpexps/
    NotSupported,
    QueryInterface(QueryInterfaceReply),
    GetSupportedVersions(SupportedVersionsReply),
    BindPrinter(BindPrinterReply),
    QueryDeviceNamespace(DeviceNamespaceReply),
    PrintTicketToDevmode(DevmodeReply),
    DevmodeToPrintTicket(XmlReply),
    PrintCapabilities(XmlReply),
    PrintCapabilitiesFromPrintTicket(XmlReply),
    ValidatePrintTicket(XmlReply),
}

impl TicketReply {
    fn payload_size(&self) -> usize {
        match self {
            Self::NotSupported => 0,
            Self::QueryInterface(reply) => reply.size(),
            Self::GetSupportedVersions(reply) => {
                4 /* NumVersions */ + reply.versions.len() * 4 + 4 /* Result */
            }
            Self::BindPrinter(reply) => {
                4 /* Options */
                    + 4 /* DevModeFlags */
                    + 4 /* NumNamespaces */
                    + reply.namespaces.iter().map(|namespace| wide_string_size(namespace)).sum::<usize>()
                    + 4 /* Result */
            }
            Self::QueryDeviceNamespace(reply) => {
                nullable_wide_string_size(reply.default_namespace.as_deref()) + 4 /* Result */
            }
            Self::PrintTicketToDevmode(reply) => {
                blob_size(&reply.devmode) + 4 /* Result */
            }
            Self::DevmodeToPrintTicket(reply)
            | Self::PrintCapabilities(reply)
            | Self::PrintCapabilitiesFromPrintTicket(reply)
            | Self::ValidatePrintTicket(reply) => {
                nullable_blob_size(reply.document.as_deref()) + 4 /* Result */
            }
        }
    }
}

impl TicketResponse {
    const NAME: &'static str = "TicketResponse";

    /// Decodes the response to a request with `function_id`.
    ///
    /// A response without payload decodes as [`TicketReply::NotSupported`].
    pub fn decode_reply(function_id: u32, src: &mut ReadCursor<'_>) -> DecodeResult<Self> {
        let header = MessageHeader::decode(src)?;
        if src.is_empty() {
            return Ok(Self {
                header,
                reply: TicketReply::NotSupported,
            });
        }
        let reply = match function_id {
            RIMCALL_QUERYINTERFACE => TicketReply::QueryInterface(QueryInterfaceReply::decode(src)?),
            GET_SUPPORTED_VERSIONS_REQ => {
                let count = read_u32(src, "NumVersions")?;
                let versions = read_list(src, count, |src| read_u32(src, "Versions"))?;
                TicketReply::GetSupportedVersions(SupportedVersionsReply {
                    versions,
                    result: read_u32(src, "Result")?,
                })
            }
            BIND_PRINTER_REQ => {
                let options = read_u32(src, "Options")?;
                let devmode_flags = read_u32(src, "DevModeFlags")?;
                let count = read_u32(src, "NumNamespaces")?;
                let namespaces = read_list(src, count, |src| read_wide_string(src, "Namespaces"))?;
                TicketReply::BindPrinter(BindPrinterReply {
                    options,
                    devmode_flags,
                    namespaces,
                    result: read_u32(src, "Result")?,
                })
            }
            QUERY_DEV_NS_REQ => TicketReply::QueryDeviceNamespace(DeviceNamespaceReply {
                default_namespace: read_nullable_wide_string(src, "DefaultNamespace")?,
                result: read_u32(src, "Result")?,
            }),
            PRINT_TKT_TO_DEVMODE_REQ => TicketReply::PrintTicketToDevmode(DevmodeReply {
                devmode: read_blob(src, "cbDevmodeOut")?,
                result: read_u32(src, "Result")?,
            }),
            DEVMODE_TO_PRINT_TKT_REQ => TicketReply::DevmodeToPrintTicket(read_xml_reply(src)?),
            PRINT_CAPS_REQ => TicketReply::PrintCapabilities(read_xml_reply(src)?),
            PRINT_CAPS_FROM_PRINT_TKT_REQ => TicketReply::PrintCapabilitiesFromPrintTicket(read_xml_reply(src)?),
            VALIDATE_PRINT_TKT_REQ => TicketReply::ValidatePrintTicket(read_xml_reply(src)?),
            _ => TicketReply::NotSupported,
        };
        return Ok(Self { header, reply });

        fn read_xml_reply(src: &mut ReadCursor<'_>) -> DecodeResult<XmlReply> {
            Ok(XmlReply {
                document: read_nullable_blob(src, "cbXMLSize")?,
                result: read_u32(src, "Result")?,
            })
        }
    }
}

impl Encode for TicketResponse {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        self.header.encode(dst);
        match &self.reply {
            TicketReply::NotSupported => {}
            TicketReply::QueryInterface(reply) => reply.encode(dst),
            TicketReply::GetSupportedVersions(reply) => {
                dst.write_u32(cast_length!(Self::NAME, "NumVersions", reply.versions.len())?);
                for version in &reply.versions {
                    dst.write_u32(*version);
                }
                dst.write_u32(reply.result);
            }
            TicketReply::BindPrinter(reply) => {
                dst.write_u32(reply.options);
                dst.write_u32(reply.devmode_flags);
                dst.write_u32(cast_length!(Self::NAME, "NumNamespaces", reply.namespaces.len())?);
                for namespace in &reply.namespaces {
                    write_wide_string(dst, namespace, "Namespaces")?;
                }
                dst.write_u32(reply.result);
            }
            TicketReply::QueryDeviceNamespace(reply) => {
                write_nullable_wide_string(dst, reply.default_namespace.as_deref(), "DefaultNamespace")?;
                dst.write_u32(reply.result);
            }
            TicketReply::PrintTicketToDevmode(reply) => {
                write_blob(dst, &reply.devmode, "cbDevmodeOut")?;
                dst.write_u32(reply.result);
            }
            TicketReply::DevmodeToPrintTicket(reply)
            | TicketReply::PrintCapabilities(reply)
            | TicketReply::PrintCapabilitiesFromPrintTicket(reply)
            | TicketReply::ValidatePrintTicket(reply) => {
                write_nullable_blob(dst, reply.document.as_deref(), "cbXMLSize")?;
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

impl ironrdp_dvc::DvcEncode for TicketResponse {}
