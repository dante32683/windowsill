//! Explicit device searches live in the interactive client. Neither the system
//! index, the shell nor the pick history ever sees a portable object as a path.
mod catalog;
mod pattern;
mod session;
mod wpd;

pub(crate) use session::Session;

use anyhow::Result;
use catalog::Catalog;
pub(crate) use catalog::Page;
use windows::Win32::System::Com::{COINIT, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

/// Only a complete, leading device: changes providers. e.g. "C:\device:" stays local.
pub(crate) fn query(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let (prefix, rest) = text.split_once(':')?;
    prefix.eq_ignore_ascii_case("device").then(|| rest.trim())
}

pub(crate) fn unsupported(text: &str) -> bool {
    let search = scout::search::parse_search(text);
    search.since.is_some() || matches!(search.kind, Some(scout::search::Kind::Folders))
}

trait Visitor {
    fn device(&mut self, pnp_id: &str, name: &str) -> bool;
    fn item(
        &mut self,
        id: &str,
        parent_id: &str,
        name: &str,
        folder: bool,
        size: Option<u64>,
    ) -> bool;
    fn stopped(&mut self) -> bool;
    fn partial(&mut self);
}

struct Apartment;
impl Apartment {
    fn start(model: COINIT) -> Result<Self> {
        // SAFETY: no reserved parameter, COM objects never leave this thread.
        unsafe { CoInitializeEx(None, model).ok()? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful initialization after dropping local interfaces.
        unsafe { CoUninitialize() };
    }
}

/// An explicit command never opens the history or either filesystem index.
pub(crate) fn list(text: &str, count: bool) -> Result<()> {
    anyhow::ensure!(
        !unsupported(text),
        "Device search supports file names, type and size"
    );
    let _com = Apartment::start(COINIT_MULTITHREADED)?;
    let mut catalog = Catalog::default();
    wpd::sources()?.scan(&mut catalog);
    catalog.finish();
    let page = catalog.search(text, if count { 0 } else { 100 });
    if count {
        println!(
            "devices={} files={} matches={} partial={}",
            catalog.devices(),
            catalog.len(),
            page.matches,
            page.partial
        );
    } else {
        for row in page.rows {
            println!("{}", row.file.path);
        }
        if page.partial {
            eprintln!(
                "Partial results. Check that the device is unlocked and allows file transfer."
            );
        }
        if page.matches > 100 {
            eprintln!("Showing the first 100 of {} files.", page.matches);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_scope_only() {
        assert_eq!(query("  DEVICE:  IMG*  "), Some("IMG*"));
        assert_eq!(query("device:"), Some(""));
        for normal in [
            "devices",
            "device",
            "device : test",
            "C:\\device:",
            "é:img",
            "grep: device:",
        ] {
            assert!(query(normal).is_none());
        }
    }
}
