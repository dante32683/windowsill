//! A copied code carries Windows' "keep out of history and sync" formats. Runs on a clipboard of its own: each
//! window station has one, so the test never touches the clipboard of the person at the PC. Windows refuses a new
//! station to an SSH session, hence the `desktop_` name (`docs/testing.md`).
#![cfg(windows)]
use windows::{
    Win32::{
        Foundation::HGLOBAL,
        System::{
            DataExchange::{
                CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
            },
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::CF_UNICODETEXT,
            StationsAndDesktops::{
                CreateDesktopW, CreateWindowStationW, DESKTOP_CONTROL_FLAGS,
                SetProcessWindowStation, SetThreadDesktop,
            },
        },
        UI::WindowsAndMessaging::{CreateWindowExW, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE},
    },
    core::{PCWSTR, w},
};

const GENERIC_ALL: u32 = 0x1000_0000;

/// The first `len` bytes the open clipboard holds in `format`.
unsafe fn bytes(format: u32, len: usize) -> Vec<u8> {
    unsafe {
        let block = HGLOBAL(GetClipboardData(format).unwrap().0);
        assert!(GlobalSize(block) >= len);
        let data = std::slice::from_raw_parts(GlobalLock(block).cast::<u8>(), len).to_vec();
        let _ = GlobalUnlock(block);
        data
    }
}

// One test in this file, since the window station is the whole process's.
#[test]
fn desktop_a_private_copy_is_the_text_and_the_three_markers_and_a_plain_one_is_only_text() {
    unsafe {
        let station = CreateWindowStationW(PCWSTR::null(), 0, GENERIC_ALL, None).unwrap();
        SetProcessWindowStation(station).unwrap();
        let desktop = CreateDesktopW(
            w!("test"),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            GENERIC_ALL,
            None,
        )
        .unwrap();
        SetThreadDesktop(desktop).unwrap();
        let owner = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
        .unwrap();
        let text: Vec<u8> = "482913\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();

        sill::clipboard::copy_private_text(owner, "482913").unwrap();
        OpenClipboard(Some(owner)).unwrap();
        assert_eq!(bytes(u32::from(CF_UNICODETEXT.0), text.len()), text);
        for marker in [
            w!("ExcludeClipboardContentFromMonitorProcessing"),
            w!("CanIncludeInClipboardHistory"),
            w!("CanUploadToCloudClipboard"),
        ] {
            assert_eq!(bytes(RegisterClipboardFormatW(marker), 4), [0; 4]);
        }
        CloseClipboard().unwrap();

        // A later plain copy carries no marker over.
        sill::clipboard::copy_text(owner, "482913").unwrap();
        OpenClipboard(Some(owner)).unwrap();
        assert_eq!(bytes(u32::from(CF_UNICODETEXT.0), text.len()), text);
        for marker in [
            w!("ExcludeClipboardContentFromMonitorProcessing"),
            w!("CanIncludeInClipboardHistory"),
            w!("CanUploadToCloudClipboard"),
        ] {
            assert!(GetClipboardData(RegisterClipboardFormatW(marker)).is_err());
        }
        CloseClipboard().unwrap();
    }
}
