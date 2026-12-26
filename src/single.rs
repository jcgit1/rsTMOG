//! Single-instance guard for the GUI: one rsTMOG window per user session.
//!
//! A plain `flock(LOCK_EX | LOCK_NB)` on a per-user lock file is the
//! arbiter — the kernel releases it automatically when the holder exits,
//! so a crashed instance never wedges future launches. The file carries
//! `pid\nstarttime` so a second launch can (a) verify the holder is the
//! same process it claims (starttime = /proc/[pid]/stat field 22, the
//! pid-reuse guard used throughout tmog-core) and (b) signal it.
//!
//! Focus policy lives in the GUI: a second launch sends `SIGUSR1` and
//! exits; the running instance's repaint loop notices and asks the
//! compositor to show/focus its window (the app-internal path — Wayland
//! forbids raising another app's window from outside).

use std::path::{Path, PathBuf};

/// Raw lock guard: holds the flock by owning the fd; dropping closes it
/// and releases the lock. The inner File is never read — ownership is
/// the whole point.
#[allow(dead_code)]
pub struct LockFile(std::fs::File);

/// Outcome of trying to become the single instance.
pub enum Acquisition {
    /// We hold the lock; keep the value alive for the process lifetime.
    Acquired(LockFile),
    /// Another live instance holds it. `holder` (pid, start time) is advisory (read
    /// from the lock file; may be stale) and only feeds the message.
    Running { holder: Option<(u32, u64)> },
    /// The lock file cannot be used, which says nothing about another
    /// instance: open the window without the guard.
    Unavailable(std::io::Error),
}

/// Where the lock lives: `$XDG_RUNTIME_DIR/rstmog.lock`. Without that
/// variable, logind's `/run/user/<uid>`, else a private directory under the
/// temporary one. None when there is no directory that only we can use: in a
/// shared one, anyone could make the file first and lock us out.
pub fn lock_path() -> Option<PathBuf> {
    let uid = uid();
    let dir = lock_dir(
        std::env::var_os("XDG_RUNTIME_DIR"),
        &PathBuf::from(format!("/run/user/{uid}")),
        &std::env::temp_dir(),
        uid,
    );
    dir.map(|d| d.join("rstmog.lock"))
}

fn lock_dir(
    session: Option<std::ffi::OsString>,
    run_user: &Path,
    temp: &Path,
    uid: u32,
) -> Option<PathBuf> {
    if let Some(dir) = session.filter(|d| !d.is_empty()).map(PathBuf::from)
        && dir.is_dir()
    {
        return Some(dir);
    }
    if is_private(run_user, uid) {
        return Some(run_user.to_path_buf());
    }
    let own = temp.join(format!("rstmog-{uid}"));
    private_dir(&own, uid).then_some(own)
}

/// Make `dir` if it is missing. True when only `uid` can use it.
fn private_dir(dir: &Path, uid: u32) -> bool {
    use std::os::unix::fs::DirBuilderExt;
    // an error here is usually "exists", and the check covers the rest
    let _ = std::fs::DirBuilder::new().mode(0o700).create(dir);
    is_private(dir, uid)
}

fn is_private(dir: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    // not followed: a link could be pointed elsewhere after the check
    std::fs::symlink_metadata(dir)
        .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
}

/// getuid via libc FFI (no libc crate; same pattern as netdev.rs)
fn uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: no arguments, cannot fail.
    unsafe { getuid() }
}

/// Try to take the instance lock. flock is the arbiter: a dead holder's
/// lock is gone with its fd, so contention here always means a live
/// holder — its recorded pid is reported for the user message.
pub fn acquire(path: &Path) -> Acquisition {
    match try_acquire(path) {
        Ok(lock) => Acquisition::Acquired(lock),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Acquisition::Running {
            holder: read_holder(path),
        },
        Err(e) => Acquisition::Unavailable(e),
    }
}

fn try_acquire(path: &Path) -> std::io::Result<LockFile> {
    // create with 0600: the lock file names a pid — not world content
    #[allow(unused_imports)]
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    unsafe extern "C" {
        fn flock(fd: i32, op: i32) -> i32;
    }
    // keep the fd alive across the call; File owns it afterwards
    let fd = {
        use std::os::unix::io::AsRawFd;
        file.as_raw_fd()
    };
    // SAFETY: `file` is open for the whole call; no memory is passed.
    if unsafe { flock(fd, LOCK_EX | LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // We hold it — stamp our identity. write(2) via std::fs::File's own
    // fd (no buffered writer; std Write for File is unbuffered), so a
    // half-written line can't poison the next launch's holder check.
    let text = format!("{}\n{}\n", std::process::id(), self_starttime());
    {
        use std::io::Write;
        let mut f = &file;
        let _ = f.write_all(text.as_bytes());
    }
    Ok(LockFile(file))
}

/// Parse `pid\nstarttime` from the lock file.
pub fn read_holder(path: &Path) -> Option<(u32, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let pid = lines.next()?.trim().parse::<u32>().ok()?;
    // a missing/garbage starttime means the stamp half-failed: trust the
    // pid (flock already proved the holder is live when we got here)
    let starttime = lines
        .next()
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or(0);
    if pid == 0 {
        return None;
    }
    Some((pid, starttime))
}

/// starttime (field 22) of the current process.
fn self_starttime() -> u64 {
    field22_of(std::process::id())
}

fn field22_of(pid: u32) -> u64 {
    let path = format!("/proc/{pid}/stat");
    let text = tmog_core::fs::read_to_string(Path::new(&path)).unwrap_or_default();
    // comm (field 2) can contain spaces and parens: skip past the last ')'
    let rest = match text.rfind(')') {
        Some(i) => &text[i + 1..],
        None => return 0,
    };
    // fields after comm start at 3; field 22 is index 19 in the remainder
    rest.split_whitespace()
        .nth(19)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// True if `pid` still exists AND still has `starttime` — the holder is
/// provably the same process that wrote the lock. Not used on the fast
/// path (flock already proves liveness); kept for diagnostics/tests.
#[allow(dead_code)]
pub fn holder_alive(pid: u32, starttime: u64) -> bool {
    if std::fs::metadata(format!("/proc/{pid}")).is_err() {
        return false;
    }
    // starttime 0 in the lock means the stamp failed back then; trust
    // /proc existence alone rather than refusing to report a holder
    starttime == 0 || field22_of(pid) == starttime
}

/// Ask the running instance to surface its window. SIGUSR1 is our
/// private ping (the GUI installs the handler), but it ends any program
/// that does not expect it, so it goes only to the exact process that
/// signed the lock: the file still names the previous holder until a new
/// one has signed. False is non-fatal; the caller then just reports that an
/// instance is running.
pub fn request_surface(pid: u32, starttime: u64) -> bool {
    let holder = tmog_core::actions::ProcRef { pid, starttime };
    tmog_core::actions::signal_ref(holder, libc::SIGUSR1).ok
}

/// Install the SIGUSR1 handler. SA_RESTART so signals arriving during the
/// sampler's /proc reads don't turn into EINTR churn (the repaint loop
/// polls `surface_requested` anyway). Async-signal-safe handler: one
/// atomic store.
///
/// Call before [`acquire`]: until there is a handler the signal ends the
/// process, and another launch may send it as soon as the lock is held.
pub fn install_surface_handler() {
    extern "C" fn on_usr1(_sig: i32) {
        FLAG.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    // libc's struct rather than one written here: its field order differs
    // between C libraries and from the kernel's own
    // SAFETY: all zeroes is a valid sigaction (no flags, empty mask), and
    // the handler only stores to an atomic
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = on_usr1 as extern "C" fn(i32) as usize;
        act.sa_flags = libc::SA_RESTART;
        // failure just means a second launch cannot focus us (it still
        // exits quietly), so don't abort startup
        libc::sigaction(libc::SIGUSR1, &act, std::ptr::null_mut());
    }
}

static FLAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True (once) after a SIGUSR1 arrived, clearing the flag.
pub fn surface_requested() -> bool {
    FLAG.swap(false, std::sync::atomic::Ordering::SeqCst)
}

// ---- test seams (no FFI needed) -------------------------------------

/// Test-only: flip the flag exactly as the handler would.
#[cfg(test)]
fn fake_signal() {
    FLAG.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holder_roundtrip_and_garbage() {
        let dir = std::env::temp_dir().join(format!("rstmog-single-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("rstmog.lock");
        assert_eq!(read_holder(&p), None); // absent file
        std::fs::write(&p, "4242\n99\n").unwrap();
        assert_eq!(read_holder(&p), Some((4242, 99)));
        // pid 0 is never a holder
        std::fs::write(&p, "0\n99\n").unwrap();
        assert_eq!(read_holder(&p), None);
        // non-numeric junk
        std::fs::write(&p, "nope\n").unwrap();
        assert_eq!(read_holder(&p), None);
        // missing starttime → pid trusted, starttime 0
        std::fs::write(&p, "7\n").unwrap();
        assert_eq!(read_holder(&p), Some((7, 0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_stamp_is_self_consistent() {
        // the stamped holder must be the current process
        let dir = std::env::temp_dir().join(format!("rstmog-single-stamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("rstmog.lock");
        let _lock = try_acquire(&p).expect("acquire fresh lock");
        assert_eq!(
            read_holder(&p),
            Some((std::process::id(), self_starttime()))
        );
        // our own starttime passes the liveness probe
        let (pid, st) = read_holder(&p).unwrap();
        assert!(holder_alive(pid, st));
        // a recycled-pid holder does not (starttime mismatch)
        assert!(!holder_alive(pid, st.wrapping_add(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_fallback_directory_is_ours_alone() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = std::env::temp_dir().join(format!("rstmog-single-dir-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let none = tmp.join("no-run-user");
        let ours = tmp.join(format!("rstmog-{}", uid()));
        let mode = |m| std::fs::set_permissions(&ours, PermissionsExt::from_mode(m)).unwrap();

        // the session's own directory, then logind's, then a new private one
        let session = Some(tmp.clone().into_os_string());
        assert_eq!(lock_dir(session, &none, &tmp, uid()), Some(tmp.clone()));
        let run_user = tmp.join("run-user");
        assert!(private_dir(&run_user, uid()));
        assert_eq!(
            lock_dir(None, &run_user, &tmp, uid()),
            Some(run_user.clone())
        );
        assert_eq!(lock_dir(None, &none, &tmp, uid()), Some(ours.clone()));
        assert_eq!(ours.metadata().unwrap().permissions().mode() & 0o777, 0o700);

        // not when others can get in, it is someone else's, or a link
        mode(0o777);
        assert_eq!(lock_dir(None, &none, &tmp, uid()), None);
        mode(0o700);
        assert!(!private_dir(&ours, uid() + 1));
        std::fs::remove_dir(&ours).unwrap();
        symlink(&run_user, &ours).unwrap();
        assert_eq!(lock_dir(None, &none, &tmp, uid()), None);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn only_a_held_lock_means_already_running() {
        let dir = std::env::temp_dir().join(format!("rstmog-single-held-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("rstmog.lock");
        let first = acquire(&p);
        assert!(matches!(first, Acquisition::Acquired(_)));
        let me = Some((std::process::id(), self_starttime()));
        assert!(matches!(acquire(&p), Acquisition::Running { holder } if holder == me));
        // a lock file that cannot be opened is not another instance
        let blocked = dir.join("blocked.lock");
        std::fs::create_dir(&blocked).unwrap();
        assert!(matches!(acquire(&blocked), Acquisition::Unavailable(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn self_starttime_matches_proc_directly() {
        let raw = std::fs::read_to_string(format!("/proc/{}/stat", std::process::id())).unwrap();
        let rest = &raw[raw.rfind(')').unwrap() + 1..];
        let direct: u64 = rest.split_whitespace().nth(19).unwrap().parse().unwrap();
        assert_eq!(self_starttime(), direct);
    }

    #[test]
    fn only_the_process_that_signed_the_lock_is_signalled() {
        // a bystander with the default action, which is to die
        let mut c = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let born = field22_of(c.id());
        assert!(!request_surface(c.id(), born + 1));
        assert!(!request_surface(c.id(), 0));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(c.try_wait().unwrap().is_none(), "bystander was signalled");
        assert!(request_surface(c.id(), born));
        assert!(!c.wait().unwrap().success());
    }

    #[test]
    fn surface_handler_restarts_calls_and_blocks_no_signals() {
        install_surface_handler();
        // what the system actually has, not what we meant to pass
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::sigaction(libc::SIGUSR1, std::ptr::null(), &mut now) };
        assert_eq!(r, 0);
        assert!(now.sa_sigaction != libc::SIG_DFL && now.sa_sigaction != libc::SIG_IGN);
        let blocked: Vec<i32> = (1..=64)
            .filter(|s| unsafe { libc::sigismember(&now.sa_mask, *s) } == 1)
            .collect();
        let restart = now.sa_flags & libc::SA_RESTART != 0;
        assert_eq!((restart, blocked), (true, vec![]));
    }

    #[test]
    fn surface_flag_is_edge_triggered() {
        // drain any earlier flag, then signal once
        let _ = surface_requested();
        assert!(!surface_requested());
        fake_signal();
        assert!(surface_requested());
        assert!(!surface_requested()); // consumed, not level
    }
}
