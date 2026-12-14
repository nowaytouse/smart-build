use anyhow::{Context, Result};
use std::{fs, path::Path};
pub fn publish_app_bundle(
    staged: &Path,
    destination: &Path,
    replacing: bool,
    verify_published: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    match destination.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(!replacing, "app disappeared before publication");
            #[cfg(target_os = "macos")]
            let result = rename_bundle(staged, destination, libc::RENAME_EXCL);
            #[cfg(not(target_os = "macos"))]
            let result = fs::rename(staged, destination);
            result
                .with_context(|| format!("publish signed App bundle {}", destination.display()))?;
            if let Err(error) = verify_published(destination) {
                fs::rename(destination, staged).with_context(|| {
                    format!("withdraw App bundle after publication failure: {error:#}")
                })?;
                return Err(error);
            }
        }
        Err(error) => return Err(error).context("inspect current App bundle"),
        Ok(metadata) => {
            anyhow::ensure!(
                replacing && metadata.is_dir(),
                "App destination is not a real directory: {}",
                destination.display()
            );
            swap_app_bundles(staged, destination)
                .context("exchange staged and current App bundles")?;
            // The private staging directory owns the previous bundle until post-publication verification succeeds.
            if let Err(error) = verify_published(destination) {
                swap_app_bundles(staged, destination).with_context(|| {
                    format!("restore previous App bundle after publication failure: {error:#}")
                })?;
                return Err(error);
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn swap_app_bundles(left: &Path, right: &Path) -> std::io::Result<()> {
    rename_bundle(left, right, libc::RENAME_SWAP)
}

#[cfg(target_os = "macos")]
fn rename_bundle(left: &Path, right: &Path, flags: libc::c_uint) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let left = std::ffi::CString::new(left.as_os_str().as_bytes())?;
    let right = std::ffi::CString::new(right.as_os_str().as_bytes())?;
    // SAFETY: the two C strings stay alive throughout renameatx_np.
    let result = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            left.as_ptr(),
            libc::AT_FDCWD,
            right.as_ptr(),
            flags,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn swap_app_bundles(_left: &Path, _right: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic replacement of an existing macOS App bundle requires macOS",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_verification_withdraws_first_install() {
        let tmp = tempfile::tempdir().unwrap();
        let candidate = tmp.path().join("new");
        let dest = tmp.path().join("live");
        fs::create_dir(&candidate).unwrap();
        assert!(publish_app_bundle(&candidate, &dest, false, |_| anyhow::bail!("reject")).is_err());
        assert!(candidate.is_dir() && !dest.exists());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn failed_verification_restores_old_app() {
        let tmp = tempfile::tempdir().unwrap();
        let candidate = tmp.path().join("new");
        let dest = tmp.path().join("live");
        fs::create_dir(&candidate).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("old"), "previous").unwrap();
        fs::write(candidate.join("new"), "candidate").unwrap();
        assert!(
            publish_app_bundle(&candidate, &dest, true, |path| {
                assert!(path.join("new").exists());
                anyhow::bail!("reject")
            })
            .is_err()
        );
        assert!(candidate.join("new").exists() && dest.join("old").exists());
    }
}
