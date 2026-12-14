//! Check the image Cargo actually produced, without running cross-compiled code.
use super::*;
use object::{
    Architecture as Arch, BinaryFormat as Format, FileKind, Object, ObjectKind, ReadCache, ReadRef,
    read::macho::{FatArch, MachOFatFile32, MachOFatFile64},
};
use std::collections::HashSet;

pub const HOST: &str = env!("BUILD_TARGET");

pub fn cargo_target(explicit: Option<&str>) -> Result<String> {
    if let Some(target) = explicit {
        return Ok(target.into());
    }
    match std::env::var("CARGO_BUILD_TARGET") {
        Ok(target) => Ok(target),
        Err(std::env::VarError::NotPresent) => Ok(HOST.into()),
        Err(e) => Err(e.into()),
    }
}

fn expected(target: &str) -> Result<(Format, Arch)> {
    let format = if target.ends_with("-apple-darwin") {
        Format::MachO
    } else if target.contains("-windows-") {
        Format::Pe
    } else if target.contains("-linux") || target.contains("-freebsd") {
        Format::Elf
    } else {
        anyhow::bail!("unsupported native target {target}")
    };
    let arch = match target.split('-').next().unwrap_or_default() {
        "aarch64" | "arm64" | "arm64ec" => Arch::Aarch64,
        "i586" | "i686" => Arch::I386,
        "x86_64" | "x86_64h" => Arch::X86_64,
        "arm" | "armv7" | "thumbv7a" => Arch::Arm,
        "riscv64gc" => Arch::Riscv64,
        "powerpc64" | "powerpc64le" => Arch::PowerPc64,
        "s390x" => Arch::S390x,
        "loongarch64" => Arch::LoongArch64,
        _ => anyhow::bail!("unsupported architecture for {target}"),
    };
    Ok((format, arch))
}

fn thin<'a>(data: impl ReadRef<'a>, format: Format, arch: Arch, library: bool) -> Result<()> {
    let file = object::File::parse(data)?;
    ensure!(
        file.format() == format && file.architecture() == arch && arch != Arch::Unknown,
        "expected {format:?}/{arch:?}, found {:?}/{:?}",
        file.format(),
        file.architecture()
    );
    // Position-independent ELF executables use ET_DYN.
    let executable = file.kind() == ObjectKind::Executable
        || (format == Format::Elf && file.kind() == ObjectKind::Dynamic && file.entry() != 0);
    ensure!(
        if library {
            file.kind() == ObjectKind::Dynamic
        } else {
            executable
        },
        "unexpected binary kind {:?}",
        file.kind()
    );
    Ok(())
}

fn universal(
    cache: &ReadCache<fs::File>,
    arches: &[impl FatArch],
    required: Arch,
    library: bool,
) -> Result<()> {
    let mut seen = HashSet::new();
    let header_end =
        (std::mem::size_of::<object::macho::FatHeader>() + std::mem::size_of_val(arches)) as u64;
    let mut ranges = Vec::new();
    let length = cache
        .len()
        .map_err(|_| anyhow::anyhow!("read Mach-O size"))?;
    for slice in arches {
        let arch = slice.architecture();
        ensure!(seen.insert(arch), "duplicate Mach-O architecture {arch:?}");
        let (offset, size) = slice.file_range();
        let end = offset.checked_add(size).context("Mach-O slice overflow")?;
        ensure!(
            size > 0
                && offset >= header_end
                && end <= length
                && ranges.iter().all(|&(lo, hi)| end <= lo || offset >= hi),
            "invalid or overlapping Mach-O slice"
        );
        ranges.push((offset, end));
        thin(cache.range(offset, size), Format::MachO, arch, library)?;
    }
    ensure!(
        seen.contains(&required),
        "missing Mach-O architecture {required:?}"
    );
    Ok(())
}

pub fn verify(path: &Path, target: &str, library: bool) -> Result<()> {
    let inspect = || -> Result<()> {
        ensure!(
            path.symlink_metadata()?.is_file(),
            "expected regular binary"
        );
        let (format, arch) = expected(target)?;
        let cache = ReadCache::new(fs::File::open(path)?);
        match FileKind::parse(&cache)? {
            FileKind::MachOFat32 if format == Format::MachO => universal(
                &cache,
                MachOFatFile32::parse(&cache)?.arches(),
                arch,
                library,
            ),
            FileKind::MachOFat64 if format == Format::MachO => universal(
                &cache,
                MachOFatFile64::parse(&cache)?.arches(),
                arch,
                library,
            ),
            _ => thin(&cache, format, arch, library),
        }
    };
    inspect().with_context(|| format!("verify native image {} for {target}", path.display()))
}
