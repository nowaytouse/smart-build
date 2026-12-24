//! Coordination with a cooperating macOS application and its detached writers.
use super::*;
use std::ffi::{CStr, OsStr};
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::time::{Duration, Instant};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Coordination {
    pub lock_directory: PathBuf,
    pub flock: Vec<String>,
    pub record_locks: Vec<String>,
    pub quit_notification: Option<String>,
}

fn home() -> Result<PathBuf> {
    // A test HOME or a shell override must not bypass a production writer.
    let mut buf = vec![0u8; 16384];
    let mut record = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    // SAFETY: getpwuid_r fills record and points into buf on success.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            record.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        )
    };
    ensure!(
        status == 0 && !result.is_null(),
        "cannot resolve user account for application locks"
    );
    let dir = unsafe { record.assume_init() }.pw_dir;
    ensure!(!dir.is_null(), "account has no home directory");
    let path = PathBuf::from(OsStr::from_bytes(unsafe { CStr::from_ptr(dir) }.to_bytes()));
    ensure!(path.is_absolute(), "invalid account home");
    Ok(path)
}

impl Coordination {
    pub fn validate(&self) -> Result<()> {
        if !self.flock.is_empty() || !self.record_locks.is_empty() {
            relative(&self.lock_directory)?;
            ensure!(
                self.lock_directory.components().count() >= 2,
                "lock directory must be below a private application directory"
            );
            for name in self.flock.iter().chain(&self.record_locks) {
                component(name)?;
            }
        }
        if let Some(prefix) = &self.quit_notification {
            ensure!(
                !prefix.is_empty()
                    && prefix
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "invalid idle notification prefix"
            );
        }
        Ok(())
    }
    pub fn acquire(&self) -> Result<Vec<fs::File>> {
        self.validate()?;
        if self.flock.is_empty() && self.record_locks.is_empty() {
            return Ok(Vec::new());
        }
        self.acquire_at(&home()?)
    }

    fn acquire_at(&self, home: &Path) -> Result<Vec<fs::File>> {
        let uid = unsafe { libc::getuid() };
        let mut dir = home.to_owned();
        let count = self.lock_directory.components().count();
        for (i, part) in self.lock_directory.components().enumerate() {
            dir.push(part);
            if !dir.try_exists()? {
                fs::DirBuilder::new().mode(0o700).create(&dir)?;
            }
            let m = dir.symlink_metadata()?;
            ensure!(
                m.is_dir() && m.uid() == uid && (i + 2 < count || m.mode() & 0o077 == 0),
                "unsafe application lock directory: {}",
                dir.display()
            );
        }
        let mut held = Vec::new();
        for (names, record) in [(&self.flock, false), (&self.record_locks, true)] {
            for name in names {
                let path = dir.join(name);
                let file = fs::File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .mode(0o600)
                    .open(&path)?;
                let m = file.metadata()?;
                ensure!(
                    m.is_file() && m.uid() == uid && m.mode() & 0o077 == 0 && m.nlink() == 1,
                    "unsafe application lock: {name}"
                );
                if record {
                    // SAFETY: valid whole-file write lock, held until this file closes.
                    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
                    lock.l_type = libc::F_WRLCK as _;
                    lock.l_whence = libc::SEEK_SET as _;
                    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } != 0 {
                        return Err(std::io::Error::last_os_error())
                            .with_context(|| format!("cannot lock {name}; deployment deferred"));
                    }
                } else {
                    file.try_lock()
                        .with_context(|| format!("cannot lock {name}; deployment deferred"))?;
                }
                let current = path.symlink_metadata()?;
                ensure!(
                    m.dev() == current.dev() && m.ino() == current.ino(),
                    "lock changed: {name}"
                );
                held.push(file);
            }
        }
        Ok(held)
    }
}

// Only one compiler group per user takes the full budget. Other projects
// keep making progress and reassess at the next compiler invocation.
pub fn compiler_jobs(requested: Option<NonZeroUsize>) -> (progress::Budget, Vec<fs::File>) {
    let slot = Coordination {
        lock_directory: "Library/Caches/nowaytouse.smart-build/parallelism".into(),
        flock: vec!["compiler.lock".into()],
        ..Coordination::default()
    };
    let held = match slot.acquire() {
        Ok(held) => held,
        Err(error) => {
            if !matches!(
                error.downcast_ref::<std::fs::TryLockError>(),
                Some(std::fs::TryLockError::WouldBlock)
            ) {
                diagnostic!("Compiler coordination unavailable: {error:#}");
            }
            Vec::new()
        }
    };
    let pressure = Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.memorystatus_vm_pressure_level"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok()?.trim().parse().ok());
    let decision = budget(requested, !held.is_empty(), pressure);
    if let Some(limit) = decision.effective
        && decision.effective != requested
    {
        diagnostic!("Compiler jobs limited to {limit} ({})", decision.reason);
    }
    (decision, held)
}

fn budget(
    requested: Option<NonZeroUsize>,
    exclusive: bool,
    pressure: Option<u8>,
) -> progress::Budget {
    use progress::Limit;
    let (effective, reason) = match (exclusive, pressure) {
        (false, _) => (Some(NonZeroUsize::MIN), Limit::SharedSlotUnavailable),
        (_, Some(4)) => (Some(NonZeroUsize::MIN), Limit::MemoryPressure),
        (_, Some(2)) => (
            NonZeroUsize::new(requested.unwrap_or(NonZeroUsize::MIN).get().div_ceil(2)),
            Limit::MemoryPressure,
        ),
        _ => (requested, Limit::None),
    };
    progress::Budget {
        requested,
        effective,
        reason,
    }
}

#[test]
fn compiler_pressure_only_reduces_parallelism() {
    let jobs = NonZeroUsize::new;
    assert_eq!(budget(jobs(5), true, Some(1)).effective, jobs(5));
    assert_eq!(budget(jobs(5), true, Some(2)).effective, jobs(3));
    assert_eq!(budget(jobs(1), true, Some(2)).effective, jobs(1));
    assert_eq!(budget(jobs(5), true, Some(4)).effective, jobs(1));
    assert_eq!(budget(jobs(5), false, None).effective, jobs(1));
    assert_eq!(budget(None, true, None).effective, None);
    let half = budget(jobs(4), true, Some(2));
    assert_eq!(half.effective, jobs(2));
    assert_eq!(half.reason, progress::Limit::MemoryPressure);
    assert_eq!(
        budget(jobs(4), false, None).reason,
        progress::Limit::SharedSlotUnavailable
    );
}

fn active_processes(root: &Path) -> Result<Vec<(i32, PathBuf)>> {
    // SAFETY: null requests the count. Both subsequent buffers are sized in bytes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    ensure!(count > 0, "could not enumerate processes");
    let mut pids = vec![0i32; count as usize + 256];
    let size = std::mem::size_of_val(pids.as_slice()).try_into()?;
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    ensure!(
        n > 0 && (n as usize) < pids.len(),
        "incomplete process list"
    );
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let mut found = Vec::new();
    for &pid in &pids[..n as usize] {
        let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        if len <= 0 {
            continue;
        }
        let exe = Path::new(OsStr::from_bytes(&buf[..len as usize]));
        let resolved = exe.canonicalize().unwrap_or_else(|_| exe.to_owned());
        if resolved.starts_with(root) || exe.starts_with(root) {
            found.push((pid, resolved));
        }
    }
    Ok(found)
}

/// Observing a path does not identify the code already loaded by a process.
pub fn visibility(path: &Path) -> Result<&'static str> {
    Ok(if active_processes(&path.canonicalize()?)?.is_empty() {
        "none_observed"
    } else {
        "process_observed"
    })
}

pub fn idle(path: &Path, app: &Bundle) -> Result<()> {
    let root = path.canonicalize()?;
    let host = root.join("Contents/MacOS").join(app.executable());
    let mut notified = std::collections::HashSet::new();
    let start = Instant::now();
    loop {
        let active = active_processes(&root)?;
        if active.is_empty() {
            return Ok(());
        }
        let prefix = app
            .coordination
            .quit_notification
            .as_ref()
            .context("app or helper running; deployment deferred")?;
        ensure!(
            active.iter().all(|(_, exe)| exe == &host),
            "helper running; deployment deferred"
        );
        ensure!(
            start.elapsed() < Duration::from_secs(8),
            "app busy or did not quit; deployment deferred"
        );
        for (pid, _) in active {
            if notified.insert(pid) {
                let status = Command::new("/usr/bin/notifyutil")
                    .arg("-p")
                    .arg(format!("{prefix}.{pid}"))
                    .status()?;
                ensure!(status.success(), "cannot request idle exit");
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An overlapping spawn can briefly inherit the open file before close-on-exec.
    static SPAWN_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn compiler_slot_is_released_between_commands() -> Result<()> {
        let _guard = SPAWN_GUARD.lock().unwrap();
        let home = tempfile::tempdir()?;
        let cfg = Coordination {
            lock_directory: "build/parallelism".into(),
            flock: vec!["compiler.lock".into()],
            ..Default::default()
        };
        let first = cfg.acquire_at(home.path())?;
        let second = cfg.acquire_at(home.path()).unwrap_err();
        assert!(matches!(
            second.downcast_ref::<fs::TryLockError>(),
            Some(fs::TryLockError::WouldBlock)
        ));
        drop(first);
        assert_eq!(cfg.acquire_at(home.path())?.len(), 1);
        Ok(())
    }

    #[test]
    fn locks_exclude_active_tasks_and_reject_symlinks() -> Result<()> {
        let home = tempfile::tempdir()?;
        let cfg = Coordination {
            lock_directory: "app/locks".into(),
            flock: vec!["task".into()],
            record_locks: vec!["writer".into()],
            ..Default::default()
        };
        let locks = cfg.acquire_at(home.path())?;
        assert!(cfg.acquire_at(home.path()).is_err());
        drop(locks);
        let path = home.path().join("app/locks/writer");
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink("task", path)?;
        assert!(cfg.acquire_at(home.path()).is_err());
        Ok(())
    }

    #[test]
    fn detached_writer_blocks_another_process() -> Result<()> {
        let _guard = SPAWN_GUARD.lock().unwrap();
        const CHILD: &str = "SMART_BUILD_TEST_LOCK_HOME";
        let cfg = Coordination {
            lock_directory: "app/locks".into(),
            record_locks: vec!["writer".into()],
            ..Default::default()
        };
        if let Some(path) = std::env::var_os(CHILD) {
            let acquired = cfg.acquire_at(Path::new(&path)).is_ok();
            assert_eq!(acquired, std::env::var_os("TEST_EXPECT_UNLOCKED").is_some());
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let locks = cfg.acquire_at(temp.path())?;
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.env(CHILD, temp.path())
            .env_remove("TEST_EXPECT_UNLOCKED")
            .args([
                "--exact",
                "guard::tests::detached_writer_blocks_another_process",
            ]);
        assert!(cmd.status()?.success());
        drop(locks);
        assert!(cmd.env("TEST_EXPECT_UNLOCKED", "1").status()?.success());
        Ok(())
    }
}
