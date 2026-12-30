//! `install` and `uninstall` (plan.md stage 3, "Where it is installed" and "Installing, starting, updating,
//! removing"). The service binary lives in `%ProgramFiles%\Scout`, which only SYSTEM, Administrators, and
//! TrustedInstaller may change: a SYSTEM service whose binary a standard user can replace is a privilege
//! escalation, so `install` refuses any other folder unless told `--allow-dev-path`.
use crate::scm;
mod files;
use anyhow::{Context, Result, bail};
use scout_index::{
    os::{self, FolderState, Prepared},
    settings::{self, Origin},
};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const INSTALL_FOLDER: &str = "Scout";
const BINARY: &str = "scout-index.exe";
/// The new binary's name while it is written, before it is renamed over `BINARY`.
const STAGED_BINARY: &str = "scout-index.exe.new";
/// How long to keep trying to replace the installed binary (or move its untrusted folder aside) after the
/// service stopped: the process can hold its image open for a moment after reporting `SERVICE_STOPPED`.
const REPLACE_TIMEOUT: Duration = Duration::from_secs(10);

/// SIDs that may write where the service's binary lives: SYSTEM, Administrators, and TrustedInstaller
/// (`NT SERVICE\TrustedInstaller`, which owns `%ProgramFiles%`).
const TRUSTED_WRITERS: [&str; 3] = [
    "SY",
    "BA",
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// Access bits that let a holder replace or change a file or folder: write or append data (add a file or
/// folder), write extended attributes or attributes, delete a child, delete, change the DACL or owner, and
/// the generic write and all rights.
const WRITE_BITS: u32 =
    0x2 | 0x4 | 0x10 | 0x40 | 0x100 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x4000_0000 | 0x1000_0000;

/// The access mask an SDDL rights string stands for: hex, or two-letter codes (`FA`, `GRGX`). An unknown code
/// counts as every right, so a string this can't read is refused.
fn rights_mask(rights: &str) -> u32 {
    if let Some(hex) = rights.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).unwrap_or(u32::MAX);
    }
    // From the SDDL reference ("Ace strings"), with the file-object meanings of the directory-service codes.
    const CODES: [(&str, u32); 25] = [
        ("GA", 0x1000_0000),
        ("GR", 0x8000_0000),
        ("GW", 0x4000_0000),
        ("GX", 0x2000_0000),
        ("RC", 0x2_0000),
        ("SD", 0x1_0000),
        ("WD", 0x4_0000),
        ("WO", 0x8_0000),
        ("CC", 0x1),
        ("DC", 0x2),
        ("LC", 0x4),
        ("SW", 0x8),
        ("RP", 0x10),
        ("WP", 0x20),
        ("DT", 0x40),
        ("LO", 0x80),
        ("CR", 0x100),
        ("FA", 0x1F_01FF),
        ("FR", 0x12_0089),
        ("FW", 0x12_0116),
        ("FX", 0x12_00A0),
        ("KA", 0xF_003F),
        ("KR", 0x2_0019),
        ("KW", 0x2_0006),
        ("KX", 0x2_0019),
    ];
    let bytes = rights.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return u32::MAX;
    }
    bytes.chunks(2).fold(0, |mask, code| {
        let code = std::str::from_utf8(code).unwrap_or("");
        mask | CODES
            .iter()
            .find(|(name, _)| *name == code)
            .map_or(u32::MAX, |(_, bits)| *bits)
    })
}

/// Why a folder or file with this owner and DACL (as `os::security_sddl` prints it) is no place for the
/// service's binary, or None when only trusted writers can change it. Deny entries and inherit-only entries
/// (which don't apply to the object itself) are skipped; anything unreadable is refused.
pub fn untrusted_writer(sddl: &str) -> Option<String> {
    let Some(rest) = sddl.strip_prefix("O:") else {
        return Some("no owner in the security descriptor".into());
    };
    let Some(dacl_at) = rest.find("D:") else {
        return Some("no DACL".into());
    };
    let owner = rest[..dacl_at].split("G:").next().unwrap_or_default();
    if !TRUSTED_WRITERS.contains(&owner) {
        return Some(format!("owned by {owner}, who can change its access"));
    }
    let dacl = &rest[dacl_at + 2..];
    let dacl = dacl.split("S:").next().unwrap_or(dacl);
    let Some(first) = dacl.find('(') else {
        return Some("an empty or null DACL".into());
    };
    for ace in dacl[first..].split(')').filter(|a| !a.is_empty()) {
        let fields: Vec<&str> = ace.trim_start_matches('(').split(';').collect();
        let [kind, flags, rights, _, _, sid, ..] = fields[..] else {
            return Some(format!("an entry this can't read: {ace}"));
        };
        if kind.contains('D') || flags.contains("IO") {
            continue;
        }
        if rights_mask(rights) & WRITE_BITS != 0 && !TRUSTED_WRITERS.contains(&sid) {
            return Some(format!("{sid} may write to it ({rights})"));
        }
    }
    None
}

fn installed_binary() -> Result<PathBuf> {
    let folder = std::env::var("ProgramFiles").context("ProgramFiles is missing")?;
    Ok(PathBuf::from(folder).join(INSTALL_FOLDER).join(BINARY))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        _ => false,
    }
}

fn check_location(binary: &Path) -> Result<()> {
    let folder = binary.parent().context("the binary has no folder")?;
    for path in [folder, binary] {
        let sddl = scout_index::os::security_sddl(path)?;
        if let Some(why) = untrusted_writer(&sddl) {
            bail!(
                "{} isn't safe for a SYSTEM service's binary: {why}. Install to %ProgramFiles%\\Scout, or \
                 pass --allow-dev-path on a test machine",
                path.display()
            );
        }
    }
    Ok(())
}

/// Run `step` until it works or `REPLACE_TIMEOUT` passes, for steps that fail while the old binary is still
/// held open.
fn retrying<T>(mut step: impl FnMut() -> Result<T>) -> Result<T> {
    let started = Instant::now();
    loop {
        match step() {
            Ok(done) => return Ok(done),
            Err(_) if started.elapsed() < REPLACE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Put this program at `target` in `%ProgramFiles%\Scout`. The folder is created with its security set, used
/// only when trusted writers alone can change it, or moved aside (`os::prepare_program_folder`); the binary is
/// written to a new file created with its security set and renamed over the old one, so no step writes
/// through an object someone else could hold open or have planted.
fn copy_to_program_folder(current: &Path, target: &Path) -> Result<()> {
    let folder = target.parent().context("no install folder")?;
    match retrying(|| os::prepare_program_folder(folder, &untrusted_writer))? {
        Prepared::Existing | Prepared::Created => {}
        Prepared::ReplacedLink => println!(
            "{} was a link; removed the link (not its target) and made a new folder",
            folder.display()
        ),
        Prepared::MovedAside(aside) => println!(
            "{} could be changed by others; moved it to {} (delete it when you've looked) and made a new folder",
            folder.display(),
            aside.display()
        ),
    }
    files::stage(target, |staged| {
        os::write_program_file(current, staged)?;
        retrying(|| os::replace_file(staged, target))
    })
}

pub fn install(allow_dev_path: bool) -> Result<()> {
    let current = std::env::current_exe().context("finding this program")?;
    // The installer makes the settings folder: a trusted one is kept, anything else (a link, a folder a
    // standard user made first) is replaced by a fresh one. The service (SYSTEM) only validates it.
    let folder = settings::settings_folder()?;
    match os::prepare_admin_only_folder(&folder).context("setting up %ProgramData%\\Scout")? {
        Prepared::Existing | Prepared::Created => {}
        Prepared::ReplacedLink => println!(
            "{} was a link; removed the link (not its target) and made a new folder",
            folder.display()
        ),
        Prepared::MovedAside(aside) => println!(
            "{} wasn't admin-only; moved it to {} (delete it when you've looked) and made a new folder",
            folder.display(),
            aside.display()
        ),
    }
    // The one-time import from Everything's ini, as the elevated user whose %APPDATA% holds it; the service
    // only reads the result.
    let (_, origin) = settings::load_or_import().context("setting up %ProgramData%\\Scout")?;
    match origin {
        Origin::Existing => {}
        Origin::ImportedFromEverything(ini) => {
            println!("excluded folders imported from {}", ini.display())
        }
        Origin::Empty => println!("no Everything.ini found; no folders excluded"),
    }
    let binary = if allow_dev_path {
        println!(
            "--allow-dev-path: registering {} where it is",
            current.display()
        );
        current
    } else {
        let target = installed_binary()?;
        if !same_file(&current, &target) {
            if let Some(took) = scm::stop()? {
                println!("stopped the running service in {took:?}");
            }
            copy_to_program_folder(&current, &target)?;
            println!("copied to {}", target.display());
        }
        check_location(&target)?;
        target
    };
    let binary = binary.to_str().context("the binary's path isn't UTF-8")?;
    // Updating a running service: stop it so the new configuration and binary take effect on start.
    if let Some(took) = scm::stop()? {
        println!("stopped the running service in {took:?}");
    }
    scm::create_or_update(binary)?;
    scm::start()?;
    println!("{} installed and running ({binary})", scm::SERVICE_NAME);
    Ok(())
}

pub fn uninstall(purge: bool) -> Result<()> {
    if scm::delete()? {
        println!("{} stopped and removed", scm::SERVICE_NAME);
    } else {
        println!("{} wasn't installed", scm::SERVICE_NAME);
    }
    let binary = installed_binary()?;
    let folder = binary.parent().context("no install folder")?;
    match os::program_folder_state(folder, &untrusted_writer)? {
        FolderState::Trusted | FolderState::Missing => {}
        FolderState::Link => bail!("{} is a link; left its contents in place", folder.display()),
        FolderState::Untrusted(why) => bail!(
            "{} isn't safe ({why}); left its contents in place",
            folder.display()
        ),
    }
    if binary.exists() {
        let current = std::env::current_exe().context("finding this program")?;
        if same_file(&current, &binary) {
            bail!(
                "run uninstall from another copy of scout-index.exe: this one is {}, which it would delete",
                binary.display()
            );
        }
        std::fs::remove_file(&binary).with_context(|| format!("removing {}", binary.display()))?;
        println!("removed {}", binary.display());
    }
    // A failed update can leave just the staged copy, with no installed binary at all.
    files::remove_staged(&binary)?;
    if let Some(folder) = binary.parent() {
        // Only when empty: anything else there isn't ours to delete.
        let _ = std::fs::remove_dir(folder);
    }
    if purge {
        purge_settings_folder(&settings::settings_folder()?)?;
    }
    Ok(())
}

/// `uninstall --purge`: delete the settings folder, but only one the installer would trust. A link is removed
/// itself (its target is somebody else's), and a folder that isn't admin-only is left with its contents, since
/// its owner may have put anything in it.
fn purge_settings_folder(folder: &Path) -> Result<()> {
    match os::folder_state(folder)? {
        FolderState::Missing => {}
        FolderState::Link => {
            settings::remove_without_following(folder)?;
            println!(
                "removed the link {} (its target was left alone)",
                folder.display()
            );
        }
        FolderState::Untrusted(why) => println!(
            "left {} and its contents in place: it isn't admin-only ({why}). Look at it, then delete it yourself",
            folder.display()
        ),
        FolderState::Trusted => {
            settings::empty_folder(folder)?;
            std::fs::remove_dir(folder)
                .with_context(|| format!("removing {}", folder.display()))?;
            println!("removed {}", folder.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `C:\Program Files\Scout` as an elevated administrator creates it (Windows 11, a desktop PC).
    const PROGRAM_FILES_FOLDER: &str = "O:BAG:S-1-5-21-1-2-3-513D:AI(A;ID;FA;;;S-1-5-80-956008885-3418522649-\
        1831038044-1853292631-2271478464)(A;CIIOID;GA;;;S-1-5-80-956008885-3418522649-1831038044-1853292631-\
        2271478464)(A;ID;FA;;;SY)(A;OICIIOID;GA;;;SY)(A;ID;FA;;;BA)(A;OICIIOID;GA;;;BA)(A;ID;0x1200a9;;;BU)\
        (A;OICIIOID;GXGR;;;BU)(A;OICIIOID;GA;;;CO)(A;ID;0x1200a9;;;AC)(A;OICIIOID;GXGR;;;AC)";

    #[test]
    fn program_files_is_trusted() {
        assert_eq!(untrusted_writer(PROGRAM_FILES_FOLDER), None);
    }

    #[test]
    fn a_folder_others_can_write_is_refused() {
        // A folder under D:\, inheriting Authenticated Users' modify right from the drive's root.
        let d_drive = "O:S-1-5-21-1-2-3-1001D:AI(A;ID;FA;;;BA)(A;OICIIOID;GA;;;BA)(A;ID;FA;;;SY)\
            (A;OICIIOID;GA;;;SY)(A;ID;0x1301bf;;;AU)(A;OICIIOID;SDGXGWGR;;;AU)(A;ID;0x1200a9;;;BU)";
        assert!(untrusted_writer(d_drive).unwrap().contains("owned by"));
        let shared = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;BU)";
        assert!(untrusted_writer(shared).unwrap().contains("BU may write"));
        // Users may add files (a planted DLL beside the binary).
        let add_file = "O:BAD:P(A;;FA;;;SY)(A;;0x1200ab;;;BU)";
        assert!(untrusted_writer(add_file).is_some());
        let write_dac = "O:BAD:P(A;;FA;;;SY)(A;;WD;;;WD)";
        assert!(untrusted_writer(write_dac).is_some());
    }

    #[test]
    fn deny_and_inherit_only_entries_dont_count_and_unreadable_ones_refuse() {
        assert_eq!(
            untrusted_writer("O:SYD:P(A;;FA;;;SY)(D;;FA;;;BU)(A;OICIIO;GA;;;CO)"),
            None
        );
        assert!(untrusted_writer("O:SYD:P(A;;ZZ;;;BU)").is_some());
        assert!(untrusted_writer("O:SYD:NO_ACCESS_CONTROL").is_some());
        assert!(untrusted_writer("D:P(A;;FA;;;SY)").is_some());
        assert!(untrusted_writer("O:SYD:P(A;;FA)").is_some());
    }

    #[test]
    fn rights_strings() {
        assert_eq!(rights_mask("FA"), 0x1F_01FF);
        assert_eq!(rights_mask("GXGR"), 0xA000_0000);
        assert_eq!(rights_mask("0x1200a9") & WRITE_BITS, 0);
        assert_eq!(rights_mask("0x1301bf") & WRITE_BITS, 0x1_0116);
        assert_eq!(rights_mask("XYZ"), u32::MAX);
    }

    /// Review (index stage 3), High: install repaired an existing program folder and binary in place, so a
    /// handle the old owner kept could reopen them. Now a folder others may write is moved aside and a fresh one
    /// made with its security set, and the binary is written to a new file and renamed over the old one, so a
    /// link at either name is replaced, never followed. Needs an elevated process (to set the Administrators
    /// owner and make symlinks): `cargo test -p scout-index-service -- --ignored`.
    #[test]
    #[ignore = "sets owners and makes symlinks; needs an elevated process"]
    fn a_program_folder_others_can_write_is_moved_aside_and_links_are_replaced_not_followed() {
        let root = std::env::temp_dir().join(format!("scout-program-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim.txt");
        std::fs::write(&victim, "kept").unwrap();

        // A folder made the ordinary way inherits the temp folder's ACL, which lets others write.
        let folder = root.join("Scout");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(BINARY), "old").unwrap();
        assert!(untrusted_writer(&os::security_sddl(&folder).unwrap()).is_some());
        let Prepared::MovedAside(aside) =
            os::prepare_program_folder(&folder, &untrusted_writer).unwrap()
        else {
            panic!("a folder others may write should be moved aside");
        };
        assert_eq!(std::fs::read_to_string(aside.join(BINARY)).unwrap(), "old");
        assert_eq!(untrusted_writer(&os::security_sddl(&folder).unwrap()), None);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        assert_eq!(
            os::prepare_program_folder(&folder, &untrusted_writer).unwrap(),
            Prepared::Existing
        );

        // Links at the staging name and at the binary's name: both are replaced, the victim untouched.
        let source = root.join("new.exe");
        std::fs::write(&source, "new").unwrap();
        let (staged, target) = (folder.join(STAGED_BINARY), folder.join(BINARY));
        std::os::windows::fs::symlink_file(&victim, &staged).unwrap();
        std::os::windows::fs::symlink_file(&victim, &target).unwrap();
        os::write_program_file(&source, &staged).unwrap();
        os::replace_file(&staged, &target).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "kept");
        assert!(!std::fs::symlink_metadata(&target).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert!(!staged.exists());
        check_location(&target).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `uninstall --purge` on a planted junction removes the link only, leaves a folder that isn't admin-only
    /// alone, and deletes one the installer made. Needs `mklink` and an elevated process:
    /// `cargo test -p scout-index-service -- --ignored`.
    #[test]
    #[ignore = "makes a junction and sets owners; needs an elevated process"]
    fn purge_removes_a_link_not_its_target_and_leaves_an_untrusted_folder() {
        let root = std::env::temp_dir().join(format!("scout-purge-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let victim = root.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("kept.txt"), "kept").unwrap();

        // A junction where the folder belongs.
        let folder = root.join("Scout");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&folder)
            .arg(&victim)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        purge_settings_folder(&folder).unwrap();
        assert!(!folder.exists());
        assert_eq!(
            std::fs::read_to_string(victim.join("kept.txt")).unwrap(),
            "kept"
        );

        // A folder somebody else made: kept with its contents.
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("planted.txt"), "x").unwrap();
        purge_settings_folder(&folder).unwrap();
        assert!(folder.join("planted.txt").exists());
        std::fs::remove_dir_all(&folder).unwrap();

        // One the installer made: emptied and removed.
        os::prepare_admin_only_folder(&folder).unwrap();
        std::fs::write(folder.join("index.json"), "{}").unwrap();
        purge_settings_folder(&folder).unwrap();
        assert!(!folder.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
