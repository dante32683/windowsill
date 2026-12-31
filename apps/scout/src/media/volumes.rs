//! Discover mounted removable media in the caller's session. Some USB SSDs report DRIVE_FIXED.

use std::mem::{offset_of, size_of_val};
use std::os::windows::io::{FromRawHandle, OwnedHandle};

use windows::{
    Win32::{
        Foundation::MAX_PATH,
        Storage::FileSystem::{
            BusTypeUsb, CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
            GetVolumeNameForVolumeMountPointW, OPEN_EXISTING, QueryDosDeviceW, STORAGE_BUS_TYPE,
        },
        System::{
            Diagnostics::Debug::{
                GetThreadErrorMode, SEM_FAILCRITICALERRORS, SetThreadErrorMode, THREAD_ERROR_MODE,
            },
            IO::DeviceIoControl,
            Ioctl::{
                IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR,
                STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
            },
            WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE},
        },
    },
    core::HSTRING,
};

/// A letter alone can be reused by an unrelated disk before the next search.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub(super) struct Volume {
    pub(super) letter: u8,
    pub(super) root: String,
    serial: u32,
}

pub(super) fn attached(only: Option<u8>) -> Vec<Volume> {
    // SAFETY: no arguments. A failed enumeration produces a zero mask.
    let mask = unsafe { GetLogicalDrives() };
    (b'A'..=b'Z')
        .filter(|&letter| only.is_none_or(|wanted| wanted == letter))
        .filter(|&letter| mask & (1 << (letter - b'A')) != 0)
        .filter_map(|letter| {
            let root = HSTRING::from(format!("{}:\\", char::from(letter)));
            if !disk_mapping(letter) {
                return None;
            }
            // SAFETY: root is a NUL-terminated drive root.
            let kind = unsafe { GetDriveTypeW(&root) };
            if !eligible(kind, || bus_type(letter)) {
                return None;
            }
            identity(letter, &root)
        })
        .collect()
}

/// Only check the mount and format identity. No device handle or file stays open between searches.
pub(super) fn still_attached(volume: &Volume) -> bool {
    let root = HSTRING::from(format!("{}:\\", char::from(volume.letter)));
    disk_mapping(volume.letter) && identity(volume.letter, &root).as_ref() == Some(volume)
}

fn eligible(kind: u32, bus: impl FnOnce() -> Option<STORAGE_BUS_TYPE>) -> bool {
    kind == DRIVE_REMOVABLE || (kind == DRIVE_FIXED && bus() == Some(BusTypeUsb))
}

/// Filter out network shares and SUBST folder aliases before asking the filesystem anything.
fn disk_mapping(letter: u8) -> bool {
    let name = HSTRING::from(format!("{}:", char::from(letter)));
    let mut target = [0; MAX_PATH as usize];
    // SAFETY: name is NUL-terminated and the binding passes the target slice's capacity.
    if unsafe { QueryDosDeviceW(&name, Some(&mut target)) } == 0 {
        return false;
    }
    // Only the first target is the current mapping. Later strings can be old targets.
    let end = target.iter().position(|&c| c == 0).unwrap_or(target.len());
    is_disk(&String::from_utf16_lossy(&target[..end]))
}

fn is_disk(target: &str) -> bool {
    target
        .strip_prefix(r"\Device\HarddiskVolume")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// Keep an empty reader or unformatted disk from requesting an interactive system error dialog.
fn identity(letter: u8, root: &HSTRING) -> Option<Volume> {
    // GetVolumeNameForVolumeMountPointW needs 49 characters for \\?\Volume{GUID}\ and a NUL.
    const GUID_UNITS: usize = 50;
    let mut guid = [0; GUID_UNITS];
    let mut serial = 0;
    // SAFETY: only this thread's mode is changed. All paths are NUL-terminated and output buffers
    // live through the synchronous calls. Restore the prior mode on both success and failure.
    unsafe {
        let prior = THREAD_ERROR_MODE(GetThreadErrorMode());
        SetThreadErrorMode(prior | SEM_FAILCRITICALERRORS, None).ok()?;
        let result = GetVolumeNameForVolumeMountPointW(root, &mut guid)
            .and_then(|()| GetVolumeInformationW(root, None, Some(&mut serial), None, None, None));
        let _ = SetThreadErrorMode(prior, None);
        result.ok()?;
    }
    let end = guid.iter().position(|&c| c == 0)?;
    Some(Volume {
        letter,
        root: String::from_utf16(&guid[..end]).ok()?,
        serial,
    })
}

fn bus_type(letter: u8) -> Option<STORAGE_BUS_TYPE> {
    let path = HSTRING::from(format!(r"\\.\{}:", char::from(letter)));
    // SAFETY: request zero access (metadata query only), sharing with all readers and writers.
    // CreateFileW returns a new valid handle on success. OwnedHandle closes it on every exit path.
    let handle = unsafe {
        CreateFileW(
            &path,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES::default(),
            None,
        )
        .ok()?
    };
    // SAFETY: ownership transfers exactly once; the query below only borrows the handle.
    let _owner = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    // One page leaves space after the fixed descriptor for the driver's variable strings.
    const DESCRIPTOR_BYTES: usize = 4096;
    let mut bytes = [0u8; DESCRIPTOR_BYTES];
    let mut returned = 0;
    // SAFETY: the synchronous IOCTL receives live buffers with their exact byte lengths.
    unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some((&raw const query).cast()),
            size_of_val(&query) as u32,
            Some(bytes.as_mut_ptr().cast()),
            bytes.len() as u32,
            Some(&mut returned),
            None,
        )
        .ok()?;
    }
    descriptor_bus(bytes.get(..returned as usize)?)
}

fn descriptor_bus(bytes: &[u8]) -> Option<STORAGE_BUS_TYPE> {
    // Read only BusType, without assuming the driver filled the whole descriptor or its alignment.
    const BUS: usize = offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType);
    let raw = bytes.get(BUS..BUS + size_of::<i32>())?.try_into().ok()?;
    Some(STORAGE_BUS_TYPE(i32::from_ne_bytes(raw)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Storage::FileSystem::BusTypeNvme,
        System::WindowsProgramming::{DRIVE_CDROM, DRIVE_REMOTE, DRIVE_UNKNOWN},
    };

    #[test]
    fn only_fixed_disks_need_a_bus_probe() {
        assert!(eligible(DRIVE_REMOVABLE, || unreachable!()));
        for kind in [DRIVE_REMOTE, DRIVE_CDROM, DRIVE_UNKNOWN] {
            assert!(!eligible(kind, || unreachable!()));
        }
        assert!(eligible(DRIVE_FIXED, || Some(BusTypeUsb)));
        assert!(!eligible(DRIVE_FIXED, || Some(BusTypeNvme)));
        assert!(!eligible(DRIVE_FIXED, || None));
    }

    #[test]
    fn aliases_and_remote_mappings_are_not_disk_roots() {
        assert!(is_disk(r"\Device\HarddiskVolume17"));
        assert!(!is_disk(r"\??\X:\folder"));
        assert!(!is_disk(r"\Device\Mup\share"));
        assert!(!is_disk(r"\Device\HarddiskVolumeShadowCopy1"));
        assert!(!is_disk(r"\Device\HarddiskVolume1\folder"));
    }

    #[test]
    fn a_partial_descriptor_must_include_the_whole_bus_field() {
        let mut bytes = vec![0; offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType)];
        bytes.extend(BusTypeUsb.0.to_ne_bytes());
        assert_eq!(descriptor_bus(&bytes), Some(BusTypeUsb));
        bytes.pop();
        assert_eq!(descriptor_bus(&bytes), None);
    }
}
