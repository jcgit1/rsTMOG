//! Runs a command in the user's terminal program. There is no single way
//! to ask Linux for one, so this looks for the usual names in PATH.

use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// (program, what goes between it and the command)
const TERMINALS: &[(&str, &[&str])] = &[
    ("konsole", &["-e"]),
    ("ptyxis", &["--"]),
    ("kgx", &["--"]),
    ("gnome-terminal", &["--"]),
    ("xfce4-terminal", &["-x"]),
    ("mate-terminal", &["-x"]),
    ("x-terminal-emulator", &["-e"]),
    ("kitty", &[]),
    ("alacritty", &["-e"]),
    ("foot", &[]),
    ("wezterm", &["start", "--"]),
    ("ghostty", &["-e"]),
    ("xterm", &["-e"]),
];

/// The desktop's own terminal, by a word in XDG_CURRENT_DESKTOP.
const DESKTOPS: &[(&str, &[&str])] = &[
    ("KDE", &["konsole"]),
    ("GNOME", &["ptyxis", "kgx", "gnome-terminal"]),
    ("XFCE", &["xfce4-terminal"]),
    ("MATE", &["mate-terminal"]),
];

/// The terminal to use and the arguments that come before the command:
/// $TERMINAL, then the desktop's default, then the desktop's own terminal,
/// then any other.
fn pick(
    chosen: Option<&OsStr>,
    desktop: &str,
    installed: impl Fn(&OsStr) -> bool,
) -> Option<(OsString, &'static [&'static str])> {
    if let Some(t) = chosen.filter(|t| !t.is_empty() && installed(t)) {
        let name = Path::new(t).file_name().unwrap_or(t);
        // most terminals that are not listed take -e, as xterm does
        let before = TERMINALS
            .iter()
            .find(|(n, _)| name == *n)
            .map_or(&["-e"][..], |(_, b)| b);
        return Some((t.to_owned(), before));
    }
    if installed(OsStr::new("xdg-terminal-exec")) {
        return Some(("xdg-terminal-exec".into(), &[]));
    }
    let own = DESKTOPS
        .iter()
        .filter(|(d, _)| desktop.split(':').any(|w| w.eq_ignore_ascii_case(d)))
        .flat_map(|(_, names)| names.iter())
        .filter_map(|n| TERMINALS.iter().find(|(t, _)| t == n));
    own.chain(TERMINALS)
        .find(|(t, _)| installed(OsStr::new(t)))
        .map(|(t, before)| (t.into(), *before))
}

fn installed(program: &OsStr) -> bool {
    let runs = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.as_encoded_bytes().contains(&b'/') {
        return runs(Path::new(program));
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| runs(&d.join(program))))
}

/// Open a terminal window running `command`, whose first word is a program
/// in PATH. Errors are ready to show.
pub fn run(command: &[OsString], dir: Option<&Path>) -> Result<(), String> {
    if let Some(program) = command.first().filter(|p| !installed(p)) {
        return Err(format!("{} is not installed.", program.to_string_lossy()));
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let chosen = std::env::var_os("TERMINAL");
    let (terminal, before) = pick(chosen.as_deref(), &desktop, installed).ok_or(
        "No terminal program was found. Set the TERMINAL environment variable to the one you use.",
    )?;
    let mut c = Command::new(&terminal);
    c.args(before)
        .args(command)
        .stdin(Stdio::null())
        // the window outlives rsTMOG and must not hold its output open
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Ctrl+C where rsTMOG was started must not close it
        .process_group(0);
    if let Some(d) = dir {
        c.current_dir(d);
    }
    let mut child = c
        .spawn()
        .map_err(|e| format!("Could not start {}: {e}", terminal.to_string_lossy()))?;
    // waits on a thread so the child is reaped
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(chosen: Option<&str>, desktop: &str, have: &[&str]) -> Option<String> {
        pick(chosen.map(OsStr::new), desktop, |p| {
            have.iter().any(|h| p == *h)
        })
        .map(|(t, before)| {
            let mut words = vec![t.into_string().unwrap()];
            words.extend(before.iter().map(|b| b.to_string()));
            words.join(" ")
        })
    }

    #[test]
    fn the_users_choice_then_the_desktops_then_any() {
        let all = [
            "xterm",
            "konsole",
            "kgx",
            "kitty",
            "/opt/wezterm",
            "mine",
            "xdg-terminal-exec",
        ];
        let some = &all[..4];
        let is = |s: &str| Some(s.to_string());
        assert_eq!(name(Some("mine"), "KDE", &all), is("mine -e"));
        assert_eq!(
            name(Some("/opt/wezterm"), "KDE", &all),
            is("/opt/wezterm start --")
        );
        assert_eq!(name(None, "KDE", &all), is("xdg-terminal-exec"));
        // a choice that is not installed is passed over
        assert_eq!(name(Some("gone"), "KDE", some), is("konsole -e"));
        assert_eq!(name(Some(""), "ubuntu:GNOME", some), is("kgx --"));
        assert_eq!(name(None, "sway", &["xterm", "kitty"]), is("kitty"));
        assert_eq!(name(None, "KDE", &["xterm"]), is("xterm -e"));
        assert_eq!(name(None, "KDE", &[]), None);
    }

    #[test]
    fn desktop_terminals_are_all_listed() {
        for n in DESKTOPS.iter().flat_map(|(_, names)| names.iter()) {
            assert!(TERMINALS.iter().any(|(t, _)| t == n), "{n}");
        }
    }

    #[test]
    fn only_programs_count_as_installed() {
        assert!(installed(OsStr::new("sh")));
        assert!(installed(OsStr::new("/bin/sh")));
        assert!(!installed(OsStr::new("/etc/passwd")));
        assert!(!installed(OsStr::new("/bin")));
        assert!(!installed(OsStr::new("no-such-program")));
    }
}
