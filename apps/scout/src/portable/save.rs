//! Save one explicitly selected item. Nothing is launched or added to pick history.
use super::{Selection, wpd};
use anyhow::{Context, Result, ensure};
use std::{fs, io::Write, os::windows::fs::MetadataExt, path::Path};
use tempfile::NamedTempFile;
use windows::{
    Win32::{
        Devices::PortableDevices::{IPortableDevice, WPD_RESOURCE_DEFAULT},
        Foundation::ERROR_CANCELLED,
        Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW},
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IStream, STGM_READ},
            WindowsProgramming::DRIVE_FIXED,
        },
        UI::Shell::{
            FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_NODEREFERENCELINKS,
            FOS_NOTESTFILECREATE, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FileSaveDialog,
            IFileSaveDialog, SIGDN_FILESYSPATH,
        },
    },
    core::{HRESULT, HSTRING, w},
};

/// A single ordinary Windows name. Never pass a path, stream name, device alias or
/// direction override from an untrusted device to the shell as a suggested filename.
fn ordinary(name: &str) -> bool {
    const MAX_UNITS: usize = 255; // NTFS component limit in UTF-16 units.
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.encode_utf16().count() > MAX_UNITS
        || name.chars().any(|c| {
            c.is_control()
                || r#"\/:*?"<>|"#.contains(c)
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|tail| {
            matches!(
                tail,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn choose(name: &str) -> Result<Option<String>> {
    let suggestion = if ordinary(name) { name } else { "Device file" };
    // SAFETY: the caller owns this STA. The shell allocates a NUL-terminated result
    // on success. Free it exactly once even if decoding the path fails.
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            (dialog.GetOptions()? & !FOS_OVERWRITEPROMPT)
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_NODEREFERENCELINKS
                | FOS_NOTESTFILECREATE
                | FOS_NOCHANGEDIR
                | FOS_DONTADDTORECENT,
        )?;
        dialog.SetTitle(w!("Save a copy under a new name"))?;
        dialog.SetFileName(&HSTRING::from(suggestion))?;
        if let Err(error) = dialog.Show(None) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error.into());
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        ensure!(!path.is_null(), "No file path");
        let text = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(text?))
    }
}

fn local_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && &bytes[1..3] == b":\\"
        && text[3..].split('\\').all(ordinary)
}

fn destination(text: &str) -> Result<&Path> {
    ensure!(local_path(text), "Choose a local file");
    // SAFETY: local_path checked the drive prefix. HSTRING terminates it for Win32.
    ensure!(
        unsafe { GetDriveTypeW(&HSTRING::from(&text[..3])) } == DRIVE_FIXED,
        "Choose a fixed local disk"
    );
    let path = Path::new(text);
    let parent = path.parent().context("Choose a folder")?;
    // Check from the root down before touching anything below a junction or link.
    for dir in parent.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let attrs = fs::symlink_metadata(dir)?.file_attributes();
        ensure!(
            attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "Choose a folder without links"
        );
    }
    // Don't follow a pre-existing filename, including a dangling or network link.
    match fs::symlink_metadata(path) {
        Ok(_) => anyhow::bail!("Choose a new file name"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(parent)
}

fn verify(device: &IPortableDevice, file: &Selection) -> Result<()> {
    let current = wpd::metadata(device, &file.id)?;
    ensure!(
        !current.folder
            && current.persistent_id == file.persistent_id
            && current.name == file.name
            && current.size == file.size,
        "The device file changed. Search again."
    );
    Ok(())
}

fn open(device: &IPortableDevice, id: &str) -> Result<IStream> {
    let mut suggested = 0;
    let mut stream = None;
    // SAFETY: this STA owns the live device and calls GetStream with valid out parameters.
    // The device's suggested allocation is advisory. Keep memory bounded independently.
    unsafe {
        device.Content()?.Transfer()?.GetStream(
            &HSTRING::from(id),
            &WPD_RESOURCE_DEFAULT,
            STGM_READ.0,
            &mut suggested,
            &mut stream,
        )?;
    }
    stream.context("The device didn't provide a stream")
}

fn copy(
    mut left: u64,
    out: &mut impl Write,
    mut read: impl FnMut(&mut [u8]) -> Result<usize>,
) -> Result<()> {
    // One reusable block for both small items and multi-gigabyte video.
    const BLOCK: usize = 64 * 1024;
    let mut buf = vec![0; BLOCK];
    loop {
        let n = read(&mut buf)?;
        if n == 0 {
            ensure!(left == 0, "Incomplete file from device");
            return Ok(());
        }
        ensure!(
            n <= buf.len() && n as u64 <= left,
            "Unexpected device file length"
        );
        out.write_all(&buf[..n])?;
        left -= n as u64;
    }
}

fn transfer(
    device: &IPortableDevice,
    file: &Selection,
    size: u64,
    out: &mut impl Write,
) -> Result<()> {
    verify(device, file)?;
    let stream = open(device, &file.id)?;
    copy(size, out, |buf| {
        let mut count = 0;
        // SAFETY: Read borrows this writable block for the synchronous call. S_FALSE
        // can include a final partial block, so use the actual count.
        unsafe {
            stream
                .Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut count))
                .ok()?;
        }
        Ok(count as usize)
    })?;
    drop(stream);
    verify(device, file)
}

pub(super) fn save(file: &Selection) -> Result<bool> {
    ensure!(
        file.persistent_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty()),
        "Cannot verify this device file"
    );
    let size = file.size.context("Unknown device file size")?;
    let Some(path) = choose(&file.name)? else {
        return Ok(false);
    };
    save_to(&path, |temp| {
        let device = wpd::connect(&file.pnp_id)?;
        let result = transfer(&device, file, size, temp);
        // SAFETY: all streams have been dropped. Close this private connection even on error.
        let _ = unsafe { device.Close() };
        result
    })?;
    Ok(true)
}

fn save_to(path: &str, write: impl FnOnce(&mut NamedTempFile) -> Result<()>) -> Result<()> {
    let mut temp = NamedTempFile::new_in(destination(path)?)?;
    write(&mut temp)?;
    temp.as_file().sync_all()?;
    destination(path)?;
    // The earlier existence check is only a convenience. This one cannot overwrite a
    // concurrent create. On any failure the dropped temporary file removes the partial copy.
    temp.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ordinary_absolute_paths_are_accepted() {
        assert!(local_path(r"D:\Images\Café 1.jpg"));
        for path in [
            r"\\share\photo",
            r"\\?\C:\x",
            r"C:photo",
            r"C:\..\x",
            r"C:\x:s",
            r"C:\nul.jpg",
            r"C:\COn .txt",
            r"C:\com¹",
            r"C:\LPT9.bin",
            r"C:\a.",
            r"C:\a/b",
            "C:\\a\n",
            "C:\\a\u{202e}gpj.exe",
        ] {
            assert!(!local_path(path), "{path:?}");
        }
    }

    #[test]
    fn partial_copies_are_rolled_back_and_existing_files_win() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("copy.jpg");
        let text = target.to_str().unwrap();
        let text = text.strip_prefix(r"\\?\").unwrap_or(text);
        assert!(
            save_to(text, |out| {
                out.write_all(b"partial")?;
                anyhow::bail!("disconnected")
            })
            .is_err()
        );
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        assert!(
            save_to(text, |out| {
                out.write_all(b"new")?;
                fs::write(&target, b"existing")?;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read(&target)?, b"existing");
        assert!(save_to(text, |_| panic!("must reject before reading")).is_err());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        let other = dir.path().join("other.jpg");
        let text = other.to_str().unwrap();
        save_to(text.strip_prefix(r"\\?\").unwrap_or(text), |out| {
            Ok(out.write_all(b"complete")?)
        })?;
        assert_eq!(fs::read(&other)?, b"complete");
        Ok(())
    }

    #[test]
    fn short_reads_are_fine_but_incomplete_and_oversized_streams_fail() {
        for expected in [2, 3, 4] {
            let mut out = vec![];
            let mut bytes = b"abc".iter();
            let result = copy(expected, &mut out, |buf| {
                let Some(byte) = bytes.next() else {
                    return Ok(0);
                };
                buf[0] = *byte;
                Ok(1)
            });
            assert_eq!(result.is_ok(), expected == 3);
            assert!(out.len() as u64 <= expected);
            if expected == 3 {
                assert_eq!(out, b"abc");
            }
        }
        assert!(copy(0, &mut vec![], |_| Ok(0)).is_ok());
        assert!(copy(u64::MAX, &mut vec![], |b| Ok(b.len() + 1)).is_err());
        assert!(copy(1, &mut vec![], |_| anyhow::bail!("disconnected")).is_err());
    }
}
