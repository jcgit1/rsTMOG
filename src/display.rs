//! Which display server to open the window on.
//!
//! winit picks Wayland whenever `WAYLAND_DISPLAY` is set, without looking
//! for a compositor, and cannot start over on X11 once that has failed.
//! Some X11 sessions export a useless value (NoMachine sets `no`), so check
//! first and drop it when nothing answers there.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
enum Choice {
    /// The environment is right as it is.
    Keep,
    /// X11 works; the Wayland value leads nowhere.
    DropWayland,
    /// Neither can work.
    Nothing,
}

fn socket_path(display: &OsString, runtime_dir: Option<OsString>) -> Option<PathBuf> {
    let display = Path::new(display);
    if display.is_absolute() {
        return Some(display.to_path_buf());
    }
    Some(Path::new(&runtime_dir?).join(display))
}

/// `var` reads the environment, `answers` tries a socket.
fn choose(var: impl Fn(&str) -> Option<OsString>, answers: impl Fn(&Path) -> bool) -> Choice {
    let var = |name| var(name).filter(|v| !v.is_empty());
    // an already open connection, handed over by whatever started us
    if var("WAYLAND_SOCKET").is_some() {
        return Choice::Keep;
    }
    let x11 = var("DISPLAY").is_some();
    match var("WAYLAND_DISPLAY") {
        Some(w) => {
            let up = socket_path(&w, var("XDG_RUNTIME_DIR")).is_some_and(|p| answers(&p));
            match (up, x11) {
                (true, _) => Choice::Keep,
                (false, true) => Choice::DropWayland,
                (false, false) => Choice::Nothing,
            }
        }
        None if x11 => Choice::Keep,
        None => Choice::Nothing,
    }
}

/// Call first thing in the window's start-up, before any thread exists.
pub fn prepare() -> anyhow::Result<()> {
    let answers = |p: &Path| std::os::unix::net::UnixStream::connect(p).is_ok();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").unwrap_or_default();
    match choose(|n| std::env::var_os(n), answers) {
        Choice::Keep => Ok(()),
        Choice::DropWayland => {
            eprintln!("rstmog: no Wayland compositor at WAYLAND_DISPLAY={wayland:?}; using X11");
            // SAFETY: no other thread is running yet, so none can be
            // reading the environment.
            unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
            Ok(())
        }
        Choice::Nothing => anyhow::bail!(
            "no display to open a window on: nothing answers at WAYLAND_DISPLAY={wayland:?} \
             and DISPLAY is not set"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(vars: &[(&str, &str)]) -> Choice {
        choose(
            |n| vars.iter().find(|(k, _)| *k == n).map(|(_, v)| v.into()),
            |p| p == Path::new("/run/user/7/wayland-0"),
        )
    }

    #[test]
    fn a_wayland_value_is_kept_only_when_a_compositor_answers() {
        let run = ("XDG_RUNTIME_DIR", "/run/user/7");
        let x = ("DISPLAY", ":1002");
        let w = |v| ("WAYLAND_DISPLAY", v);
        // NoMachine's X11 session, a stale name, and no runtime directory
        assert_eq!(with(&[run, x, w("no")]), Choice::DropWayland);
        assert_eq!(with(&[run, x, w("wayland-9")]), Choice::DropWayland);
        assert_eq!(with(&[x, w("wayland-0")]), Choice::DropWayland);
        // real Wayland, with or without Xwayland, by name or by path
        assert_eq!(with(&[run, x, w("wayland-0")]), Choice::Keep);
        assert_eq!(with(&[run, w("wayland-0")]), Choice::Keep);
        assert_eq!(with(&[w("/run/user/7/wayland-0")]), Choice::Keep);
        // plain X11
        assert_eq!(with(&[run, x]), Choice::Keep);
        assert_eq!(with(&[run, x, w("")]), Choice::Keep);
        // nothing usable
        assert_eq!(with(&[run, w("no")]), Choice::Nothing);
        assert_eq!(with(&[run, ("DISPLAY", "")]), Choice::Nothing);
        assert_eq!(with(&[w("no"), ("WAYLAND_SOCKET", "5")]), Choice::Keep);
    }
}
