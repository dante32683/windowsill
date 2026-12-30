use windows::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS,
            WIN32_ERROR,
        },
        System::Registry::*,
    },
    core::{HSTRING, Result},
};

pub const NOTIFICATIONS: &str = r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings";
// Start small for ordinary notifier names; RegEnumKeyExW documents a maximum key
// name of 255 characters, excluding the terminating NUL.
const INITIAL_KEY_NAME_UNITS: usize = 64;
const MAX_KEY_NAME_UNITS: usize = 256;
pub struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            // Drop has no caller to report to; a failed close can only leak the handle.
            let _ = RegCloseKey(self.0);
        }
    }
}

impl Key {
    pub fn open(path: &str) -> Result<Option<Self>> {
        unsafe {
            let mut key = HKEY::default();
            let status = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(path),
                Some(0),
                KEY_READ,
                &mut key,
            );
            if !value_present(status)? {
                return Ok(None);
            }
            Ok(Some(Self(key)))
        }
    }
    pub fn create(path: &str) -> Result<Self> {
        unsafe {
            let mut key = HKEY::default();
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(path),
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut key,
                None,
            )
            .ok()?;
            Ok(Self(key))
        }
    }
    pub fn bytes(&self, name: &str) -> Result<Option<(REG_VALUE_TYPE, Vec<u8>)>> {
        unsafe {
            let name = HSTRING::from(name);
            let mut kind = REG_VALUE_TYPE::default();
            let mut size = 0;
            let status =
                RegQueryValueExW(self.0, &name, None, Some(&mut kind), None, Some(&mut size));
            if !value_present(status)? {
                return Ok(None);
            }
            let mut bytes = vec![0; size as usize];
            let status = RegQueryValueExW(
                self.0,
                &name,
                None,
                Some(&mut kind),
                Some(bytes.as_mut_ptr()),
                Some(&mut size),
            );
            if !value_present(status)? {
                return Ok(None);
            }
            bytes.truncate(size as usize);
            Ok(Some((kind, bytes)))
        }
    }
    pub fn dword(&self, name: &str) -> Result<Option<u32>> {
        self.bytes(name)?
            .map(|(kind, bytes)| decode_dword(kind, &bytes))
            .transpose()
    }
    /// Discovery-only read (Edge site times, capture-app use times): a read error counts
    /// as absent, and every caller treats absent conservatively (an unmatched Edge site
    /// stays native; an unknown capture app isn't sharing).
    pub fn qword(&self, name: &str) -> Option<i64> {
        let (kind, bytes) = self.bytes(name).ok().flatten()?;
        decode_qword(kind, &bytes)
    }
    pub fn string(&self, name: &str) -> Result<Option<String>> {
        self.bytes(name)?
            .map(|(kind, bytes)| decode_string(kind, &bytes))
            .transpose()
    }
    pub fn write(&self, name: &str, kind: REG_VALUE_TYPE, value: Option<&[u8]>) -> Result<()> {
        unsafe {
            let result = if let Some(value) = value {
                RegSetValueExW(self.0, &HSTRING::from(name), Some(0), kind, Some(value))
            } else {
                RegDeleteValueW(self.0, &HSTRING::from(name))
            };
            if result == ERROR_FILE_NOT_FOUND && value.is_none() {
                return Ok(());
            }
            result.ok()
        }
    }
    pub fn set_string(&self, name: &str, value: Option<&str>) -> Result<()> {
        let bytes = value.map(|s| {
            s.encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        });
        self.write(name, REG_SZ, bytes.as_deref())
    }
    pub fn names(&self) -> Vec<String> {
        // Both callers are discovery probes. On failure, leave unknown sites native
        // and capture detection unknown rather than accepting a partial enumeration.
        match enumerate_names(|index, name, len| unsafe {
            RegEnumKeyExW(
                self.0,
                index,
                Some(windows::core::PWSTR(name.as_mut_ptr())),
                len,
                None,
                None,
                None,
                None,
            )
        }) {
            Ok(names) => names,
            Err(error) => {
                super::paths::log(&format!("registry discovery: {error}"));
                vec![]
            }
        }
    }
}

// Retrying ERROR_MORE_DATA must keep the same index; only NO_MORE_ITEMS ends a
// successful scan. The small callback also lets tests cover errors without HKCU.
fn enumerate_names(
    mut read: impl FnMut(u32, &mut [u16], &mut u32) -> WIN32_ERROR,
) -> Result<Vec<String>> {
    let mut names = vec![];
    let mut buffer = vec![0; INITIAL_KEY_NAME_UNITS];
    let mut index = 0;
    loop {
        let mut len = buffer.len() as u32;
        let status = read(index, &mut buffer, &mut len);
        if status == ERROR_NO_MORE_ITEMS {
            return Ok(names);
        }
        if status == ERROR_MORE_DATA && buffer.len() < MAX_KEY_NAME_UNITS {
            buffer.resize((buffer.len() * 2).min(MAX_KEY_NAME_UNITS), 0);
            continue;
        }
        status.ok()?;
        let units = buffer
            .get(..len as usize)
            .ok_or_else(|| windows::core::Error::from(ERROR_INVALID_DATA))?;
        let name = String::from_utf16(units)
            .map_err(|_| windows::core::Error::from(ERROR_INVALID_DATA))?;
        names.push(name);
        index += 1;
    }
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

pub fn startup_command() -> Result<Option<String>> {
    match Key::open(RUN_KEY)? {
        Some(key) => key.string("Banners"),
        None => Ok(None),
    }
}
fn startup_matches(command: &str, executable: &std::path::Path) -> bool {
    command.eq_ignore_ascii_case(&format!("\"{}\"", executable.display()))
}
pub fn startup_enabled() -> bool {
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    startup_command()
        .ok()
        .flatten()
        .is_some_and(|s| startup_matches(&s, &executable))
        && !sill::startup::switched_off("Banners")
}
pub fn set_startup_command(command: Option<&str>) -> Result<()> {
    let key = Key::create(RUN_KEY)?;
    key.set_string("Banners", command)?;
    if key.string("Banners")?.as_deref() != command {
        return Err(ERROR_INVALID_DATA.into());
    }
    Ok(())
}
pub fn set_startup(on: bool) -> Result<()> {
    // Resolve the executable before any registry write. Failure must never mean delete.
    let target = if on {
        let exe = std::env::current_exe().map_err(windows::core::Error::from)?;
        Some(format!("\"{}\"", exe.display()))
    } else {
        None
    };
    let previous = startup_command()?;
    if let Err(error) = set_startup_command(target.as_deref()) {
        if let Err(rollback) = set_startup_command(previous.as_deref()) {
            return Err(windows::core::Error::new(
                error.code(),
                format!("{error}; restoring startup: {rollback}"),
            ));
        }
        return Err(error);
    }
    Ok(())
}

pub fn site_times() -> Vec<(String, i64)> {
    let Ok(Some(root)) = Key::open(NOTIFICATIONS) else {
        return vec![];
    };
    root.names()
        .into_iter()
        .filter(|n| {
            n.to_lowercase()
                .starts_with("microsoft.microsoftedge.stable_8wekyb3d8bbwe!")
        })
        .filter_map(|n| {
            Key::open(&format!(r"{NOTIFICATIONS}\{n}"))
                .ok()
                .flatten()
                .and_then(|k| k.qword("LastNotificationAddedTime"))
                .filter(|t| *t > 0)
                .map(|t| (n, t))
        })
        .collect()
}

// Only a missing key/value is a default. Access errors must never become a lease baseline.
fn value_present(status: WIN32_ERROR) -> Result<bool> {
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    status.ok()?;
    Ok(true)
}
fn decode_dword(kind: REG_VALUE_TYPE, bytes: &[u8]) -> Result<u32> {
    if kind != REG_DWORD {
        return Err(ERROR_INVALID_DATA.into());
    }
    let bytes = bytes
        .try_into()
        .map_err(|_| windows::core::Error::from(ERROR_INVALID_DATA))?;
    Ok(u32::from_le_bytes(bytes))
}
fn decode_qword(kind: REG_VALUE_TYPE, bytes: &[u8]) -> Option<i64> {
    if kind != REG_QWORD {
        return None;
    }
    let bytes = bytes.get(..size_of::<i64>())?.try_into().ok()?;
    Some(i64::from_le_bytes(bytes))
}
fn decode_string(kind: REG_VALUE_TYPE, bytes: &[u8]) -> Result<String> {
    if kind != REG_SZ || !bytes.len().is_multiple_of(size_of::<u16>()) {
        return Err(ERROR_INVALID_DATA.into());
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes(*b))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16(&units).map_err(|_| ERROR_INVALID_DATA.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS};

    #[test]
    fn startup_requires_the_current_executable_without_extra_arguments() {
        let path = std::path::Path::new(r"C:\Apps\Banners\banners.exe");
        assert!(startup_matches(r#""c:\apps\banners\BANNERS.EXE""#, path));
        for wrong in [
            r#""C:\old\banners.exe""#,
            "anything",
            r#""C:\Apps\Banners\banners.exe" quit"#,
        ] {
            assert!(!startup_matches(wrong, path));
        }
    }

    #[test]
    fn registry_defaults_only_for_missing_values() {
        assert!(!value_present(ERROR_FILE_NOT_FOUND).unwrap());
        assert!(value_present(ERROR_SUCCESS).unwrap());
        assert!(value_present(ERROR_ACCESS_DENIED).is_err());
        assert!(value_present(ERROR_MORE_DATA).is_err());
    }

    #[test]
    fn baseline_values_require_the_correct_type_and_valid_bytes() {
        assert_eq!(decode_dword(REG_DWORD, &1u32.to_le_bytes()).unwrap(), 1);
        assert!(decode_dword(REG_SZ, &1u32.to_le_bytes()).is_err());
        assert!(decode_dword(REG_DWORD, &[1]).is_err());
        assert!(decode_dword(REG_DWORD, &[0; 8]).is_err());
        assert_eq!(decode_string(REG_SZ, &[97, 0, 0, 0]).unwrap(), "a");
        assert!(decode_string(REG_DWORD, &[0; 4]).is_err());
        assert!(decode_string(REG_SZ, &[0]).is_err());
        assert!(decode_string(REG_SZ, &0xd800u16.to_le_bytes()).is_err());
    }

    #[test]
    fn discovery_qwords_need_the_qword_type_and_eight_bytes() {
        assert_eq!(decode_qword(REG_QWORD, &(-5i64).to_le_bytes()), Some(-5));
        assert_eq!(decode_qword(REG_DWORD, &5i64.to_le_bytes()), None);
        assert_eq!(decode_qword(REG_QWORD, &[1, 2, 3]), None);
        assert_eq!(decode_qword(REG_QWORD, &[]), None);
    }

    #[test]
    fn enumeration_grows_and_retries_the_same_index_then_reuses_the_buffer() {
        let mut calls = vec![];
        let long = "x".repeat(200);
        let names = enumerate_names(|index, buffer, len| {
            calls.push((index, buffer.len()));
            let name = match index {
                0 => &long,
                1 => "short",
                _ => return ERROR_NO_MORE_ITEMS,
            };
            if buffer.len() <= name.len() {
                return ERROR_MORE_DATA;
            }
            let units: Vec<_> = name.encode_utf16().collect();
            buffer[..units.len()].copy_from_slice(&units);
            *len = units.len() as u32;
            ERROR_SUCCESS
        })
        .unwrap();
        assert_eq!(names, [long, "short".into()]);
        assert_eq!(calls, [(0, 64), (0, 128), (0, 256), (1, 256), (2, 256)]);
    }

    #[test]
    fn enumeration_does_not_treat_errors_or_bad_names_as_end_of_list() {
        for status in [ERROR_ACCESS_DENIED, ERROR_MORE_DATA] {
            let error = enumerate_names(|_, _, _| status).unwrap_err();
            assert_eq!(error.code(), windows::core::Error::from(status).code());
        }
        assert!(
            enumerate_names(|_, buffer, len| {
                buffer[0] = 0xd800;
                *len = 1;
                ERROR_SUCCESS
            })
            .is_err()
        );
        assert!(
            enumerate_names(|_, buffer, len| {
                *len = buffer.len() as u32 + 1;
                ERROR_SUCCESS
            })
            .is_err()
        );
        assert!(
            enumerate_names(|_, _, _| ERROR_NO_MORE_ITEMS)
                .unwrap()
                .is_empty()
        );
    }
}
