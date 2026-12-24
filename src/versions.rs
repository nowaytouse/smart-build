//! Discovery is advisory. Only the running binary can attest its version.
use super::*;
use std::env;

fn binary(dir: PathBuf) -> Option<PathBuf> {
    if !dir.is_absolute() {
        return None;
    }
    let path = dir.join(format!("smart-build{}", env::consts::EXE_SUFFIX));
    let path = path.canonicalize().ok()?;
    check_executable(&path).ok()?;
    Some(path)
}

fn on_path() -> impl Iterator<Item = PathBuf> {
    env::var_os("PATH")
        .into_iter()
        .flat_map(|s| env::split_paths(&s).collect::<Vec<_>>())
        .filter_map(binary)
}

pub fn running_binary() -> std::io::Result<PathBuf> {
    env::current_exe()?.canonicalize()
}

pub fn source() -> &'static str {
    match (running_binary(), on_path().next()) {
        (Ok(exe), Some(path)) if exe == path => "PATH",
        (Ok(_), _) => "explicit",
        _ => "unavailable",
    }
}

pub fn path_differs() -> bool {
    on_path()
        .next()
        .zip(running_binary().ok())
        .is_some_and(|(first, current)| first != current)
}

#[derive(Serialize)]
pub struct Install {
    version: String,
    revision: Option<String>,
}

impl std::fmt::Display for Install {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.version)?;
        if let Some(revision) = &self.revision {
            write!(f, " ({revision})")?;
        }
        Ok(())
    }
}

pub fn conflict() -> Option<Install> {
    let installed = recorded_install(&running_binary().ok()?)?;
    (installed.version != env!("CARGO_PKG_VERSION")
        || installed
            .revision
            .as_deref()
            .is_some_and(|rev| rev != env!("SMART_BUILD_REVISION")))
    .then_some(installed)
}

fn recorded_install(path: &Path) -> Option<Install> {
    use std::io::Read;
    const LIMIT: u64 = 1024 * 1024;
    let dir = path.parent()?;
    if !dir.ends_with("bin") {
        return None;
    }
    let file = state_file(&dir.parent()?.join(".crates.toml")).ok()??;
    let mut text = String::new();
    if file.take(LIMIT + 1).read_to_string(&mut text).ok()? as u64 > LIMIT {
        return None;
    }
    let data: toml::Table = toml::from_str(&text).ok()?;
    let mut versions = data
        .get("v1")?
        .as_table()?
        .iter()
        .filter_map(|(key, bins)| {
            let version = key
                .strip_prefix("smart-build ")?
                .split_whitespace()
                .next()?;
            let name = path.file_name()?.to_str()?;
            (version.len() <= 64
                && version
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
                && bins.as_array()?.iter().any(|v| v.as_str() == Some(name)))
            .then_some((version, key))
        });
    let (version, key) = versions.next()?;
    // A git source may include credentials. Keep only its final commit ID.
    let revision = key
        .split_once(" (git+")
        .and_then(|(_, source)| source.strip_suffix(')')?.rsplit_once('#'))
        .map(|(_, rev)| rev)
        .filter(|rev| rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase);
    versions.next().is_none().then(|| Install {
        version: version.to_owned(),
        revision,
    })
}

pub fn show() -> Result<()> {
    let current = running_binary().ok();
    reportln!(
        "Running {} ({}) at {:?}",
        env!("CARGO_PKG_VERSION"),
        env!("SMART_BUILD_REVISION"),
        current.as_deref().unwrap_or(Path::new("?"))
    );
    let home = env::home_dir();
    let cargo = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|p| p.join(".cargo")));
    let local = home.and_then(|p| {
        let project = env::current_dir()
            .ok()?
            .file_name()?
            .to_str()?
            .to_lowercase();
        Some(p.join(".local/share").join(project).join("build-tools"))
    });
    let mut seen = std::collections::BTreeSet::new();
    let mut candidates = on_path().map(|p| ("PATH", p)).peekable();
    if let Some((_, path)) = candidates.peek() {
        reportln!("First absolute PATH match: {path:?}");
    }
    for (source, path) in candidates.chain(
        [("Cargo", cargo), ("project", local)]
            .into_iter()
            .filter_map(|(source, p)| binary(p?.join("bin")).map(|b| (source, b))),
    ) {
        if current.as_ref() == Some(&path) || !seen.insert(path.clone()) {
            continue;
        }
        let label = recorded_install(&path).map_or_else(|| "unavailable".into(), |r| r.to_string());
        reportln!("{source}: {path:?} (Cargo record: {label}, not executed)");
    }
    Ok(())
}
