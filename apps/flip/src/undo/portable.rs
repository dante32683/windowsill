use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
pub fn security(file: &File) -> Result<Vec<u8>> {
    Ok(file.metadata()?.permissions().mode().to_le_bytes().to_vec())
}
pub fn apply_security(file: &File, data: &[u8]) -> Result<()> {
    file.set_permissions(fs::Permissions::from_mode(u32::from_le_bytes(
        data.try_into()?,
    )))?;
    Ok(())
}
pub fn make_private(file: &File) -> Result<()> {
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(())
}
pub fn created(_file: &File) -> Result<u64> {
    Ok(0)
}
pub fn changed(file: &File) -> Result<i64> {
    Ok(file.metadata()?.ctime_nsec())
}
pub fn protected(path: &Path) -> Result<File> {
    Ok(File::open(path)?)
}
pub fn rename(_file: &File, from: &Path, to: &Path) -> Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)?;
    Ok(())
}
pub fn identity(file: &File) -> Result<Identity> {
    let m = file.metadata()?;
    Ok(Identity(format!("{:016x}-{:032x}", m.dev(), m.ino())))
}
pub fn check_regular(path: &Path, file: &File) -> Result<()> {
    ensure!(
        !fs::symlink_metadata(path)?.is_symlink() && file.metadata()?.nlink() == 1,
        "links are not converted"
    );
    Ok(())
}
pub fn volume(path: &Path) -> Result<PathBuf> {
    let mut p = path.to_path_buf();
    let dev = fs::metadata(&p)?.dev();
    while let Some(parent) = p.parent() {
        if fs::metadata(parent)?.dev() != dev {
            break;
        }
        p = parent.into();
    }
    Ok(p)
}
/// Mount points can't be listed portably; the portable build only finds a store through `StoreOptions::root`.
pub fn volumes() -> Vec<PathBuf> {
    Vec::new()
}
pub fn sid() -> Result<String> {
    Ok(std::env::var("USER").unwrap_or_else(|_| "user".into()))
}
pub fn private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::create_dir(path)?;
    }
    ensure!(
        !fs::symlink_metadata(path)?.is_symlink(),
        "undo store must not be a link"
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn delete_owned(_file: &File, path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    Ok(())
}
