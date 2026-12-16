//! Reconcile an interrupted atomic exchange using the same file evidence as publication.
use super::*;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    candidate: String,
    previous: Option<Hashes>,
    next: Hashes,
}

fn marker(a: &Bundle) -> PathBuf {
    Path::new(STATE).join(format!("pending-{}.json", a.name))
}

pub(super) fn prepare(
    a: &Bundle,
    dir: &Path,
    previous: &Option<Hashes>,
    next: &Hashes,
) -> Result<()> {
    let journal = Journal {
        candidate: dir
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid candidate")?
            .into(),
        previous: previous.clone(),
        next: next.clone(),
    };
    fs::File::open(dir)?.sync_all()?;
    persist(&marker(a), &journal)?;
    fs::File::open(STATE)?.sync_all()?;
    Ok(())
}

pub(super) fn finish(a: &Bundle, dir: &Path) -> Result<()> {
    // Persist the receipt and destination rename before retiring the intent.
    fs::File::open(STATE)?.sync_all()?;
    fs::File::open(".")?.sync_all()?;
    if dir.try_exists()? {
        ensure!(
            dir.symlink_metadata()?.is_dir(),
            "invalid candidate directory"
        );
        fs::File::open(dir)?.sync_all()?;
    }
    fs::remove_file(marker(a))?;
    Ok(())
}

fn contents(path: &Path, dest: &Path) -> Result<Option<Hashes>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(m) => {
            ensure!(m.is_dir(), "unexpected bundle at {}", path.display());
            Ok(Some(relocated(path, dest)?))
        }
    }
}

pub(super) fn candidate_dir(name: &str) -> Result<PathBuf> {
    ensure!(
        name.strip_prefix("candidate-")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric())),
        "invalid candidate directory"
    );
    Ok(Path::new(STATE).join(name))
}

pub(super) fn private_candidate(name: &str) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let dir = candidate_dir(name)?;
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::getuid() },
        "invalid private staging directory"
    );
    Ok(dir)
}

pub(crate) fn reconcile(a: &Bundle, receipt: Option<&Receipt>, inspect_only: bool) -> Result<()> {
    let path = marker(a);
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(m) => ensure!(m.is_file(), "invalid publication journal"),
    }
    ensure!(
        !inspect_only,
        "interrupted publication at {}. Run a normal build to reconcile it",
        path.display()
    );
    let job: Journal =
        serde_json::from_slice(&fs::read(&path)?).context("invalid publication journal")?;
    let dir = candidate_dir(&job.candidate)?;
    let dest = PathBuf::from(format!("{}.app", a.name));
    let staged = dir.join(&dest);
    let _locks = a.coordination.acquire()?;
    let live = contents(&dest, &dest)?;
    let recorded = receipt.map(|r| recorded_files(&dest, r));
    if live.as_ref() == Some(&job.next) && recorded == live {
        verify_at(a, receipt.context("missing publication receipt")?, &dest)?;
        println!("Recovered committed publication: {}", dest.display());
    } else if live == job.previous {
        println!("Previous installation is intact: {}", dest.display());
    } else {
        ensure!(
            live.as_ref() == Some(&job.next)
                && dir.symlink_metadata()?.is_dir()
                && contents(&staged, &dest)? == job.previous
                && (recorded.is_none() || job.previous.is_none() || recorded == job.previous),
            "interrupted publication has conflicting files. Preserved {} and {}",
            dest.display(),
            dir.display()
        );
        guard::idle(&dest, a)?;
        ensure!(
            contents(&dest, &dest)? == live,
            "app changed during recovery"
        );
        if let Some(previous) = job.previous {
            verify(&staged)?;
            publish_app_bundle(&staged, &dest, true, |restored| {
                ensure!(
                    snapshot([restored.to_owned()])? == previous,
                    "previous app changed"
                );
                verify(restored)
            })?;
        } else {
            publish_app_bundle(&dest, &staged, false, |withdrawn| {
                ensure!(
                    relocated(withdrawn, &dest)? == job.next,
                    "withdrawn candidate changed"
                );
                Ok(())
            })?;
        }
        println!("Rolled back interrupted publication: {}", dest.display());
    }
    finish(a, &dir)?;
    if dir.try_exists()? {
        println!("Recovery directory retained: {}", dir.display());
    }
    Ok(())
}
