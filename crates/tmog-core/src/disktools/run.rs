//! Runs a check's tools, as root through polkit when needed.
//!
//! One `/bin/sh` runs a fixed script fed over stdin, so there is a single
//! password prompt per check and nothing is written to disk. Device and
//! mount point are positional arguments, never spliced into the script.
//! An unprivileged app cannot signal a root process, so the script watches
//! its stdin instead: closing the pipe (Cancel, or the app exiting) makes
//! it stop the running tool.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// Refuse to buffer more than this from the tools.
const MAX_OUTPUT: usize = 256 << 20;

const PRELUDE: &str = r#"
PATH=/usr/sbin:/usr/bin:/sbin:/bin; LC_ALL=C; export PATH LC_ALL
exec 3<&0 </dev/null
child=; tick=; sig=TERM; idle=
stop() {
  trap '' TERM
  [ -n "$tick" ] && kill "$tick" 2>/dev/null
  if [ -n "$child" ]; then kill -"$sig" "$child" 2>/dev/null; wait "$child"; fi
  exit 130
}
trap stop TERM
( read -r _ <&3; kill -TERM $$ ) >/dev/null 2>&1 &
watch=$!
command -v ionice >/dev/null 2>&1 && idle='ionice -c3'
echo "$M start"
run() {
  name=$1; shift
  if ! command -v "$1" >/dev/null 2>&1; then echo "$M missing $name $1"; return; fi
  echo "$M begin $name"
  $idle "$@" 2>&1 3<&- &
  child=$!
  wait "$child"; rc=$?; child=
  echo; echo "$M end $name $rc"
}
"#;

const EPILOGUE: &str = r#"
kill "$watch" 2>/dev/null
exit 0
"#;

/// A check's script body. `$1` is the device; further arguments depend on
/// the script. Bodies are constants of this crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Script {
    /// Shown in the password prompt.
    pub title: &'static str,
    pub body: &'static str,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    /// Exit code; None when the tool never finished.
    pub code: Option<i32>,
    /// Set when the tool is not installed.
    pub missing: Option<String>,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    Cancelled,
    /// The password prompt was dismissed or refused.
    Denied,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum As {
    /// Ask polkit, unless already root.
    Root,
    User,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event<'a> {
    /// Authorized; the tools are running.
    Started,
    /// Percent from the script itself.
    Progress(f32),
    Line(&'a str),
}

unsafe extern "C" {
    fn geteuid() -> u32;
}

pub fn find<'a>(sections: &'a [Section], name: &str) -> Option<&'a Section> {
    sections.iter().find(|s| s.name == name)
}

/// Collects marker lines and tool output into sections.
struct Collector {
    marker: String,
    started: bool,
    open: bool,
    sections: Vec<Section>,
    stray: Vec<String>,
}

impl Collector {
    /// Feed one line. `on` returning true means the line was progress and
    /// is not kept.
    fn line(&mut self, line: &str, on: &mut dyn FnMut(Event) -> bool) {
        let Some(rest) = line.strip_prefix(&self.marker) else {
            if !self.open {
                if !line.is_empty() {
                    self.stray.push(line.to_string());
                }
            } else if !on(Event::Line(line))
                && let Some(s) = self.sections.last_mut()
            {
                s.lines.push(line.to_string());
            }
            return;
        };
        let w: Vec<&str> = rest.split_whitespace().collect();
        match w.as_slice() {
            ["start"] => {
                self.started = true;
                on(Event::Started);
            }
            ["begin", name] => {
                self.open = true;
                self.sections.push(Section {
                    name: name.to_string(),
                    ..Default::default()
                });
            }
            ["end", _, code] => {
                self.open = false;
                if let Some(s) = self.sections.last_mut() {
                    s.code = code.parse().ok();
                    while s.lines.last().is_some_and(|l| l.trim().is_empty()) {
                        s.lines.pop();
                    }
                }
            }
            ["missing", name, tool] => self.sections.push(Section {
                name: name.to_string(),
                missing: Some(tool.to_string()),
                ..Default::default()
            }),
            ["progress", pct] => {
                if let Ok(p) = pct.parse() {
                    on(Event::Progress(p));
                }
            }
            _ => {}
        }
    }
}

/// Run `script` with `args`. `on` sees every line as it arrives.
pub fn run(
    script: Script,
    args: &[&str],
    who: As,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Event) -> bool,
) -> Result<Vec<Section>, RunError> {
    // Tool output can contain file names, so the marker is not guessable
    // from outside this process.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let marker = format!("@@{nonce:x}-{:x}", std::process::id());
    let text = format!(
        "main() {{\nM='{marker}'; shift\n{PRELUDE}{}{EPILOGUE}}}\nmain \"$@\"\n",
        script.body
    );

    // SAFETY: geteuid has no arguments and cannot fail.
    let elevate = who == As::Root && unsafe { geteuid() } != 0;
    let mut cmd = if elevate {
        let mut c = Command::new("pkexec");
        c.arg("/bin/sh");
        // pkexec refuses to run when SHELL is not listed in /etc/shells
        c.env_remove("SHELL");
        c
    } else {
        Command::new("/bin/sh")
    };
    let mut child = cmd
        .arg("-s")
        .arg("--")
        .arg(format!("rsTMOG: {}", script.title))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            RunError::Failed(if elevate && e.kind() == std::io::ErrorKind::NotFound {
                "This check needs administrator rights, and pkexec (polkit) is not installed to ask for them.".into()
            } else {
                format!("could not start the check: {e}")
            })
        })?;

    let mut stdin = child.stdin.take();
    if let Some(s) = &mut stdin {
        // a closed pipe surfaces below as an early exit
        let _ = s.write_all(text.as_bytes());
        let _ = s.flush();
    }

    // stdout and stderr end up on one channel; None marks an end of file
    let (tx, rx) = mpsc::channel::<(bool, Vec<u8>)>();
    let streams: [(bool, Option<Box<dyn Read + Send>>); 2] = [
        (true, child.stdout.take().map(|s| Box::new(s) as _)),
        (false, child.stderr.take().map(|s| Box::new(s) as _)),
    ];
    for (is_out, stream) in streams {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let Some(mut stream) = stream else { return };
            let mut buf = [0u8; 65536];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 || tx.send((is_out, buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);

    let mut col = Collector {
        marker: format!("{marker} "),
        started: false,
        open: false,
        sections: Vec::new(),
        stray: Vec::new(),
    };
    let mut pending: Vec<u8> = Vec::new();
    let mut err = String::new();
    let mut total = 0usize;
    let mut stopping = false;
    let mut too_big = false;
    loop {
        if !stopping && (too_big || cancel.load(Ordering::Relaxed)) {
            stopping = true;
            drop(stdin.take());
            if !col.started {
                // still at the password prompt: pkexec is ours to stop
                let _ = child.kill();
            }
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok((false, bytes)) => {
                if err.len() < 65536 {
                    err.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
            Ok((true, bytes)) => {
                total += bytes.len();
                too_big |= total > MAX_OUTPUT;
                if too_big {
                    continue;
                }
                for b in bytes {
                    // progress meters redraw with \r and \b
                    if matches!(b, b'\n' | b'\r' | 8) {
                        if b == b'\n' || !pending.is_empty() {
                            col.line(&String::from_utf8_lossy(&pending), on);
                        }
                        pending.clear();
                    } else {
                        pending.push(b);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(stdin);
    let status = child
        .wait()
        .map_err(|e| RunError::Failed(format!("could not finish the check: {e}")))?;
    if too_big {
        return Err(RunError::Failed(
            "The tool produced more output than rsTMOG will hold in memory.".into(),
        ));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(RunError::Cancelled);
    }
    if !col.started {
        return Err(match status.code() {
            Some(126) if elevate => RunError::Denied,
            Some(127) if elevate && err.contains("Not authorized") => RunError::Denied,
            _ if err.trim().is_empty() => {
                RunError::Failed(format!("the check did not start ({status})"))
            }
            _ => RunError::Failed(err.trim().to_string()),
        });
    }
    if !status.success() {
        return Err(RunError::Failed(format!(
            "the check stopped early ({status}) {}",
            err.trim()
        )));
    }
    Ok(col.sections)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    fn script(body: &'static str) -> Script {
        Script {
            title: "test",
            body,
        }
    }

    #[test]
    fn sections_carry_output_exit_codes_and_missing_tools() {
        let mut events = Vec::new();
        let s = run(
            script(
                r#"run one sh -c 'echo "arg $0"; echo warn >&2; printf "no newline"; exit 4' "$1"
run two rstmog-no-such-tool
echo "$M progress 12.5"
"#,
            ),
            &["/dev/a b$(id)"],
            As::User,
            &AtomicBool::new(false),
            &mut |e| {
                if !matches!(e, Event::Line(_)) {
                    events.push(format!("{e:?}"));
                }
                false
            },
        )
        .unwrap();
        // arguments arrive verbatim: nothing in them is evaluated
        assert_eq!(s[0].lines, ["arg /dev/a b$(id)", "warn", "no newline"]);
        assert_eq!(s[0].code, Some(4));
        assert_eq!(s[1].missing.as_deref(), Some("rstmog-no-such-tool"));
        assert_eq!(events, ["Started", "Progress(12.5)"]);
    }

    #[test]
    fn cancel_stops_the_tool_not_just_the_shell() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut pid = None;
        let t0 = Instant::now();
        let c = Arc::clone(&cancel);
        let r = run(
            script("run slow sh -c 'echo $$; exec sleep 60'\n"),
            &[],
            As::User,
            &cancel,
            &mut |e| {
                if let Event::Line(l) = e
                    && let Ok(p) = l.trim().parse::<u32>()
                {
                    pid = Some(p);
                    c.store(true, Ordering::Relaxed);
                }
                false
            },
        );
        assert_eq!(r, Err(RunError::Cancelled));
        assert!(t0.elapsed() < Duration::from_secs(10));
        let pid = pid.expect("tool printed its pid");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "tool still running after cancel"
        );
    }
}
