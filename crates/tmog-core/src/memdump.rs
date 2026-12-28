//! Memory dump of a running process, as an ELF core file.
//!
//! gdb does the work, the way `gcore` does. Most systems only let a process
//! read another's memory as root, so it usually goes through polkit. This
//! process creates the file (owner-only) and gdb writes to it through
//! `/proc/<us>/fd/<n>`, so root never opens a path someone could swap.

use crate::actions::ProcRef;
use crate::disktools::run::{self, As, Event, RunError, Script, Section};
use crate::disktools::space;
use std::ffi::CString;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Stop rather than fill the disk past this.
pub const KEEP_FREE: u64 = 1 << 30;

// $1 pid, $2 its start time (stat field 22), $3 output file.
// gdb pauses the process. If it is stopped midway, the EXIT trap puts the
// process back in the state it was in.
const SCRIPT: Script = Script {
    title: "memory dump of process",
    body: r#"
pid=$1; born=$2; out=$3
unset DEBUGINFOD_URLS
look() {
  st=; at=
  s=$(cat "/proc/$pid/stat" 2>/dev/null) || return 0
  set -- ${s##*) }
  st=$1; at=${20}
}
look; was=$st
settle() {
  look
  [ "$at" = "$born" ] || return 0
  case "$was$st" in
    T[!T]) kill -STOP "$pid" 2>/dev/null ;;
    T*) ;;
    ?[Tt]) kill -CONT "$pid" 2>/dev/null ;;
  esac
}
if [ "$at" != "$born" ]; then
  echo "$M begin gone"; echo "$M end gone 1"
else
  trap settle EXIT
  run dump gdb --nx --batch --readnever -iex 'set auto-load off' \
    -iex 'set auto-solib-add off' -ex 'set pagination off' \
    -ex "attach $pid" -ex "gcore $out" -ex detach -ex quit
fi
"#,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dump {
    pub path: PathBuf,
    /// Space it takes on disk; empty memory takes none.
    pub bytes: u64,
    /// Some regions could not be read and are zeros.
    pub partial: bool,
    /// The program that was running, for a debugger to read symbols from.
    pub program: Option<PathBuf>,
}

/// `firefox-1234-20261226T151200Z.core`
pub fn file_name(name: &str, pid: u32, unix_secs: u64) -> String {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let safe = safe.trim_start_matches(['.', '-']);
    let safe = if safe.is_empty() { "process" } else { safe };
    let (y, m, d) = civil_from_days((unix_secs / 86_400) as i64);
    let s = unix_secs % 86_400;
    format!(
        "{safe}-{pid}-{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z.core",
        s / 3600,
        s % 3600 / 60,
        s % 60
    )
}

/// Hinnant's civil_from_days.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        yoe + era * 400 + i64::from(m <= 2),
        m,
        doy - (153 * mp + 2) / 5 + 1,
    )
}

/// Whether dumping a process of `uid` will ask for the password.
pub fn needs_password(uid: Option<u32>) -> bool {
    let me = std::fs::metadata("/proc/self").map(|m| m.uid()).ok();
    if me == Some(0) {
        return false;
    }
    // Yama: 0 lets a user attach to any of their own processes
    let scope = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope");
    uid != me || scope.is_ok_and(|s| s.trim() != "0")
}

/// The file `pid` is running. None when that is not ours to know (another
/// user's process), or when its path leads to something else from here: the
/// program was updated or deleted since, or runs in a container.
fn program(pid: u32) -> Option<PathBuf> {
    let link = PathBuf::from(format!("/proc/{pid}/exe"));
    let path = std::fs::read_link(&link).ok()?;
    let id = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
    (id(&path)? == id(&link)?).then_some(path)
}

fn failed(why: impl Into<String>) -> RunError {
    RunError::Failed(why.into())
}

/// Dump `target` into `dir`. `on` gets (gdb is running, bytes written) a
/// few times a second, from another thread.
pub fn create(
    target: ProcRef,
    uid: Option<u32>,
    dir: &Path,
    file: &str,
    cancel: &AtomicBool,
    on: &(dyn Fn(bool, u64) + Sync),
) -> Result<Dump, RunError> {
    if !dir.is_absolute() {
        return Err(failed("The folder must be a full path, starting with /."));
    }
    // callers use file_name(), which cannot make these; a path here would
    // put the dump outside the folder
    let mut parts = Path::new(file).components();
    let plain = matches!(parts.next(), Some(std::path::Component::Normal(n)) if n == file);
    if !plain || parts.next().is_some() {
        return Err(failed("The file name must not contain a folder."));
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| failed(format!("Could not create {}: {e}", dir.display())))?;
    let path = dir.join(file);
    if path.exists() {
        return Err(failed(format!("{} already exists.", path.display())));
    }
    let (out, part) = new_file(dir, file)
        .map_err(|e| failed(format!("Could not create a file in {}: {e}", dir.display())))?;
    // read now: the process may be gone once the dump is written
    let program = program(target.pid);
    let mut res = attempt(target, needs_password(uid), dir, &out, cancel, on);
    if !needs_password(uid)
        && matches!(&res, Err(RunError::Failed(w)) if w.contains("not permitted"))
    {
        // programs can forbid this even to their own user
        res = attempt(target, true, dir, &out, cancel, on);
    }
    let res = res.and_then(|partial| {
        match &part {
            Some(p) => std::fs::rename(p, &path),
            None => name_file(&out, &path),
        }
        .map_err(|e| failed(format!("Could not name {}: {e}", path.display())))?;
        Ok(Dump {
            path,
            bytes: size_on_disk(&out),
            partial,
            program,
        })
    });
    if let (Err(_), Some(p)) = (&res, &part) {
        let _ = std::fs::remove_file(p);
    }
    res
}

unsafe extern "C" {
    fn linkat(
        olddir: i32,
        old: *const std::ffi::c_char,
        newdir: i32,
        new: *const std::ffi::c_char,
        flags: i32,
    ) -> i32;
}

/// An owner-only file for the dump. It has no name until the dump is
/// complete, so quitting or a crash midway leaves nothing behind. Where the
/// filesystem cannot do that (NFS, FAT) it is `<file>.partial`.
fn new_file(dir: &Path, file: &str) -> std::io::Result<(File, Option<PathBuf>)> {
    let mut o = File::options();
    o.read(true).write(true).mode(0o600);
    #[cfg(target_arch = "x86_64")]
    {
        const O_TMPFILE: i32 = 0o20_200_000;
        if let Ok(f) = o.clone().custom_flags(O_TMPFILE).open(dir) {
            return Ok((f, None));
        }
    }
    let part = dir.join(format!("{file}.partial"));
    let f = o.create_new(true).open(&part)?;
    Ok((f, Some(part)))
}

/// Give an unnamed file its name; refuses to replace an existing one.
fn name_file(f: &File, path: &Path) -> std::io::Result<()> {
    const AT_FDCWD: i32 = -100;
    const AT_SYMLINK_FOLLOW: i32 = 0x400;
    let old = CString::new(format!("/proc/self/fd/{}", f.as_raw_fd()))?;
    let new = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let r = unsafe {
        linkat(
            AT_FDCWD,
            old.as_ptr(),
            AT_FDCWD,
            new.as_ptr(),
            AT_SYMLINK_FOLLOW,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn size_on_disk(f: &File) -> u64 {
    f.metadata().map_or(0, |m| m.blocks() * 512)
}

fn attempt(
    target: ProcRef,
    root: bool,
    dir: &Path,
    out: &File,
    cancel: &AtomicBool,
    on: &(dyn Fn(bool, u64) + Sync),
) -> Result<bool, RunError> {
    let stop = AtomicBool::new(false);
    let full = AtomicBool::new(false);
    let done = AtomicBool::new(false);
    let started = AtomicBool::new(false);
    let (pid, born) = (target.pid.to_string(), target.starttime.to_string());
    let fd = format!("/proc/{}/fd/{}", std::process::id(), out.as_raw_fd());
    let who = if root { As::Root } else { As::User };
    let res = std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if space::available(dir).is_some_and(|a| a < KEEP_FREE) {
                    full.store(true, Ordering::Relaxed);
                }
                if cancel.load(Ordering::Relaxed) || full.load(Ordering::Relaxed) {
                    stop.store(true, Ordering::Relaxed);
                }
                on(started.load(Ordering::Relaxed), size_on_disk(out));
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let r = run::run(SCRIPT, &[&pid, &born, &fd], who, &stop, &mut |e| {
            if e == Event::Started {
                started.store(true, Ordering::Relaxed);
            }
            false
        });
        done.store(true, Ordering::Relaxed);
        r
    });
    if full.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
        return Err(failed(
            "Stopped: less than 1 GiB would be left on the disk that holds this folder.",
        ));
    }
    judge(&res?, out)
}

/// Ok(partial) when gdb wrote a usable core file.
fn judge(sections: &[Section], out: &File) -> Result<bool, RunError> {
    if run::find(sections, "gone").is_some() {
        return Err(failed("The process has already exited."));
    }
    let s = run::find(sections, "dump").ok_or_else(|| failed("gdb did not run."))?;
    if s.missing.is_some() {
        return Err(failed(
            "gdb is not installed. Install the gdb package to create memory dumps.",
        ));
    }
    let has = |t: &str| s.lines.iter().any(|l| l.contains(t));
    let mut head = [0u8; 18];
    let core = out
        .read_exact_at(&mut head, 0)
        .is_ok_and(|()| head.starts_with(b"\x7fELF") && head[16] == 4);
    // gdb reports a write error as a warning and still says it saved
    if core && has("Saved corefile") && !has("Failed to write") {
        // the kernel's vsyscall page is in every process and never readable
        return Ok(s
            .lines
            .iter()
            .any(|l| l.contains("Memory read failed") && !l.contains("0xffffffffff600000")));
    }
    let why = s
        .lines
        .iter()
        .rev()
        .find(|l| {
            [
                "not permitted",
                "Failed to write",
                "ptrace",
                "rror",
                "ould not",
                "an't",
            ]
            .iter()
            .any(|w| l.contains(w))
        })
        .or(s.lines.last())
        .map_or("no output", |l| l.trim());
    Err(failed(format!("gdb could not create the dump: {why}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_safe_and_dated() {
        let t = 1_798_297_920;
        assert_eq!(
            file_name("tmux: server/../x", 7, t),
            "tmux__server_.._x-7-20261226T151200Z.core"
        );
        assert_eq!(file_name("..", 7, 0), "process-7-19700101T000000Z.core");
    }

    #[test]
    fn a_dump_stays_in_its_folder() {
        let dir = std::env::temp_dir().join(format!("rstmog-dumpdir-{}", std::process::id()));
        let nobody = ProcRef {
            pid: 0,
            starttime: 0,
        };
        let stop = AtomicBool::new(true);
        for bad in ["", ".", "..", "/etc/x", "../x", "a/b", "a/", "./a"] {
            let e = create(nobody, None, &dir, bad, &stop, &|_, _| ()).unwrap_err();
            assert_eq!(
                e,
                failed("The file name must not contain a folder."),
                "{bad}"
            );
        }
        assert!(!dir.exists(), "refused before anything is created");
    }

    #[test]
    fn a_core_needs_the_file_and_gdbs_word() {
        let p = std::env::temp_dir().join(format!("rstmog-judge-{}", std::process::id()));
        let sec = |text: &str| {
            [Section {
                name: "dump".into(),
                code: Some(0),
                missing: None,
                lines: text.lines().map(str::to_string).collect(),
            }]
        };
        std::fs::write(&p, b"").unwrap();
        let f = File::open(&p).unwrap();
        let denied = "ptrace: Operation not permitted.\nThe program is not being run.";
        let e = judge(&sec(denied), &f).unwrap_err();
        assert!(matches!(e, RunError::Failed(w) if w.contains("ptrace: Operation not permitted")));
        assert!(judge(&sec("Saved corefile x"), &f).is_err());
        let mut core = b"\x7fELF".to_vec();
        core.resize(64, 0);
        core[16] = 4;
        std::fs::write(&p, core).unwrap();
        assert_eq!(judge(&sec("Saved corefile x"), &f), Ok(false));
        let some = "warning: Memory read failed for corefile section\nSaved corefile x";
        assert_eq!(judge(&sec(some), &f), Ok(true));
        let usual = "warning: Memory read failed for corefile section, 4096 bytes at 0xffffffffff600000.\nSaved corefile x";
        assert_eq!(judge(&sec(usual), &f), Ok(false));
        let full = "warning: Failed to write corefile contents (No space).\nSaved corefile x";
        assert!(judge(&sec(full), &f).is_err());
        std::fs::remove_file(p).unwrap();
    }

    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
    }

    /// A `sleep` that lets any process of ours trace it, as Yama's default
    /// would otherwise need root.
    fn victim() -> (std::process::Child, ProcRef) {
        use std::os::unix::process::CommandExt;
        let mut c = std::process::Command::new("sleep");
        c.arg("60");
        // SAFETY: PR_SET_PTRACER is async-signal-safe and takes no pointer.
        unsafe {
            c.pre_exec(|| {
                prctl(0x5961_6d61, u64::MAX, 0u64, 0u64, 0u64);
                Ok(())
            });
        }
        let child = c.spawn().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let pid = child.id();
        let (starttime, _) = stat(pid);
        (child, ProcRef { pid, starttime })
    }

    fn stat(pid: u32) -> (u64, char) {
        let t = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let p = crate::process::parse_stat(&t).unwrap();
        (p.starttime, p.state)
    }

    fn have_gdb() -> bool {
        let ok = std::process::Command::new("gdb")
            .arg("--version")
            .output()
            .is_ok();
        if !ok {
            eprintln!("skipped: gdb is not installed");
        }
        ok
    }

    #[test]
    fn the_program_is_known_until_its_file_changes() {
        let own = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert_eq!(program(std::process::id()), Some(own));
        assert_eq!(program(u32::MAX), None);

        let copy = std::env::temp_dir().join(format!("rstmog-program-{}", std::process::id()));
        std::fs::copy("/bin/sleep", &copy).unwrap();
        // another test forking at this moment can hold the copy open for
        // writing, and then it cannot run yet
        let mut child = loop {
            match std::process::Command::new(&copy).arg("60").spawn() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                r => break r.unwrap(),
            }
        };
        assert_eq!(program(child.id()), Some(copy.canonicalize().unwrap()));
        // an update puts a new file at the same path
        std::fs::remove_file(&copy).unwrap();
        assert_eq!(program(child.id()), None);
        std::fs::write(&copy, "new").unwrap();
        assert_eq!(program(child.id()), None);
        std::fs::remove_file(&copy).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn dumps_a_process_and_leaves_it_as_it_was() {
        if !have_gdb() {
            return;
        }
        let dir = std::env::temp_dir();
        let go = |t, cancel: bool| {
            let p = dir.join(format!("rstmog-dump-{}", std::process::id()));
            let f = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&p)
                .unwrap();
            let r = attempt(t, false, &dir, &f, &AtomicBool::new(cancel), &|_, _| {});
            std::fs::remove_file(p).unwrap();
            (r, size_on_disk(&f))
        };
        let (mut child, t) = victim();
        let (r, bytes) = go(t, false);
        assert_eq!(r, Ok(false));
        assert!(bytes > 4096, "{bytes}");
        assert_eq!(stat(t.pid).1, 'S', "running again");

        // a suspended process stays suspended
        assert!(crate::actions::suspend_ref(t).ok);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(go(t, false).0, Ok(false));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(stat(t.pid).1, 'T');

        let reused = ProcRef {
            starttime: t.starttime + 1,
            ..t
        };
        assert_eq!(
            go(reused, false).0,
            Err(failed("The process has already exited."))
        );
        assert_eq!(go(t, true).0, Err(RunError::Cancelled));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
