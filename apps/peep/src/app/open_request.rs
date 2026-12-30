//! A path another process asks Peep to preview, sent by `WM_COPYDATA` from `peep open <path>` (Scout uses it).

use std::path::PathBuf;
use windows::Win32::Foundation::LPARAM;

/// App-specific `PEOP` marker in `COPYDATASTRUCT.dwData` for a path encoded as UTF-16.
pub const COPYDATA_OPEN: usize = 0x5045_4F50;
// Windows UTF-16 IPC payloads encode each code unit as two little-endian bytes.
const UTF16_UNIT_BYTES: usize = size_of::<u16>();

/// WM_COPYDATA owns the buffer only until this callback returns; copy it before queuing.
/// Safety: lparam must be the COPYDATASTRUCT supplied by Windows for WM_COPYDATA.
pub(super) unsafe fn copydata_path(lparam: LPARAM) -> Option<PathBuf> {
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;
    if lparam.0 == 0 {
        return None;
    }
    let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
    // Extended Win32 paths fit in 32,767 UTF-16 units plus their terminating NUL.
    const MAX_PATH_BYTES: usize = 32_768 * size_of::<u16>();
    let len = data.cbData as usize;
    if data.dwData != COPYDATA_OPEN
        || data.lpData.is_null()
        || !(UTF16_UNIT_BYTES..=MAX_PATH_BYTES).contains(&len)
        || !len.is_multiple_of(UTF16_UNIT_BYTES)
    {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u8>(), len) };
    decode_open_path(bytes)
}

fn decode_open_path(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    if !bytes.len().is_multiple_of(UTF16_UNIT_BYTES) {
        return None;
    }
    let wide: Vec<u16> = bytes.as_chunks::<UTF16_UNIT_BYTES>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
    let wide = wide.strip_suffix(&[0])?;
    if wide.is_empty() || wide.contains(&0) {
        return None;
    }
    let path = PathBuf::from(std::ffi::OsString::from_wide(wide));
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_path_requires_a_complete_absolute_utf16_path() {
        let encode = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
        assert_eq!(decode_open_path(&encode("C:\\files\\one.txt\0")), Some(PathBuf::from("C:\\files\\one.txt")));
        for bad in [encode("relative\0"), encode("C:\\file"), encode("C:\\a\0b\0"), vec![], vec![0], vec![0, 0]] {
            assert!(decode_open_path(&bad).is_none());
        }
    }

    #[test]
    fn external_path_preserves_unicode_and_windows_unpaired_surrogates() {
        use std::os::windows::ffi::OsStringExt;
        let mut wide: Vec<u16> = "C:\\files\\café-😀-".encode_utf16().collect();
        wide.push(0xD800); // Windows paths can preserve a lone UTF-16 surrogate; do not replace it.
        let expected = PathBuf::from(std::ffi::OsString::from_wide(&wide));
        wide.push(0);
        let bytes: Vec<u8> = wide.into_iter().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_open_path(&bytes), Some(expected));
    }

    #[test]
    fn copydata_rejects_wrong_protocol_null_and_unbounded_payloads_before_reading() {
        use windows::Win32::System::DataExchange::COPYDATASTRUCT;
        let bytes: Vec<u8> = "C:\\file.txt\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut data =
            COPYDATASTRUCT { dwData: COPYDATA_OPEN, cbData: bytes.len() as u32, lpData: bytes.as_ptr().cast_mut().cast() };
        // These pointers refer to live local values for the duration of each synchronous call.
        let decode = |data: &COPYDATASTRUCT| unsafe { copydata_path(LPARAM(data as *const _ as isize)) };
        assert!(decode(&data).is_some());
        data.dwData = 0;
        assert!(decode(&data).is_none());
        data.dwData = COPYDATA_OPEN;
        for len in [0, 1, 3, (32_768 * UTF16_UNIT_BYTES + UTF16_UNIT_BYTES) as u32] {
            data.cbData = len;
            assert!(decode(&data).is_none());
        }
        data.cbData = bytes.len() as u32;
        data.lpData = std::ptr::null_mut();
        assert!(decode(&data).is_none());
        assert!(unsafe { copydata_path(LPARAM(0)) }.is_none());
    }
}
