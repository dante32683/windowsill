//! WPD metadata only. The caller owns the COM apartment. Keep device handles on this worker,
//! close each device before the next, and never request a transfer during discovery.
mod bulk;
use super::Visitor;
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::{HashSet, VecDeque},
    hash::{BuildHasher, RandomState},
};
use windows::{
    Win32::{
        Devices::PortableDevices::*,
        Foundation::{GENERIC_READ, PROPERTYKEY, S_FALSE},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree},
    },
    core::{HSTRING, Interface, PWSTR, w},
};

const ROOT: &str = "DEVICE"; // WPD_DEVICE_OBJECT_ID in PortableDevice.h.
// A batch keeps only a handful of driver-allocated IDs alive during property queries.
const BATCH: usize = 32;
// Local WPD interfaces, including non-USB ones. Bound allocations on a corrupt count.
pub(super) const DEVICES: usize = 64;
// Defensive limits even if a driver repeats invalid IDs or returns unusually long strings.
const MAX_UNITS: usize = 4096;
const MAX_OBJECTS: usize = 32 * 1024;
const QUEUE_BYTES: usize = 256 * 1024;

/// WPD allocates individual strings with CoTaskMemAlloc. Own the entire batch even on
/// cancellation, a short read or a failed call that filled only some of the slots.
struct Strings<const N: usize>([PWSTR; N]);

impl<const N: usize> Drop for Strings<N> {
    fn drop(&mut self) {
        for ptr in &self.0 {
            if !ptr.is_null() {
                // SAFETY: each non-null WPD output is uniquely owned by its slot.
                unsafe { CoTaskMemFree(Some(ptr.0.cast())) };
            }
        }
    }
}

impl<const N: usize> Strings<N> {
    fn get(&self, index: usize) -> Option<String> {
        let ptr = self.0.get(index)?;
        if ptr.is_null() {
            return None;
        }
        // SAFETY: WPD supplies a terminated UTF-16 string, owned until this batch drops.
        let data = unsafe { ptr.as_wide() };
        if data.is_empty() || data.len() > MAX_UNITS {
            return None;
        }
        String::from_utf16(data).ok()
    }
}

fn text(values: &IPortableDeviceValues, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: valid COM object and property key; transfer the returned allocation to Strings.
    Strings([unsafe { values.GetStringValue(key) }.ok()?]).get(0)
}

fn keys(list: &[PROPERTYKEY]) -> Result<IPortableDeviceKeyCollection> {
    // SAFETY: COM initialized on the worker; Add copies each live key.
    unsafe {
        let set: IPortableDeviceKeyCollection =
            CoCreateInstance(&PortableDeviceKeyCollection, None, CLSCTX_INPROC_SERVER)?;
        for key in list {
            set.Add(key)?;
        }
        Ok(set)
    }
}

fn object_keys() -> Result<IPortableDeviceKeyCollection> {
    keys(&[
        WPD_OBJECT_ID,
        WPD_OBJECT_CONTENT_TYPE,
        WPD_FUNCTIONAL_OBJECT_CATEGORY,
        WPD_OBJECT_ISSYSTEM,
        WPD_OBJECT_ISHIDDEN,
        WPD_OBJECT_ORIGINAL_FILE_NAME,
        WPD_OBJECT_NAME,
        WPD_STORAGE_DESCRIPTION,
        WPD_OBJECT_SIZE,
    ])
}

// Limit opens to actual USB interfaces or their WPD bus-enumerator children. In particular,
// don't connect to network devices just to ask their transport, or scan USBSTOR volumes twice.
fn usb_interface(id: &str) -> bool {
    if id.contains('\0') || id.len() > MAX_UNITS {
        return false;
    }
    let id = id.to_ascii_lowercase();
    let Some(path) = id.strip_prefix(r"\\?\") else {
        return false;
    };
    let path = path.strip_prefix("swd#wpdbusenum#").unwrap_or(path);
    let path = path.strip_prefix("_??_").unwrap_or(path);
    path.starts_with("usb#vid_")
}

fn describe(device: &IPortableDevice) -> Result<String> {
    let wanted = keys(&[
        WPD_DEVICE_TRANSPORT,
        WPD_DEVICE_PROTOCOL,
        WPD_DEVICE_FRIENDLY_NAME,
    ])?;
    // SAFETY: read-only property lookup using WPD's device root.
    let values = unsafe {
        device
            .Content()?
            .Properties()?
            .GetValues(WPD_DEVICE_OBJECT_ID, &wanted)?
    };
    // SAFETY: transport is an optional DWORD. A USB PnP ID is required independently.
    let transport = unsafe { values.GetUnsignedIntegerValue(&WPD_DEVICE_TRANSPORT) }
        .unwrap_or(WPD_DEVICE_TRANSPORT_UNSPECIFIED.0 as u32);
    ensure!(
        transport == WPD_DEVICE_TRANSPORT_USB.0 as u32
            || transport == WPD_DEVICE_TRANSPORT_UNSPECIFIED.0 as u32,
        "Expected a USB device"
    );
    if let Some(protocol) = text(&values, &WPD_DEVICE_PROTOCOL) {
        let protocol = protocol.to_ascii_lowercase();
        ensure!(
            !protocol.contains("msc") && !protocol.contains("mass storage"),
            "Drive-letter storage is handled separately"
        );
    }
    Ok(text(&values, &WPD_DEVICE_FRIENDLY_NAME).unwrap_or_else(|| "Portable device".into()))
}

fn open_usb(id: &str) -> Result<(IPortableDevice, String)> {
    ensure!(usb_interface(id), "Expected a USB interface");
    // SAFETY: COM is initialized; all parameters live through Open. No write access or fallback.
    let device = unsafe {
        let client: IPortableDeviceValues =
            CoCreateInstance(&PortableDeviceValues, None, CLSCTX_INPROC_SERVER)?;
        client.SetStringValue(&WPD_CLIENT_NAME, w!("Scout"))?;
        client.SetUnsignedIntegerValue(&WPD_CLIENT_DESIRED_ACCESS, GENERIC_READ.0)?;
        let device: IPortableDevice =
            CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER)?;
        device.Open(&HSTRING::from(id), &client)?;
        device
    };
    match describe(&device) {
        Ok(name) => Ok((device, name)),
        Err(error) => {
            close(&device);
            Err(error)
        }
    }
}

fn close(device: &IPortableDevice) {
    // SAFETY: this worker opened the session and is finished with all its child interfaces.
    let _ = unsafe { device.Close() };
}

struct Metadata {
    name: String,
    folder: bool,
    size: Option<u64>,
    storage: bool,
}

fn read(
    props: &IPortableDeviceProperties,
    wanted: &IPortableDeviceKeyCollection,
    id: &str,
) -> Result<Option<Metadata>> {
    // SAFETY: worker-owned read-only properties, NUL-terminated ID and live key collection.
    let values = unsafe { props.GetValues(&HSTRING::from(id), wanted)? };
    decode(&values)
}

fn decode(values: &IPortableDeviceValues) -> Result<Option<Metadata>> {
    // SAFETY: typed property getters on this object's live value bag. Optional flags can be absent.
    let (kind, storage, size) = unsafe {
        for key in [WPD_OBJECT_ISHIDDEN, WPD_OBJECT_ISSYSTEM] {
            if values.GetBoolValue(&key).is_ok_and(|v| v.as_bool()) {
                return Ok(None);
            }
        }
        let kind = values.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE)?;
        let storage = kind == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT
            && values.GetGuidValue(&WPD_FUNCTIONAL_OBJECT_CATEGORY)?
                == WPD_FUNCTIONAL_CATEGORY_STORAGE;
        if kind == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT && !storage {
            return Ok(None);
        }
        let size = values.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE).ok();
        (kind, storage, size)
    };
    let name = text(values, &WPD_OBJECT_ORIGINAL_FILE_NAME)
        .or_else(|| text(values, &WPD_OBJECT_NAME))
        .or_else(|| {
            storage
                .then(|| text(values, &WPD_STORAGE_DESCRIPTION))
                .flatten()
        })
        .ok_or_else(|| anyhow!("Missing portable item name"))?;
    let folder = storage || kind == WPD_CONTENT_TYPE_FOLDER;
    Ok(Some(Metadata {
        name,
        folder,
        storage,
        size: if folder { None } else { size },
    }))
}

// WPD IDs are opaque. Recognize Android's layout from the enumerated storage
// root so a nested folder like Documents/Android/data stays searchable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Location {
    Storage,
    Android,
    Other,
}

impl Location {
    fn child(self, item: &Metadata) -> Option<Self> {
        if item.storage {
            return Some(Self::Storage);
        }
        if item.folder {
            if self == Self::Storage && item.name.eq_ignore_ascii_case("Android") {
                return Some(Self::Android);
            }
            if self == Self::Android
                && (item.name.eq_ignore_ascii_case("data") || item.name.eq_ignore_ascii_case("obb"))
            {
                return None;
            }
        }
        Some(Self::Other)
    }
}

fn walk(device: &IPortableDevice, visitor: &mut impl Visitor) -> Result<bool> {
    let wanted = object_keys()?;
    // SAFETY: both interfaces remain on the opening worker and drop before Close.
    let (content, props) = unsafe {
        let content = device.Content()?;
        let props = content.Properties()?;
        (content, props)
    };
    let mut bulk = props.cast::<IPortableDevicePropertiesBulk>().ok();
    let mut queue = VecDeque::from([(ROOT.to_owned(), Location::Other)]);
    let mut remaining = QUEUE_BYTES;
    // Opaque IDs can be long. Retain only salted fingerprints to reject cycles and duplicates.
    let hashes = RandomState::new();
    let mut seen = HashSet::from([hashes.hash_one(ROOT)]);
    let mut attempts = 0;
    let mut found_storage = false;
    while let Some((parent, location)) = queue.pop_front() {
        if visitor.stopped() {
            return Ok(false);
        }
        // SAFETY: a live content interface and terminated parent ID. No filter, streams or writes.
        let Ok(children) = (unsafe { content.EnumObjects(0, &HSTRING::from(&parent), None) })
        else {
            visitor.partial();
            continue;
        };
        loop {
            if visitor.stopped() {
                return Ok(false);
            }
            let mut batch = Strings([PWSTR::null(); BATCH]);
            let mut fetched = 0;
            // SAFETY: Next receives the size of the output slice and a live count pointer.
            let result = unsafe { children.Next(&mut batch.0, &mut fetched) };
            if result.is_err() || fetched as usize > BATCH {
                visitor.partial();
                break;
            }
            if fetched == 0 {
                break;
            }
            let allowed = (MAX_OBJECTS - attempts).min(fetched as usize);
            let mut ids = Vec::with_capacity(fetched as usize);
            for i in 0..allowed {
                if visitor.stopped() {
                    return Ok(false);
                }
                attempts += 1;
                let Some(id) = batch.get(i) else {
                    visitor.partial();
                    continue;
                };
                if !seen.insert(hashes.hash_one(&id)) {
                    visitor.partial();
                    continue;
                }
                ids.push(id);
            }
            let mut results = bulk::fetch(&mut bulk, &wanted, &ids, || visitor.stopped());
            for id in ids {
                if visitor.stopped() {
                    return Ok(false);
                }
                let item = match results
                    .remove(&id)
                    .map_or_else(|| read(&props, &wanted, &id), Ok)
                {
                    Ok(Some(item)) => item,
                    Ok(None) => continue,
                    Err(_) => {
                        visitor.partial();
                        continue;
                    }
                };
                if parent == ROOT && !item.storage {
                    continue;
                }
                let Some(child) = location.child(&item) else {
                    continue;
                };
                // EnumObjects enumerates direct children. Some iPhone drivers
                // return a different WPD_OBJECT_PARENT_ID for every album.
                // Keep the enumerated edge and never follow a reported parent.
                found_storage |= item.storage;
                if !visitor.item(&id, &parent, &item.name, item.folder, item.size) {
                    return Ok(false);
                }
                if item.folder {
                    let cost = id.capacity() + size_of::<(String, Location)>();
                    if cost <= remaining {
                        remaining -= cost;
                        queue.push_back((id, child));
                    } else {
                        visitor.partial();
                    }
                }
            }
            if allowed < fetched as usize {
                visitor.partial();
                return Ok(true);
            }
            // A short final response can still contain IDs, all of which were handled above.
            if result == S_FALSE {
                break;
            }
        }
    }
    if !found_storage {
        visitor.partial();
    }
    Ok(true)
}

/// Only compare the USB interfaces Scout would actually open. Windows can send
/// the same notification for a monitor, a drive letter or a phone.
#[derive(Default)]
pub(super) struct Sources {
    pub(super) ids: Vec<String>,
    pub(super) partial: bool,
}

pub(super) fn sources() -> Result<Sources> {
    // SAFETY: a fresh manager snapshots connected public WPD interfaces on the caller's MTA.
    let manager: IPortableDeviceManager =
        unsafe { CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER) }
            .map_err(|_| anyhow!("Windows Portable Devices unavailable"))?;
    let mut ids = Strings([PWSTR::null(); DEVICES]);
    let mut count = DEVICES as u32;
    // SAFETY: count is the actual array capacity. Strings owns even partial outputs.
    unsafe { manager.GetDevices(ids.0.as_mut_ptr(), &mut count) }
        .map_err(|_| anyhow!("Couldn't list portable devices"))?;
    let mut sources = Sources {
        ids: Vec::new(),
        partial: count as usize > DEVICES,
    };
    for i in 0..DEVICES.min(count as usize) {
        match ids.get(i) {
            None => sources.partial = true,
            Some(id)
                if usb_interface(&id)
                    && !sources.ids.iter().any(|a| a.eq_ignore_ascii_case(&id)) =>
            {
                sources.ids.push(id);
            }
            _ => {}
        }
    }
    Ok(sources)
}

impl Sources {
    pub(super) fn same_devices(&self, other: &Self) -> bool {
        self.ids.len() == other.ids.len()
            && self
                .ids
                .iter()
                .all(|a| other.ids.iter().any(|b| a.eq_ignore_ascii_case(b)))
    }

    pub(super) fn scan(&self, visitor: &mut impl Visitor) {
        if self.partial {
            visitor.partial();
        }
        for id in &self.ids {
            if visitor.stopped() || !scan_one(id, visitor) {
                break;
            }
        }
    }
}

pub(super) fn scan_one(id: &str, visitor: &mut impl Visitor) -> bool {
    let Ok((device, name)) = open_usb(id) else {
        visitor.partial();
        return true;
    };
    let result = if visitor.device(id, &name) {
        walk(&device, visitor)
    } else {
        Ok(false)
    };
    close(&device);
    result.unwrap_or_else(|_| {
        visitor.partial();
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_only_android_app_folders_at_the_storage_root() {
        let folder = |name: &str| Metadata {
            name: name.into(),
            folder: true,
            storage: false,
            size: None,
        };
        let storage = Location::Other
            .child(&Metadata {
                storage: true,
                ..folder("SD card")
            })
            .unwrap();
        let android = storage.child(&folder("Android")).unwrap();
        for name in ["data", "obb", "DATA", "Obb"] {
            assert_eq!(android.child(&folder(name)), None);
            assert!(storage.child(&folder(name)).is_some());
        }
        for name in ["media", "database", "obb-backup"] {
            assert_eq!(android.child(&folder(name)), Some(Location::Other));
        }
        assert!(
            android
                .child(&Metadata {
                    folder: false,
                    ..folder("data")
                })
                .is_some()
        );
        let docs = storage.child(&folder("Documents")).unwrap();
        let nested = docs.child(&folder("Android")).unwrap();
        assert!(nested.child(&folder("data")).is_some());
    }

    #[test]
    fn only_usb_portable_interfaces_are_opened() {
        assert!(usb_interface(r"\\?\USB#VID_1234&PID_5678#camera"));
        assert!(usb_interface(r"\\?\SWD#WPDBUSENUM#_??_USB#VID_1234#phone"));
        for alias in [
            r"\\?\USBSTOR#DISK#drive",
            r"\\?\SWD#WPDBUSENUM#_??_USBSTOR#drive",
            r"\\?\SWD#WPDBUSENUM#{volume}",
            r"\\?\BTHENUM#device",
            r"\\server\share\usb#vid_1234",
            "F:",
        ] {
            assert!(!usb_interface(alias));
        }
    }
}
