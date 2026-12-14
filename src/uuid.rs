use std::{path::Path, process::Command};
pub fn macho_image_ids(path: &Path) -> Option<Vec<String>> {
    let output = Command::new("/usr/bin/dwarfdump")
        .arg("--uuid")
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut identities = String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .map(|line| {
            let parts = line.strip_prefix("UUID: ")?;
            let (uuid, rest) = parts.split_once(" (")?;
            let (architecture, _) = rest.split_once(") ")?;
            Some(format!("{uuid} {architecture}"))
        })
        .collect::<Option<Vec<_>>>()?;
    identities.sort_unstable();
    (!identities.is_empty()).then_some(identities)
}
