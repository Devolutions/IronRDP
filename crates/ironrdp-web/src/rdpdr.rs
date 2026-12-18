//! The RDPDR backend of the browser client: printers ([`crate::printer`]) and
//! drives ([`crate::drive`]) behind one [`RdpdrBackend`], since a channel has
//! only one.

use ironrdp::rdpdr::backend::RdpdrBackend;
use ironrdp::rdpdr::pdu::efs::{
    DeviceControlRequest, DeviceIoRequest, PrinterIoRequest, ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp::rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_core::impl_as_any;
use ironrdp_pdu::{PduResult, pdu_other_err};
use ironrdp_svc::SvcMessage;
use tracing::warn;

use crate::drive::WasmDriveBackend;
use crate::printer::WasmPrinterBackend;

#[derive(Debug)]
pub(crate) struct WasmRdpdrBackend {
    printer: Option<WasmPrinterBackend>,
    /// The device IDs of the printers, fixed at connect.
    /// Every other device is a drive, including one the session removed before the server answered its announcement.
    printer_ids: Vec<u32>,
    drive: Option<WasmDriveBackend>,
}

impl_as_any!(WasmRdpdrBackend);

impl WasmRdpdrBackend {
    pub(crate) fn new(
        printer: Option<WasmPrinterBackend>,
        printer_ids: Vec<u32>,
        drive: Option<WasmDriveBackend>,
    ) -> Self {
        Self {
            printer,
            printer_ids,
            drive,
        }
    }

    #[cfg(test)]
    pub(crate) fn printer(&self) -> Option<&WasmPrinterBackend> {
        self.printer.as_ref()
    }

    pub(crate) fn drive_mut(&mut self) -> Option<&mut WasmDriveBackend> {
        self.drive.as_mut()
    }

    fn drive_or_err(&mut self) -> PduResult<&mut WasmDriveBackend> {
        self.drive
            .as_mut()
            .ok_or_else(|| pdu_other_err!("drive redirection requires a drive_request_callback"))
    }
}

impl RdpdrBackend for WasmRdpdrBackend {
    fn reset(&mut self) -> PduResult<()> {
        if let Some(printer) = &mut self.printer {
            printer.reset()?;
        }
        if let Some(drive) = &mut self.drive {
            drive.reset();
        }
        Ok(())
    }

    fn restore_drive(&mut self, _device_id: u32) -> PduResult<()> {
        // Drives are stateless between channel lifetimes: `reset` closed every handle.
        Ok(())
    }

    /// The session serves a drive from the drive backend before the channel announces it
    /// ([3.2.5.1.9] Sending a Client Device List Announce Request Message), so activating it only
    /// checks that the backend has it.
    ///
    /// [3.2.5.1.9]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/a0e76ffb-8b85-49ff-955c-d78a767b25c2
    fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
        if self.drive_or_err()?.has_drive(device_id) {
            Ok(())
        } else {
            Err(pdu_other_err!("drive was not added to the browser drive backend"))
        }
    }

    /// Releases the drive before the channel sends its removal
    /// ([3.2.5.2.2] Sending a Client Drive Device List Remove Message).
    ///
    /// [3.2.5.2.2]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpefs/ba83d0a6-5274-4489-94eb-c47a2e075d70
    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        self.drive_or_err()?.release(device_id)
    }

    fn handle_server_device_announce_response(&mut self, pdu: ServerDeviceAnnounceResponse) -> PduResult<()> {
        let is_printer = self.printer_ids.contains(&pdu.device_id);
        if let Some(drive) = self.drive.as_mut().filter(|_| !is_printer) {
            drive.announced(pdu.device_id, pdu.result_code);
            return Ok(());
        }
        match &mut self.printer {
            Some(printer) => printer.handle_server_device_announce_response(pdu),
            None => Ok(()),
        }
    }

    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        warn!("Smartcard IOCTL reached the browser RDPDR backend; ignoring");
        Ok(Vec::new())
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        match &mut self.drive {
            Some(drive) => drive.handle(req),
            None => {
                warn!("Drive IRP without redirected drives; ignoring");
                Ok(Vec::new())
            }
        }
    }

    fn queue_drive_rejection(&mut self, device_id: u32, message: SvcMessage) -> Vec<SvcMessage> {
        match &mut self.drive {
            Some(drive) => drive.queue_rejection(device_id, message),
            None => vec![message],
        }
    }

    fn queue_rejected_drive_removal(&mut self, device_id: u32, message: SvcMessage) -> Vec<SvcMessage> {
        match &mut self.drive {
            Some(drive) => drive.queue_removal(device_id, message),
            None => vec![message],
        }
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        match &mut self.printer {
            Some(printer) => printer.handle_printer_io_request(req),
            None => {
                warn!("Printer IRP without redirected printers; ignoring");
                Ok(Vec::new())
            }
        }
    }

    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        match &mut self.printer {
            Some(printer) => printer.reject_printer_write(req),
            None => Err(ironrdp_pdu::pdu_other_err!("printer write without redirected printers")),
        }
    }
}
