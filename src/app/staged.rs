//! Only explicit previews have a removal receipt. Backups and retries never do.
use super::*;

const MARKER: &str = "preview.json";

fn proof(app: &Path, files: &Hashes) -> Result<String> {
    let name = app
        .parent()
        .and_then(Path::file_name)
        .context("invalid preview")?;
    retry::seal(&("preview", name), app, files)
}

pub(super) fn mark(app: &Path, files: &Hashes) -> Result<()> {
    persist(&app.with_file_name(MARKER), &proof(app, files)?)
}

fn checked(a: &Bundle, name: &str) -> Result<PathBuf> {
    let dir = recovery::private_candidate(name)?;
    let marker = dir.join(MARKER);
    ensure!(
        marker
            .symlink_metadata()
            .context("no readable preview receipt; ownership unproven")?
            .is_file(),
        "invalid preview receipt"
    );
    ensure!(
        fs::read_dir(&dir)?.count() == 2,
        "extra files in preview directory"
    );
    let dest = a.destination();
    let app = dir.join(&dest);
    let saved: String = serde_json::from_slice(&fs::read(&marker)?)?;
    ensure!(
        saved == proof(&app, &relocated(&app, &dest)?)?,
        "preview changed"
    );
    verify(&app)?;
    ensure!(
        guard::visibility(&app)? == "none_observed",
        "preview is running"
    );
    Ok(dir)
}

pub(crate) fn manage(a: &Bundle, remove: Option<&str>) -> Result<()> {
    if let Some(name) = remove {
        let dir = checked(a, name).context("refusing to remove unverified preview")?;
        fs::remove_dir_all(dir.join(a.destination()))?;
        fs::remove_file(dir.join(MARKER))?;
        fs::remove_dir(&dir)?;
        println!("Removed verified preview {name}");
        return Ok(());
    }
    let mut sizes = BTreeMap::<String, u64>::new();
    if Path::new(STATE).try_exists()? {
        for entry in WalkDir::new(STATE).follow_root_links(false).min_depth(1) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let first = entry
                    .path()
                    .strip_prefix(STATE)?
                    .iter()
                    .next()
                    .context("missing entry")?
                    .to_string_lossy();
                let group = if first.starts_with("candidate-") {
                    first.as_ref()
                } else if first.starts_with("swift-") {
                    "Swift checkpoints"
                } else {
                    "Other state"
                };
                *sizes.entry(group.into()).or_default() += entry.path().symlink_metadata()?.len();
            }
        }
    }
    reportln!(
        "{STATE}: {} logical bytes (excludes Cargo target)",
        sizes.values().sum::<u64>()
    );
    for (name, bytes) in sizes {
        let status = match name.as_str() {
            "Swift checkpoints" => "reused after fingerprint and image checks".into(),
            "Other state" => "receipts and recovery data; retained".into(),
            _ => match checked(a, &name) {
                Ok(_) => format!("(verified preview) smart-build --prune-staged {name}"),
                Err(error) => format!("(protected) {error}. Keep for manual review"),
            },
        };
        reportln!(
            "  {name}: {bytes} bytes ({:.1} MiB) {status}",
            bytes as f64 / 1048576.
        );
    }
    Ok(())
}
