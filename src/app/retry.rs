//! A short-lived proof for the last signed candidate that could not be installed.
use super::*;
use std::time::{Duration, SystemTime};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ticket {
    candidate: String,
    checked: SystemTime,
    seal: String,
}

fn path(a: &Bundle) -> PathBuf {
    Path::new(STATE).join(format!("retry-{}.json", a.name))
}

pub(super) fn context(
    origin: &provenance::Origin,
    previous: &Option<Hashes>,
    products: &Hashes,
) -> Result<String> {
    ensure!(
        origin.supports_retry(!products.is_empty()),
        "incomplete toolchain evidence"
    );
    let builder = hash_file(&std::env::current_exe()?.canonicalize()?)?;
    let os = Command::new("/usr/bin/sw_vers")
        .arg("-buildVersion")
        .output()?;
    ensure!(os.status.success(), "cannot identify deployment OS");
    let bytes = serde_json::to_vec(&(origin, previous, products, builder, os.stdout))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

pub(super) fn seal(context: &impl Serialize, app: &Path, files: &Hashes) -> Result<String> {
    let mut modes = BTreeMap::new();
    for entry in WalkDir::new(app).follow_root_links(false) {
        let entry = entry?;
        ensure!(
            entry.file_type().is_dir() || entry.file_type().is_file(),
            "unexpected bundle entry"
        );
        modes.insert(
            entry.path().strip_prefix(app)?.to_owned(),
            entry.path().symlink_metadata()?.permissions().mode(),
        );
    }
    let bytes = serde_json::to_vec(&(context, files, modes))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

pub(super) fn remember(
    a: &Bundle,
    app: &Path,
    context: &str,
    checked: SystemTime,
    files: &Hashes,
) -> Result<()> {
    let candidate = app
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .context("invalid staging directory")?
        .to_owned();
    persist(
        &path(a),
        &Ticket {
            seal: seal(&(context, checked, &candidate), app, files)?,
            candidate,
            checked,
        },
    )
}

pub(super) fn restore(
    a: &Bundle,
    target: &Path,
    context: &str,
) -> Result<Option<(SystemTime, Hashes)>> {
    let file = path(a);
    if !file.try_exists()? {
        return Ok(None);
    }
    ensure!(file.symlink_metadata()?.is_file(), "invalid retry record");
    let proof: Ticket = serde_json::from_slice(&fs::read(file)?)?;
    ensure!(
        proof.checked.elapsed()? < Duration::from_secs(3600),
        "candidate proof expired"
    );
    let dir = recovery::private_candidate(&proof.candidate)?;
    let dest = a.destination();
    let source = dir.join(&dest);
    let files = relocated(&source, &dest)?;
    ensure!(
        seal(&(context, proof.checked, &proof.candidate), &source, &files)? == proof.seal,
        "candidate or build context changed"
    );
    verify(&source)?;
    fs::rename(&source, target)?;
    let _ = fs::remove_dir(&dir); // Only remove an empty staging directory.
    ensure!(
        seal(&(context, proof.checked, &proof.candidate), target, &files)? == proof.seal,
        "candidate permissions changed during recovery"
    );
    Ok(Some((proof.checked, files)))
}

pub(super) fn retire(a: &Bundle) {
    if let Err(err) = fs::remove_file(path(a))
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("Warning: could not retire candidate proof: {err}");
    }
}
