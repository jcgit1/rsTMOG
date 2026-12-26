//! Filesystem scan: the standard checkers in report-only mode.

use super::run::{Script, Section, find};
use super::{FsKind, Level, Report, Volume, count, field};

/// Script for this volume. Arguments: device, first mount point.
pub fn script(v: &Volume) -> Option<Script> {
    let body = match (v.kind(), v.mounted()) {
        (FsKind::Ext, _) => {
            "run header dumpe2fs -h \"$1\"\n\
             run scan e2fsck -fn -C 1 \"$1\"\n"
        }
        // Scrub works on the live filesystem; -r reports without repairing.
        // It handles SIGINT by cancelling its own scrub in the kernel.
        (FsKind::Btrfs, true) => {
            r#"sig=INT
( while sleep 2 >/dev/null 2>&1; do
    p=$(btrfs scrub status --raw "$1" 2>/dev/null | sed -n 's/.*(\([0-9.]*\)%).*/\1/p' | head -n 1)
    [ -n "$p" ] && echo "$M progress $p"
  done ) &
tick=$!
run scan btrfs scrub start -B -r "$1"
kill "$tick" 2>/dev/null
"#
        }
        (FsKind::Btrfs, false) => "run scan btrfs check --readonly \"$1\"\n",
        (FsKind::Xfs, true) => "run scan xfs_scrub -n \"$2\"\n",
        (FsKind::Xfs, false) => "run scan xfs_repair -n \"$1\"\n",
        (FsKind::Fat, _) => "run scan fsck.fat -n \"$1\"\n",
        (FsKind::Other, _) => return None,
    };
    Some(Script {
        title: "filesystem scan (read-only)",
        body,
    })
}

pub fn command(v: &Volume) -> String {
    let dev = v.dev_path();
    match (v.kind(), v.mounted()) {
        (FsKind::Ext, _) => format!("e2fsck -fn {dev}"),
        (FsKind::Btrfs, true) => format!("btrfs scrub start -B -r {dev}"),
        (FsKind::Btrfs, false) => format!("btrfs check --readonly {dev}"),
        (FsKind::Xfs, true) => format!("xfs_scrub -n {}", v.mounts[0]),
        (FsKind::Xfs, false) => format!("xfs_repair -n {dev}"),
        (FsKind::Fat, _) => format!("fsck.fat -n {dev}"),
        (FsKind::Other, _) => String::new(),
    }
}

/// e2fsck's `pass done total device` progress line, as a percentage.
pub fn e2fsck_progress(line: &str) -> Option<f32> {
    let mut w = line.split(' ');
    let mut n = || w.next()?.parse::<u32>().ok();
    let (pass, at, max) = (n()?, n()?, n()?);
    if !(1..=5).contains(&pass) || max == 0 || w.next().is_none() {
        return None;
    }
    let part = (at as f32 / max as f32).min(1.0);
    Some((pass as f32 - 1.0 + part) * 20.0)
}

pub(crate) fn missing_tool(tool: &str) -> String {
    let package = match tool {
        "e2fsck" | "dumpe2fs" | "debugfs" | "badblocks" => "e2fsprogs",
        "btrfs" => "btrfs-progs",
        "xfs_db" | "xfs_repair" => "xfsprogs",
        "xfs_scrub" => "xfsprogs (xfsprogs-extra or xfsprogs-xfs_scrub on some systems)",
        "fsck.fat" => "dosfstools",
        "smartctl" => "smartmontools",
        _ => tool,
    };
    format!("{tool} is not installed. Install the package {package} and run this again.")
}

/// Tool chatter that is not a finding.
fn is_chatter(kind: &FsKind, l: &str) -> bool {
    let l = l.trim();
    if l.is_empty() {
        return true;
    }
    match kind {
        FsKind::Ext => {
            l.starts_with("e2fsck 1.")
                || l.starts_with("Pass ")
                || l == "Fix? no"
                || l.starts_with("Warning! ")
                || l.starts_with("Warning: skipping journal recovery")
                || l.contains(" files (") && l.ends_with(" blocks")
        }
        FsKind::Fat => {
            l.starts_with("fsck.fat ")
                || l.ends_with(" clusters")
                || l == "Leaving filesystem unchanged."
        }
        FsKind::Xfs => {
            l.starts_with("Phase ") || l.starts_with("- ") || l.starts_with("No modify flag set")
        }
        _ => false,
    }
}

const LIVE_NOTE: &str = "The filesystem was in use during the scan. Files that change mid-scan look like errors, so differences reported here are not proof of damage.";

pub fn interpret(v: &Volume, s: &[Section]) -> Report {
    let kind = v.kind();
    let Some(scan) = find(s, "scan") else {
        return Report::new(Level::Unknown, "The scan did not run.");
    };
    if let Some(tool) = &scan.missing {
        return Report::new(Level::Unknown, missing_tool(tool));
    }
    let mut r = match (&kind, v.mounted()) {
        (FsKind::Btrfs, true) => scrub(scan),
        (FsKind::Xfs, true) => xfs_scrub(scan),
        _ => checker(&kind, v, scan),
    };
    if let Some(h) = find(s, "header") {
        ext_state(&h.lines, &mut r);
    }
    r.raw = s
        .iter()
        .flat_map(|s| s.lines.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n");
    r
}

/// e2fsck, btrfs check, xfs_repair, fsck.fat: the exit code says whether
/// anything was found.
fn checker(kind: &FsKind, v: &Volume, scan: &Section) -> Report {
    let live = v.mounted();
    let found: Vec<&String> = scan.lines.iter().filter(|l| !is_chatter(kind, l)).collect();
    // xfs_repair can crash on the damage it has just reported, so a run
    // that ended on a signal still counts if it had found something.
    let crashed = scan.code.is_some_and(|c| c > 128);
    let named_damage = found
        .iter()
        .any(|l| l.contains("CRC error") || l.contains("would "));
    // e2fsck: 4 = errors left as they were, 8 and up = could not check.
    // The others: 1 = errors found, more = could not check.
    let errors = match (kind, scan.code) {
        (_, Some(0)) => false,
        (FsKind::Ext, Some(c)) if c & !7 == 0 => true,
        (FsKind::Btrfs | FsKind::Xfs | FsKind::Fat, Some(1)) => true,
        (FsKind::Xfs, _) if crashed && named_damage => true,
        _ => {
            let why = found.last().map_or("no reason given", |l| l.trim());
            let mut r = Report::new(Level::Unknown, "The scan could not finish.");
            r.points.push((Level::Unknown, why.to_string()));
            return r;
        }
    };
    let mut r = match (errors, live) {
        (false, _) => Report::new(Level::Good, "No errors found."),
        (true, false) => Report::new(
            Level::Bad,
            "The filesystem has errors. Nothing was changed.",
        ),
        (true, true) => Report::new(
            Level::Note,
            "The scan reported differences, but this filesystem is in use.",
        ),
    };
    // btrfs check passes when a second copy could stand in for a bad one.
    if !errors
        && *kind == FsKind::Btrfs
        && let Some(l) = found.iter().find(|l| l.contains("checksum verify failed"))
    {
        r = Report::new(
            Level::Note,
            "One copy of some metadata is damaged. The other copy is good, so nothing is lost.",
        );
        r.points.push((Level::Note, l.trim().to_string()));
        r.advice.push(
            "Mount it and run sudo btrfs scrub start on it to rewrite the damaged copy, then look at the Bad blocks tab."
                .into(),
        );
    }
    if errors {
        for l in found.iter().take(12) {
            r.points.push((r.level, l.trim().to_string()));
        }
        if found.len() > 12 {
            r.points.push((
                r.level,
                format!("... and {} more lines below.", found.len() - 12),
            ));
        }
        if !live {
            r.advice
                .push("Back up what you can before repairing anything.".into());
        }
        let dev = v.dev_path();
        match (kind, live) {
            (FsKind::Ext, true) => r.advice.push(
                "For a reliable answer, check it while it is not in use: restart once with fsck.mode=force on the kernel command line, or scan from a live USB."
                    .into(),
            ),
            (_, true) => r
                .advice
                .push("For a reliable answer, unmount it and scan again.".into()),
            (FsKind::Ext, false) => r
                .advice
                .push(format!("To repair it while unmounted: sudo e2fsck -f {dev}")),
            (FsKind::Xfs, false) => r
                .advice
                .push(format!("To repair it while unmounted: sudo xfs_repair {dev}")),
            (FsKind::Fat, false) => r
                .advice
                .push(format!("To repair it while unmounted: sudo fsck.fat -a {dev}")),
            (FsKind::Btrfs, false) => r.advice.push(
                "Do not run btrfs check --repair on your own; it can make things worse. Ask on the btrfs mailing list first."
                    .into(),
            ),
            _ => {}
        }
    }
    if live {
        r.points.push((Level::Note, LIVE_NOTE.into()));
    }
    r
}

/// What ext4 itself recorded, which holds whether or not it is mounted.
fn ext_state(header: &[String], r: &mut Report) {
    let errors = field(header, "FS Error count")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let state = field(header, "Filesystem state").unwrap_or("");
    if errors > 0 || state.contains("with errors") {
        r.level = Level::Bad;
        r.headline = "The kernel has recorded errors on this filesystem.".into();
        r.points.insert(
            0,
            (
                Level::Bad,
                if errors > 0 {
                    format!(
                        "{} recorded since the last repair.",
                        count(errors, "error", "errors")
                    )
                } else {
                    format!("Its own state flag says: {state}.")
                },
            ),
        );
    }
    if let Some(t) = field(header, "Last checked") {
        r.points
            .push((Level::Good, format!("Last full check: {t}.")));
    }
}

fn scrub(scan: &Section) -> Report {
    let summary = scan
        .lines
        .iter()
        .find_map(|l| l.trim().strip_prefix("Error summary:").map(str::trim));
    let mut r = match (summary, scan.code) {
        (Some(e), Some(0)) if e.starts_with("no errors") => Report::new(
            Level::Good,
            "Every block in use was read and matched its checksum.",
        ),
        (Some(e), _) if !e.starts_with("no errors") => {
            let mut r = Report::new(Level::Bad, "Some data did not match its checksum.");
            r.points.push((Level::Bad, e.to_string()));
            for l in &scan.lines {
                let l = l.trim();
                if ["Corrected:", "Uncorrectable:", "Unverified:"]
                    .iter()
                    .any(|p| l.starts_with(p))
                {
                    r.points.push((Level::Bad, l.to_string()));
                }
            }
            r.advice.push(
                "Back up first. The system log names the damaged files: sudo journalctl -k -g BTRFS"
                    .into(),
            );
            r.advice.push(
                "If this filesystem keeps two copies (DUP or RAID1), sudo btrfs scrub start repairs from the good one."
                    .into(),
            );
            r.advice
                .push("Then look at the Bad blocks tab: the disk may be failing.".into());
            r
        }
        _ => {
            let mut r = Report::new(Level::Unknown, "The scan could not finish.");
            if let Some(l) = scan.lines.iter().rfind(|l| !l.trim().is_empty()) {
                r.points.push((Level::Unknown, l.trim().to_string()));
            }
            return r;
        }
    };
    for l in &scan.lines {
        let l = l.trim();
        if l.starts_with("Duration:") || l.starts_with("Total to scrub:") {
            r.points.push((Level::Good, l.to_string()));
        }
    }
    r
}

fn xfs_scrub(scan: &Section) -> Report {
    // Exit code bits: 1 = errors left, 2 = could be optimised, 4 = the
    // scrub itself failed, 8 = bad usage.
    let mut r = match scan.code {
        Some(0 | 2) => return Report::new(Level::Good, "No errors found."),
        Some(c) if c & 1 != 0 => Report::new(
            Level::Bad,
            "The filesystem has errors. Nothing was changed.",
        ),
        _ => Report::new(Level::Unknown, "The scan could not finish."),
    };
    for l in scan.lines.iter().filter(|l| !l.trim().is_empty()).take(12) {
        r.points.push((r.level, l.trim().to_string()));
    }
    if r.level == Level::Bad {
        r.advice
            .push("Back up, unmount the filesystem, then run sudo xfs_repair on it.".into());
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vol(fs: &str, mounted: bool) -> Volume {
        Volume {
            kname: "sda1".into(),
            mapper: None,
            fs_type: fs.into(),
            mounts: if mounted { vec!["/".into()] } else { vec![] },
            size_bytes: 0,
        }
    }

    fn sec(name: &str, code: i32, text: &str) -> Section {
        Section {
            name: name.into(),
            code: Some(code),
            missing: None,
            lines: text.lines().map(str::to_string).collect(),
        }
    }

    #[test]
    fn every_script_is_read_only() {
        for fs in ["ext4", "btrfs", "xfs", "vfat"] {
            for m in [true, false] {
                let b = script(&vol(fs, m)).unwrap().body;
                let ro = ["-fn", "-r \"$1\"", "--readonly", " -n \"$"];
                assert!(ro.iter().any(|f| b.contains(f)), "{fs} {m}: {b}");
            }
        }
        assert!(script(&vol("zfs_member", false)).is_none());
    }

    #[test]
    fn e2fsck_progress_lines_only() {
        assert_eq!(e2fsck_progress("1 25 50 /dev/sda1"), Some(10.0));
        assert_eq!(e2fsck_progress("5 1 1 /dev/sda1"), Some(100.0));
        assert_eq!(e2fsck_progress("Pass 1: Checking inodes"), None);
        assert_eq!(e2fsck_progress("12 free blocks"), None);
    }

    #[test]
    fn differences_on_a_live_filesystem_are_not_called_damage() {
        let out = "e2fsck 1.47.4 (6-Mar-2025)\nWarning! /dev/sda1 is mounted.\nPass 1: Checking\nFree blocks count wrong (5, counted=6).\nFix? no\n";
        let live = interpret(&vol("ext4", true), &[sec("scan", 4, out)]);
        assert_eq!(live.level, Level::Note);
        assert_eq!(live.points[0].1, "Free blocks count wrong (5, counted=6).");
        let idle = interpret(&vol("ext4", false), &[sec("scan", 4, out)]);
        assert_eq!(idle.level, Level::Bad);
        assert!(
            idle.advice
                .iter()
                .any(|a| a.contains("e2fsck -f /dev/sda1"))
        );
    }

    #[test]
    fn recorded_ext4_errors_override_a_clean_scan() {
        let h = "Filesystem state:         clean with errors\nFS Error count:           3\nLast checked:             Sat Dec 26";
        let r = interpret(
            &vol("ext4", true),
            &[sec("header", 0, h), sec("scan", 0, "")],
        );
        assert_eq!(r.level, Level::Bad);
        assert!(r.points[0].1.contains("3 errors"));
    }

    #[test]
    fn failing_to_scan_is_never_reported_as_clean() {
        for (fs, m, code) in [
            ("ext4", false, 8),
            ("btrfs", true, 1),
            ("xfs", false, 2),
            ("xfs", true, 4),
            ("vfat", false, 2),
        ] {
            let r = interpret(&vol(fs, m), &[sec("scan", code, "cannot open device")]);
            assert_eq!(r.level, Level::Unknown, "{fs}");
            assert!(r.points[0].1.contains("cannot open"), "{fs}");
        }
        let gone = Section {
            name: "scan".into(),
            missing: Some("e2fsck".into()),
            ..Default::default()
        };
        let r = interpret(&vol("ext4", false), &[gone]);
        assert!(r.headline.contains("e2fsprogs"));
    }

    #[test]
    fn scrub_summary_decides() {
        let ok = "scrub done for x\nDuration:         0:00:01\nTotal to scrub:   1.00GiB\nError summary:    no errors found\n";
        assert_eq!(
            interpret(&vol("btrfs", true), &[sec("scan", 0, ok)]).level,
            Level::Good
        );
        let bad = "Error summary:    csum=2\n  Corrected:      0\n  Uncorrectable:  2\n";
        let r = interpret(&vol("btrfs", true), &[sec("scan", 3, bad)]);
        assert_eq!(r.level, Level::Bad);
        assert_eq!(r.points[2].1, "Uncorrectable:  2");
    }
}
