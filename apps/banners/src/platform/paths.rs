use std::{fs, path::PathBuf, sync::OnceLock};

static DATA: OnceLock<PathBuf> = OnceLock::new();

fn resolve_data() -> std::io::Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA").ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "LOCALAPPDATA is not set")
    })?;
    Ok(PathBuf::from(root).join("Banners"))
}

pub fn data() -> &'static PathBuf {
    // Every caller runs after app::run calls initialize().
    DATA.get()
        .expect("paths::initialize runs before any data path is used")
}

/// Copy settings and discovery together before creating defaults. Never copy leases:
/// Notify Banners still owns those originals until its own Quit/startup reconciliation.
pub fn initialize() -> std::io::Result<()> {
    let path = resolve_data()?;
    DATA.get_or_init(|| path);
    fs::create_dir_all(data().join("themes"))?;
    if !data().join("settings.json").exists() {
        let old = data().parent().unwrap().join("NotifyBanners");
        for name in ["seen-apps.json", "settings.json"] {
            let from = old.join(name);
            let to = data().join(name);
            if from.exists() && !to.exists() {
                fs::copy(from, to)?;
            }
        }
    }
    Ok(())
}

/// Appends a line to `banners.log` (`sill::log`: stamped with local time, rotating at 2 MiB to one previous file,
/// the scheme Banners' C# source used in `Log.cs`).
pub fn log(message: &str) {
    if DATA.get().is_some() {
        sill::log::append(&log_path(), message);
    }
}

/// The file `log` appends to.
pub fn log_path() -> PathBuf {
    data().join("banners.log")
}

/// Banners' name, version, and log for the tray menu's About group.
pub fn about() -> sill::about::About {
    sill::about::About {
        app: "Banners",
        log: log_path(),
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
