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

fn recorded_version(path: &Path) -> Option<String> {
    let dir = path.parent()?;
    if !dir.ends_with("bin") {
        return None;
    }
    let file = dir.parent()?.join(".crates.toml");
    let meta = file.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let data: toml::Table = toml::from_str(&fs::read_to_string(file).ok()?).ok()?;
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
            .then_some(version)
        });
    let version = versions.next()?;
    versions.next().is_none().then(|| version.to_owned())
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
        let label = recorded_version(&path).unwrap_or_else(|| "unavailable".into());
        reportln!("{source}: {path:?} (Cargo record: {label}, not executed)");
    }
    Ok(())
}
