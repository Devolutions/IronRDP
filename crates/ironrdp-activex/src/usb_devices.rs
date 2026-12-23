use ironrdp_rdpeusb_native::{LocalUsbDevice, UsbDeviceMatch, UsbRedirectionConfig};

use super::*;
use crate::mstsc::{
    IMsRdpDevice, IMsRdpDevice_Impl, IMsRdpDeviceCollectionV2, IMsRdpDeviceCollectionV2_Impl, IMsRdpDeviceV2,
    IMsRdpDeviceV2_Impl,
};

/// Standard Windows USB device setup class GUID (`GUID_DEVCLASS_USB`).
const GUID_DEVCLASS_USB: &str = "{36fc9e60-c465-11cf-8056-444553540000}";

#[derive(Default)]
pub(super) struct UsbCatalog {
    initialized: bool,
    entries: Vec<Rc<UsbEntry>>,
    known: BTreeMap<String, Rc<UsbEntry>>,
}

struct UsbEntry {
    instance_id: String,
    device: RefCell<LocalUsbDevice>,
    selected: Cell<bool>,
    present: Cell<bool>,
}

impl UsbCatalog {
    fn ensure_initialized(&mut self) -> Result<()> {
        if !self.initialized {
            self.rescan(false)?;
        }
        Ok(())
    }

    fn rescan(&mut self, select_new: bool) -> Result<()> {
        let devices = ironrdp_rdpeusb_native::local_devices()
            .map_err(|error| Error::new(E_FAIL, format!("USB device enumeration failed: {error}")))?;
        self.replace(devices, select_new)
    }

    fn replace(&mut self, devices: Vec<LocalUsbDevice>, select_new: bool) -> Result<()> {
        if devices.iter().any(|device| {
            device
                .identity
                .instance_id
                .as_deref()
                .is_none_or(|id| id.is_empty() || id.contains('\0'))
        }) {
            return Err(Error::new(E_FAIL, "USB device has no usable instance ID"));
        }
        for entry in self.known.values() {
            entry.present.set(false);
        }
        self.entries.clear();
        let defaults = UsbRedirectionConfig {
            all: true,
            ..UsbRedirectionConfig::default()
        };
        for device in devices {
            let instance_id = device
                .identity
                .instance_id
                .clone()
                .expect("USB instance IDs were validated");
            let key = instance_id.to_ascii_uppercase();
            let selected = select_new && defaults.redirect_at_connect(&device.identity);
            let entry = self.known.entry(key).or_insert_with(|| {
                Rc::new(UsbEntry {
                    instance_id,
                    device: RefCell::new(device.clone()),
                    selected: Cell::new(selected),
                    present: Cell::new(false),
                })
            });
            *entry.device.borrow_mut() = device;
            if !entry.present.replace(true) {
                self.entries.push(Rc::clone(entry));
            }
        }
        self.entries.sort_unstable_by(|a, b| {
            a.instance_id
                .to_ascii_uppercase()
                .cmp(&b.instance_id.to_ascii_uppercase())
        });
        self.initialized = true;
        Ok(())
    }

    pub(super) fn configuration(&self) -> Option<UsbRedirectionConfig> {
        let devices = self
            .entries
            .iter()
            .filter(|entry| entry.selected.get())
            .map(|entry| UsbDeviceMatch::InstanceId(entry.instance_id.clone()))
            .collect::<Vec<_>>();
        (!devices.is_empty()).then_some(UsbRedirectionConfig {
            devices,
            ..UsbRedirectionConfig::default()
        })
    }
}

pub(super) unsafe extern "system" fn advanced_put_redirect_devices(this: *mut c_void, value: i16) -> HRESULT {
    let enabled = match normalize_variant_bool(value) {
        Ok(value) => value == VARIANT_TRUE.0,
        Err(error) => return error.code(),
    };
    let object = unsafe { &*this.cast::<AdvancedSettingsObject>() };
    let mut settings = object.settings.borrow_mut();
    if settings.connection_settings_sealed {
        return E_FAIL;
    }
    {
        let mut catalog = settings.usb_catalog.borrow_mut();
        if enabled && let Err(error) = catalog.rescan(false) {
            return error.code();
        }
        let defaults = UsbRedirectionConfig {
            all: true,
            ..UsbRedirectionConfig::default()
        };
        for entry in catalog.known.values() {
            entry
                .selected
                .set(enabled && entry.present.get() && defaults.redirect_at_connect(&entry.device.borrow().identity));
        }
    }
    settings.redirect_devices = enabled;
    S_OK
}

pub(super) unsafe extern "system" fn advanced_get_redirect_devices(this: *mut c_void, value: *mut i16) -> HRESULT {
    let object = unsafe { &*this.cast::<AdvancedSettingsObject>() };
    write_out(
        value,
        if object.settings.borrow().redirect_devices {
            VARIANT_TRUE.0
        } else {
            VARIANT_FALSE.0
        },
    )
    .map_or_else(|error| error.code(), |_| S_OK)
}

#[implement(IMsRdpDevice, IMsRdpDeviceV2)]
struct Device {
    _lifetime: ServerObjectLifetime,
    entry: Rc<UsbEntry>,
    settings: Rc<RefCell<CompatibilitySettings>>,
    state: Rc<Cell<ConnectionState>>,
}

impl IMsRdpDevice_Impl for Device_Impl {
    unsafe fn get_DeviceInstanceId(&self, id: BstrOut) -> Result<()> {
        write_bstr(id, &self.entry.instance_id)
    }

    unsafe fn get_FriendlyName(&self, name: BstrOut) -> Result<()> {
        write_out(name, ptr::null())?;
        let device = self.entry.device.borrow();
        let name_value = device.product.as_deref().filter(|name| !name.is_empty());
        match name_value {
            Some(value) => write_bstr(name, value),
            None => Err(Error::from_hresult(E_NOTIMPL)),
        }
    }

    unsafe fn get_DeviceDescription(&self, description: BstrOut) -> Result<()> {
        unsafe { self.get_FriendlyName(description) }
    }

    unsafe fn put_RedirectionState(&self, state: i16) -> Result<()> {
        let selected = normalize_variant_bool(state)? == VARIANT_TRUE.0;
        if self.state.get() != ConnectionState::Disconnected || self.settings.borrow().connection_settings_sealed {
            return Err(Error::from_hresult(E_NOTIMPL));
        }
        if !self.entry.present.get() {
            return Err(Error::from_hresult(E_FAIL));
        }
        if selected
            && !(UsbRedirectionConfig {
                devices: vec![UsbDeviceMatch::InstanceId(self.entry.instance_id.clone())],
                ..UsbRedirectionConfig::default()
            })
            .redirect_at_connect(&self.entry.device.borrow().identity)
        {
            return Err(Error::from_hresult(E_NOTIMPL));
        }
        self.entry.selected.set(selected);
        Ok(())
    }

    unsafe fn get_RedirectionState(&self, state: *mut i16) -> Result<()> {
        write_out(
            state,
            if self.entry.selected.get() {
                VARIANT_TRUE.0
            } else {
                VARIANT_FALSE.0
            },
        )
    }
}

impl IMsRdpDeviceV2_Impl for Device_Impl {
    unsafe fn get_DeviceText(&self, text: BstrOut) -> Result<()> {
        let device = self.entry.device.borrow();
        let label = device
            .product
            .as_deref()
            .filter(|name| !name.is_empty())
            .or_else(|| device.manufacturer.as_deref().filter(|name| !name.is_empty()))
            .unwrap_or(&self.entry.instance_id);
        write_bstr(text, label)
    }

    unsafe fn get_IsUSBDevice(&self, is_usb: *mut i16) -> Result<()> {
        write_out(is_usb, VARIANT_TRUE.0)
    }

    unsafe fn get_IsCompositeDevice(&self, is_composite: *mut i16) -> Result<()> {
        let composite = self.entry.device.borrow().identity.interface_classes.len() > 1;
        write_out(is_composite, if composite { VARIANT_TRUE.0 } else { VARIANT_FALSE.0 })
    }

    unsafe fn get_DriveLetterBitmap(&self, bitmap: *mut u32) -> Result<()> {
        write_out(bitmap, 0)
    }

    unsafe fn get_CmDeviceInstance(&self, instance: *mut u32) -> Result<()> {
        write_out(instance, 0)
    }

    unsafe fn get_IsOptionalDevice(&self, is_optional: *mut i16) -> Result<()> {
        write_out(is_optional, VARIANT_FALSE.0)
    }

    unsafe fn get_CmClassGuid(&self, class_guid: BstrOut) -> Result<()> {
        write_bstr(class_guid, GUID_DEVCLASS_USB)
    }
}

#[implement(IMsRdpDeviceCollection, IMsRdpDeviceCollectionV2)]
pub(super) struct DeviceCollection {
    _lifetime: ServerObjectLifetime,
    settings: Rc<RefCell<CompatibilitySettings>>,
    state: Rc<Cell<ConnectionState>>,
}

impl DeviceCollection {
    pub(super) fn new(settings: Rc<RefCell<CompatibilitySettings>>, state: Rc<Cell<ConnectionState>>) -> Self {
        Self {
            _lifetime: ServerObjectLifetime::new(),
            settings,
            state,
        }
    }

    fn device(&self, entry: Rc<UsbEntry>) -> IMsRdpDevice {
        Device {
            _lifetime: ServerObjectLifetime::new(),
            entry,
            settings: Rc::clone(&self.settings),
            state: Rc::clone(&self.state),
        }
        .into()
    }
}

impl IMsRdpDeviceCollection_Impl for DeviceCollection_Impl {
    unsafe fn RescanDevices(&self, dynamic_redirection: i16) -> Result<()> {
        let select_new = normalize_variant_bool(dynamic_redirection)? == VARIANT_TRUE.0;
        if self.state.get() != ConnectionState::Disconnected || self.settings.borrow().connection_settings_sealed {
            return Err(Error::from_hresult(E_NOTIMPL));
        }
        self.settings.borrow().usb_catalog.borrow_mut().rescan(select_new)
    }

    unsafe fn get_DeviceByIndex(&self, index: u32, device: InterfaceOut) -> Result<()> {
        write_out(device, ptr::null_mut())?;
        let settings = self.settings.borrow();
        let mut catalog = settings.usb_catalog.borrow_mut();
        catalog.ensure_initialized()?;
        let entry = catalog
            .entries
            .get(usize::try_from(index).map_err(|_| Error::from_hresult(E_INVALIDARG))?)
            .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        write_out(device, self.device(Rc::clone(entry)).into_raw())
    }

    unsafe fn get_DeviceById(&self, instance_id: Bstr, device: InterfaceOut) -> Result<()> {
        write_out(device, ptr::null_mut())?;
        let instance_id = string_from_bstr(instance_id)?;
        if instance_id.is_empty() || instance_id.contains('\0') {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        let settings = self.settings.borrow();
        let mut catalog = settings.usb_catalog.borrow_mut();
        catalog.ensure_initialized()?;
        let entry = catalog
            .known
            .get(&instance_id.to_ascii_uppercase())
            .filter(|entry| entry.present.get())
            .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        write_out(device, self.device(Rc::clone(entry)).into_raw())
    }

    unsafe fn get_DeviceCount(&self, count: *mut u32) -> Result<()> {
        write_out(count, 0)?;
        let settings = self.settings.borrow();
        let mut catalog = settings.usb_catalog.borrow_mut();
        catalog.ensure_initialized()?;
        write_out(
            count,
            u32::try_from(catalog.entries.len()).map_err(|_| Error::from_hresult(E_FAIL))?,
        )
    }
}

impl IMsRdpDeviceCollectionV2_Impl for DeviceCollection_Impl {
    unsafe fn AddDeviceByInstanceId(&self, device_type: i32, instance_id: Bstr) -> Result<()> {
        if device_type != 0 {
            return Err(Error::from_hresult(E_NOTIMPL));
        }
        if self.state.get() != ConnectionState::Disconnected || self.settings.borrow().connection_settings_sealed {
            return Err(Error::from_hresult(E_NOTIMPL));
        }
        let instance_id = string_from_bstr(instance_id)?;
        if instance_id.is_empty() || instance_id.contains('\0') {
            return Err(Error::from_hresult(E_INVALIDARG));
        }
        let settings = self.settings.borrow();
        let mut catalog = settings.usb_catalog.borrow_mut();
        catalog.ensure_initialized()?;
        let entry = catalog
            .known
            .get(&instance_id.to_ascii_uppercase())
            .filter(|entry| entry.present.get())
            .ok_or_else(|| Error::from_hresult(E_INVALIDARG))?;
        if !(UsbRedirectionConfig {
            devices: vec![UsbDeviceMatch::InstanceId(entry.instance_id.clone())],
            ..UsbRedirectionConfig::default()
        })
        .redirect_at_connect(&entry.device.borrow().identity)
        {
            return Err(Error::from_hresult(E_NOTIMPL));
        }
        entry.selected.set(true);
        Ok(())
    }

    unsafe fn RedirectNow(&self, device_type: i32) -> Result<()> {
        if device_type != 0 || self.state.get() != ConnectionState::Disconnected {
            return Err(Error::from_hresult(E_NOTIMPL));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_rdpeusb_native::UsbDeviceIdentity;

    use super::*;

    fn local_device(instance: &str, class: u8) -> LocalUsbDevice {
        LocalUsbDevice {
            identity: UsbDeviceIdentity {
                vendor_id: 0x1234,
                product_id: 0x5678,
                bus_number: 1,
                address: 2,
                device_class: class,
                interface_classes: vec![class],
                instance_id: Some(instance.to_owned()),
            },
            manufacturer: Some("Test manufacturer".to_owned()),
            product: Some("Test USB peripheral".to_owned()),
            driver: Some("WinUSB".to_owned()),
        }
    }

    fn collection(
        devices: Vec<LocalUsbDevice>,
    ) -> (
        IMsRdpDeviceCollection,
        Rc<RefCell<CompatibilitySettings>>,
        Rc<Cell<ConnectionState>>,
    ) {
        let settings = Rc::new(RefCell::new(CompatibilitySettings::default()));
        settings
            .borrow()
            .usb_catalog
            .borrow_mut()
            .replace(devices, false)
            .expect("valid test catalog");
        let state = Rc::new(Cell::new(ConnectionState::Disconnected));
        (
            DeviceCollection::new(Rc::clone(&settings), Rc::clone(&state)).into(),
            settings,
            state,
        )
    }

    fn by_index(collection: &IMsRdpDeviceCollection, index: u32) -> IMsRdpDevice {
        let mut device = ptr::null_mut();
        unsafe { collection.get_DeviceByIndex(index, &mut device) }.expect("existing USB device");
        unsafe { IMsRdpDevice::from_raw(device) }
    }

    // oracle: spec MSTSCLib IMsRdpDeviceCollection and IMsRdpDevice properties.
    #[test]
    fn usb_collection_exposes_real_metadata_and_case_insensitive_instance_lookup() {
        let (collection, _, _) = collection(vec![local_device(r"USB\VID_1234&PID_5678\SERIAL", 0xff)]);
        let mut count = 0;
        unsafe { collection.get_DeviceCount(&mut count) }.expect("USB count");
        assert_eq!(count, 1);
        let device = by_index(&collection, 0);
        let mut id = ptr::null();
        let mut name = ptr::null();
        let mut description = ptr::null();
        unsafe {
            device.get_DeviceInstanceId(&mut id).expect("instance ID");
            device.get_FriendlyName(&mut name).expect("friendly name");
            device
                .get_DeviceDescription(&mut description)
                .expect("device description");
        }
        assert_eq!(
            String::try_from(&unsafe { BSTR::from_raw(id) }).expect("UTF-16 ID"),
            r"USB\VID_1234&PID_5678\SERIAL"
        );
        assert_eq!(
            String::try_from(&unsafe { BSTR::from_raw(name) }).expect("UTF-16 name"),
            "Test USB peripheral"
        );
        assert_eq!(
            String::try_from(&unsafe { BSTR::from_raw(description) }).expect("UTF-16 description"),
            "Test USB peripheral"
        );
        let lowercase = BSTR::from(r"usb\vid_1234&pid_5678\serial");
        let mut found = ptr::null_mut();
        unsafe { collection.get_DeviceById(lowercase.as_ptr(), &mut found) }.expect("case insensitive ID");
        drop(unsafe { IMsRdpDevice::from_raw(found) });
        assert_eq!(
            unsafe { collection.get_DeviceByIndex(1, &mut found) }
                .expect_err("out of range")
                .code(),
            E_INVALIDARG
        );
        assert!(found.is_null());
        assert_eq!(
            unsafe { collection.get_DeviceCount(ptr::null_mut()) }
                .expect_err("null output")
                .code(),
            E_POINTER
        );
    }

    // oracle: spec MSTSCLib IMsRdpDevice RedirectionState selects the device identified by DeviceInstanceId.
    #[test]
    fn usb_selection_reaches_native_config_without_enabling_unselected_or_hotplugged_devices() {
        let id = r"USB\VID_1234&PID_5678\SERIAL";
        let (collection, settings, state) = collection(vec![local_device(id, 0xff)]);
        let device = by_index(&collection, 0);
        assert!(settings.borrow().usb_catalog.borrow().configuration().is_none());
        unsafe { device.put_RedirectionState(VARIANT_TRUE.0) }.expect("preconnect selection");
        let config = settings
            .borrow()
            .usb_catalog
            .borrow()
            .configuration()
            .expect("selected config");
        assert_eq!(config.devices, vec![UsbDeviceMatch::InstanceId(id.to_owned())]);
        assert!(!config.all);
        assert!(!config.auto);
        assert_eq!(
            unsafe { device.put_RedirectionState(1) }
                .expect_err("invalid VARIANT_BOOL")
                .code(),
            E_INVALIDARG
        );
        state.set(ConnectionState::Connected);
        assert_eq!(
            unsafe { device.put_RedirectionState(VARIANT_FALSE.0) }
                .expect_err("live device mutation is unsupported")
                .code(),
            E_NOTIMPL
        );
        assert_eq!(
            unsafe { collection.RescanDevices(VARIANT_TRUE.0) }
                .expect_err("live rescan must not imply hotplug support")
                .code(),
            E_NOTIMPL
        );
        let mut selected = VARIANT_FALSE.0;
        unsafe { device.get_RedirectionState(&mut selected) }.expect("selection remains unchanged");
        assert_eq!(selected, VARIANT_TRUE.0);
    }

    // oracle: spec MSTSCLib IMsRdpDeviceCollection DeviceById resolves a device instance ID.
    #[test]
    fn usb_rescan_preserves_handles_and_selections_but_rejects_disappeared_device_mutation() {
        let id = r"USB\VID_1234&PID_5678\SERIAL";
        let (collection, settings, _) = collection(vec![local_device(id, 0xff)]);
        let device = by_index(&collection, 0);
        unsafe { device.put_RedirectionState(VARIANT_TRUE.0) }.expect("select device");
        let catalog = Rc::clone(&settings.borrow().usb_catalog);
        catalog
            .borrow_mut()
            .replace(vec![local_device(&id.to_ascii_lowercase(), 0xff)], false)
            .expect("rescan same device");
        let mut selected = VARIANT_FALSE.0;
        unsafe { by_index(&collection, 0).get_RedirectionState(&mut selected) }.expect("retained selection");
        assert_eq!(selected, VARIANT_TRUE.0);
        catalog.borrow_mut().replace(Vec::new(), false).expect("empty USB bus");
        assert_eq!(
            unsafe { device.put_RedirectionState(VARIANT_TRUE.0) }
                .expect_err("removed hardware cannot be selected")
                .code(),
            E_FAIL
        );
        assert!(catalog.borrow().configuration().is_none());
        let mut found = ptr::null_mut();
        assert_eq!(
            unsafe { collection.get_DeviceById(BSTR::from(id).as_ptr(), &mut found) }
                .expect_err("removed hardware is absent from lookup")
                .code(),
            E_INVALIDARG
        );
        assert!(found.is_null());
    }

    // oracle: reference FreeRDP /usb:auto keeps HID and hub devices local by default.
    #[test]
    fn usb_rescan_default_selection_keeps_input_and_hubs_local() {
        let mut catalog = UsbCatalog::default();
        catalog
            .replace(
                vec![
                    local_device(r"USB\VID_1234&PID_5678\HID", 3),
                    local_device(r"USB\VID_1234&PID_5678\HUB", 9),
                    local_device(r"USB\VID_1234&PID_5678\PERIPHERAL", 0xff),
                ],
                true,
            )
            .expect("catalog with local input");
        assert_eq!(
            catalog.configuration().expect("eligible peripheral").devices,
            vec![UsbDeviceMatch::InstanceId(
                r"USB\VID_1234&PID_5678\PERIPHERAL".to_owned()
            )]
        );
    }

    // oracle: spec MSTSCLib IMsRdpDevice exposes the enumerated device's name and instance ID.
    #[test]
    fn usb_missing_metadata_fails_without_fabricated_strings_or_replacing_the_catalog() {
        let id = r"USB\VID_1234&PID_5678\SERIAL";
        let mut unnamed = local_device(id, 0xff);
        unnamed.product = None;
        let (collection, settings, _) = collection(vec![unnamed]);
        let device = by_index(&collection, 0);
        let mut name = ptr::null();
        assert_eq!(
            unsafe { device.get_FriendlyName(&mut name) }
                .expect_err("no native product string")
                .code(),
            E_NOTIMPL
        );
        assert!(name.is_null());
        let mut invalid = local_device(id, 0xff);
        invalid.identity.instance_id = None;
        assert_eq!(
            settings
                .borrow()
                .usb_catalog
                .borrow_mut()
                .replace(vec![invalid], false)
                .expect_err("missing instance ID")
                .code(),
            E_FAIL
        );
        let mut count = 0;
        unsafe { collection.get_DeviceCount(&mut count) }.expect("previous catalog survives enumeration error");
        assert_eq!(count, 1);
    }

    // oracle: spec MSTSCLib IMsRdpClientAdvancedSettings5 RedirectDevices uses VARIANT_BOOL.
    #[test]
    fn usb_redirect_devices_toggle_disables_selection_and_rejects_sealed_or_invalid_changes() {
        let (_, settings, _) = collection(vec![local_device(r"USB\VID_1234&PID_5678\SERIAL", 0xff)]);
        settings.borrow().usb_catalog.borrow().entries[0].selected.set(true);
        settings.borrow_mut().redirect_devices = true;
        let mut object = CompatibilitySettingsObject {
            vtable: advanced_vtable(),
            references: AtomicU32::new(1),
            settings: Rc::clone(&settings),
            native_mstsc_credential_bridge: None,
            remote_program_bridge: None,
            server_object: false,
        };
        let this = (&mut object as *mut AdvancedSettingsObject).cast::<c_void>();
        let mut enabled = VARIANT_FALSE.0;
        assert_eq!(unsafe { advanced_get_redirect_devices(this, &mut enabled) }, S_OK);
        assert_eq!(enabled, VARIANT_TRUE.0);
        assert_eq!(unsafe { advanced_put_redirect_devices(this, 1) }, E_INVALIDARG);
        settings.borrow_mut().connection_settings_sealed = true;
        assert_eq!(unsafe { advanced_put_redirect_devices(this, VARIANT_FALSE.0) }, E_FAIL);
        assert!(settings.borrow().usb_catalog.borrow().configuration().is_some());
        settings.borrow_mut().connection_settings_sealed = false;
        assert_eq!(unsafe { advanced_put_redirect_devices(this, VARIANT_FALSE.0) }, S_OK);
        assert!(settings.borrow().usb_catalog.borrow().configuration().is_none());
        assert_eq!(unsafe { advanced_get_redirect_devices(this, &mut enabled) }, S_OK);
        assert_eq!(enabled, VARIANT_FALSE.0);
    }

    #[test]
    fn device_v2_and_collection_v2_match_mstscax_contract() {
        // oracle: reference mstscax.dll CMsRdpDevice / CMsRdpDeviceCollection V2 interfaces.
        let id = r"USB\VID_1234&PID_5678\COMPOSITE";
        let mut dev = local_device(id, 0xff);
        dev.identity.interface_classes = vec![0xff, 0x08];
        let (coll, settings, _state) = collection(vec![dev]);
        let coll_v2 = coll
            .cast::<IMsRdpDeviceCollectionV2>()
            .expect("IMsRdpDeviceCollectionV2");

        let bstr_id = BSTR::from(id);
        assert_eq!(
            unsafe { coll_v2.AddDeviceByInstanceId(1, bstr_id.as_ptr()) }
                .expect_err("non-zero device type")
                .code(),
            E_NOTIMPL
        );
        unsafe { coll_v2.AddDeviceByInstanceId(0, bstr_id.as_ptr()) }.expect("select USB device");
        assert!(settings.borrow().usb_catalog.borrow().configuration().is_some());
        unsafe { coll_v2.RedirectNow(0) }.expect("redirect now while disconnected");
        assert_eq!(
            unsafe { coll_v2.RedirectNow(1) }
                .expect_err("non-zero device type")
                .code(),
            E_NOTIMPL
        );

        let device = by_index(&coll, 0);
        let device_v2 = device.cast::<IMsRdpDeviceV2>().expect("IMsRdpDeviceV2");
        let (mut is_usb, mut is_composite, mut is_optional) = (0i16, 0i16, 0i16);
        let (mut bitmap, mut cm_inst) = (99u32, 99u32);
        let (mut text, mut class_guid) = (ptr::null(), ptr::null());
        unsafe {
            device_v2.get_IsUSBDevice(&mut is_usb).expect("is usb");
            device_v2
                .get_IsCompositeDevice(&mut is_composite)
                .expect("is composite");
            device_v2.get_IsOptionalDevice(&mut is_optional).expect("is optional");
            device_v2.get_DriveLetterBitmap(&mut bitmap).expect("drive bitmap");
            device_v2.get_CmDeviceInstance(&mut cm_inst).expect("cm instance");
            device_v2.get_DeviceText(&mut text).expect("device text");
            device_v2.get_CmClassGuid(&mut class_guid).expect("class guid");
        }
        assert_eq!(is_usb, VARIANT_TRUE.0);
        assert_eq!(is_composite, VARIANT_TRUE.0);
        assert_eq!(is_optional, VARIANT_FALSE.0);
        assert_eq!(bitmap, 0);
        assert_eq!(cm_inst, 0);
        assert_eq!(
            String::try_from(&unsafe { BSTR::from_raw(text) }).expect("UTF-16 text"),
            "Test USB peripheral"
        );
        assert_eq!(
            String::try_from(&unsafe { BSTR::from_raw(class_guid) }).expect("UTF-16 class GUID"),
            GUID_DEVCLASS_USB
        );
    }
}
