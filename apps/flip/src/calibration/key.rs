//! Cache identity without loading a graphics driver or creating a device.
use super::{Adapter, Key};
use crate::{batch::Cancellation, media};
use anyhow::{Context, Result, ensure};
use std::{path::Path, time::UNIX_EPOCH};

/// The executable's complete version line, length, and modification time.
pub fn ffmpeg_identity(cancellation: &Cancellation, temp: Option<&Path>) -> Result<String> {
    let path = media::tool("ffmpeg")?;
    let metadata = std::fs::metadata(&path)?;
    let modified = metadata.modified()?.duration_since(UNIX_EPOCH)?;
    let mut command = media::command("ffmpeg")?;
    command.arg("-version");
    let mut output = Vec::new();
    let (status, error) = media::child::run_limited(
        &mut command,
        cancellation,
        |bytes| {
            // Only the first version line is used; bound a broken executable's
            // output to the same 64 KiB diagnostic budget as the child runner.
            let remaining = (64 * 1024usize).saturating_sub(output.len());
            output.extend_from_slice(&bytes[..remaining.min(bytes.len())]);
        },
        Some(super::PROBE_TIMEOUT),
        temp,
    )?;
    ensure!(status.success(), "ffmpeg version: {}", error.trim());
    let version = std::str::from_utf8(&output)?
        .lines()
        .next()
        .context("ffmpeg returned no version line")?;
    ensure!(
        version.starts_with("ffmpeg version "),
        "invalid ffmpeg version line"
    );
    Ok(format!(
        "{version}|{}|{}",
        metadata.len(),
        modified.as_nanos()
    ))
}

pub fn current(cancellation: &Cancellation, temp: Option<&Path>) -> Result<Key> {
    cancellation.check()?;
    let ffmpeg = ffmpeg_identity(cancellation, temp)?;
    let mut gpus = display_adapters()?;
    gpus.sort();
    cancellation.check()?;
    Ok(Key { ffmpeg, gpus })
}

#[cfg(not(windows))]
pub fn display_adapters() -> Result<Vec<Adapter>> {
    Ok(Vec::new())
}

#[cfg(windows)]
pub fn display_adapters() -> Result<Vec<Adapter>> {
    registry::display_adapters()
}

#[cfg(windows)]
mod registry {
    use super::*;
    use windows::{
        Win32::{
            Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS},
            System::Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, RRF_RT_REG_SZ, RegCloseKey,
                RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
            },
        },
        core::{PCWSTR, PWSTR, w},
    };

    struct RegistryKey(HKEY);

    impl RegistryKey {
        fn open(parent: HKEY, path: PCWSTR) -> Result<Self> {
            let mut key = HKEY::default();
            // SAFETY: the UTF-16 path lives for the call, and the returned key
            // is owned by this wrapper and closed exactly once.
            unsafe {
                RegOpenKeyExW(parent, path, None, KEY_READ | KEY_WOW64_64KEY, &mut key).ok()?;
            }
            Ok(Self(key))
        }

        fn string(&self, name: PCWSTR) -> Result<Option<String>> {
            let mut bytes = 0;
            // SAFETY: the first call queries size; the second uses a UTF-16
            // allocation large enough for that many bytes and validates REG_SZ.
            unsafe {
                let result = RegGetValueW(
                    self.0,
                    None,
                    name,
                    RRF_RT_REG_SZ,
                    None,
                    None,
                    Some(&mut bytes),
                );
                if result == ERROR_FILE_NOT_FOUND {
                    return Ok(None);
                }
                result.ok()?;
                const MAX_REGISTRY_STRING_BYTES: u32 = 64 * 1024;
                ensure!(
                    bytes <= MAX_REGISTRY_STRING_BYTES,
                    "display adapter string is too long"
                );
                let mut value = vec![0u16; (bytes as usize).div_ceil(2)];
                RegGetValueW(
                    self.0,
                    None,
                    name,
                    RRF_RT_REG_SZ,
                    None,
                    Some(value.as_mut_ptr().cast()),
                    Some(&mut bytes),
                )
                .ok()?;
                value.truncate(bytes as usize / 2);
                while value.last() == Some(&0) {
                    value.pop();
                }
                Ok(Some(String::from_utf16(&value)?))
            }
        }
    }

    impl Drop for RegistryKey {
        fn drop(&mut self) {
            // SAFETY: this wrapper exclusively owns the valid registry key.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    pub(super) fn display_adapters() -> Result<Vec<Adapter>> {
        let class = RegistryKey::open(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}"),
        )
        .context("reading display adapter registry class")?;
        let mut adapters = Vec::new();
        for index in 0.. {
            // Registry subkeys are at most 255 UTF-16 characters (Win32 limit).
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            // SAFETY: both output buffers are valid for their declared lengths.
            let result = unsafe {
                RegEnumKeyExW(
                    class.0,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if result == ERROR_NO_MORE_ITEMS {
                break;
            }
            ensure!(
                result == ERROR_SUCCESS,
                "enumerating display adapters: {result:?}"
            );
            let digits = &name[..len as usize];
            // Adapter entries are 0000, 0001, etc.; Properties is not an adapter.
            if digits.len() != 4
                || !digits
                    .iter()
                    .all(|n| (b'0' as u16..=b'9' as u16).contains(n))
            {
                continue;
            }
            name[len as usize] = 0;
            let adapter = RegistryKey::open(class.0, PCWSTR(name.as_ptr()))?;
            if let Some(name) = adapter.string(w!("DriverDesc"))? {
                let driver = adapter
                    .string(w!("DriverVersion"))?
                    .context("display adapter has no driver version")?;
                adapters.push(Adapter { name, driver });
            }
        }
        Ok(adapters)
    }
}
