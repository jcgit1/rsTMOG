//! Bad and dead blocks: what the drive reports about itself (SMART), what
//! the filesystem has recorded, and an optional read of every block.

use super::run::{Script, Section, find};
use super::{FsKind, Level, Report, Volume, count, field};
use crate::fs;
use serde_json::Value;
use std::path::Path;

/// Arguments: volume device, whole-disk device.
pub fn health_script(kind: &FsKind) -> Script {
    Script {
        title: "drive health (read-only)",
        body: match kind {
            FsKind::Ext => {
                "run smart smartctl -a -j \"$2\"\n\
                 run header dumpe2fs -h \"$1\"\n\
                 run marked dumpe2fs -b \"$1\"\n"
            }
            _ => "run smart smartctl -a -j \"$2\"\n",
        },
    }
}

/// Block size of the read test.
pub const READ_BLOCK: u64 = 4096;

/// Reads the volume end to end; badblocks without -n or -w never writes.
pub const READ_TEST: Script = Script {
    title: "read every block (read-only)",
    body: "run read badblocks -b 4096 -c 256 -e 1000 -s -v \"$1\"\n",
};

/// ` 12.34% done, 0:10 elapsed. (0/0/0 errors)`
pub fn read_progress(line: &str) -> Option<f32> {
    line.split_once("% done")?
        .0
        .split_whitespace()
        .last()?
        .parse()
        .ok()
}

/// Error counters the kernel exposes without root.
pub fn kernel_counters(root: &Path, v: &Volume) -> Vec<(Level, String)> {
    match v.kind() {
        FsKind::Ext if v.mounted() => {
            match fs::read_u64_under(root, &format!("sys/fs/ext4/{}/errors_count", v.kname)) {
                Ok(0) => vec![(
                    Level::Good,
                    "ext4 has not recorded any errors since the last repair.".into(),
                )],
                Ok(n) => vec![(
                    Level::Bad,
                    format!("ext4 has recorded {}.", count(n, "error", "errors")),
                )],
                Err(_) => vec![],
            }
        }
        FsKind::Btrfs => btrfs_counters(root, &v.kname),
        _ => vec![],
    }
}

fn btrfs_counters(root: &Path, kname: &str) -> Vec<(Level, String)> {
    let Some(dir) = fs::list_dir_sorted(root, "sys/fs/btrfs")
        .unwrap_or_default()
        .into_iter()
        .find(|d| d.join("devices").join(kname).symlink_metadata().is_ok())
    else {
        return vec![];
    };
    let mut sums = [0u64; 5];
    let mut seen = 0;
    for dev in std::fs::read_dir(dir.join("devinfo"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(text) = std::fs::read_to_string(dev.path().join("error_stats")) else {
            continue;
        };
        seen += 1;
        for line in text.lines() {
            let Some((k, n)) = line.split_once(' ') else {
                continue;
            };
            let i = match k {
                "read_errs" => 0,
                "write_errs" => 1,
                "flush_errs" => 2,
                "corruption_errs" => 3,
                "generation_errs" => 4,
                _ => continue,
            };
            sums[i] += n.trim().parse::<u64>().unwrap_or(0);
        }
    }
    if seen == 0 {
        return vec![];
    }
    let scope = if seen > 1 {
        " across all disks in this filesystem"
    } else {
        ""
    };
    if sums.iter().all(|&n| n == 0) {
        return vec![(
            Level::Good,
            format!("btrfs has not recorded any read, write or checksum errors{scope}."),
        )];
    }
    let names = ["read", "write", "flush", "checksum", "stale-metadata"];
    let list: Vec<String> = names
        .iter()
        .zip(sums)
        .filter(|(_, n)| *n > 0)
        .map(|(k, n)| format!("{n} {k}"))
        .collect();
    vec![(
        Level::Bad,
        format!(
            "btrfs has recorded errors{scope}: {}. The count never resets by itself, so some may be old.",
            list.join(", ")
        ),
    )]
}

pub fn interpret_health(s: &[Section], counters: Vec<(Level, String)>) -> Report {
    let mut points = Vec::new();
    let mut advice = Vec::new();
    let mut drive_known = false;
    match find(s, "smart") {
        Some(Section {
            missing: Some(tool),
            ..
        }) => points.push((Level::Unknown, super::scan::missing_tool(tool))),
        Some(sec) => match serde_json::from_str::<Value>(&sec.lines.join("\n")) {
            Ok(v) => drive_known = smart(&v, &mut points),
            Err(_) => points.push((
                Level::Unknown,
                "The drive's health report could not be read.".into(),
            )),
        },
        None => {}
    }
    if let Some(sec) = find(s, "marked").filter(|s| s.code == Some(0)) {
        let n = sec
            .lines
            .iter()
            .filter(|l| l.trim().parse::<u64>().is_ok())
            .count() as u64;
        points.push(if n == 0 {
            (
                Level::Good,
                "The filesystem has no blocks marked bad.".into(),
            )
        } else {
            (
                Level::Note,
                format!(
                    "{} marked bad by the filesystem and no longer used. See them in the Block types tab.",
                    count(n, "block is", "blocks are")
                ),
            )
        });
    }
    if counters.is_empty()
        && let Some(n) = find(s, "header")
            .and_then(|h| field(&h.lines, "FS Error count"))
            .and_then(|v| v.parse::<u64>().ok())
    {
        points.push((
            Level::Bad,
            format!("ext4 has recorded {}.", count(n, "error", "errors")),
        ));
    }
    points.extend(counters);
    let worst = points.iter().map(|p| p.0).max().unwrap_or(Level::Unknown);
    let (level, headline) = match (worst, drive_known) {
        (Level::Bad, _) => (
            Level::Bad,
            "There are signs of bad blocks or a failing drive.",
        ),
        (Level::Note, _) => (
            Level::Note,
            "The drive works, but there is something to keep an eye on.",
        ),
        (_, true) => (Level::Good, "No bad or dead blocks reported."),
        (_, false) => (
            Level::Unknown,
            "The drive did not report its health, so bad blocks cannot be ruled out.",
        ),
    };
    match level {
        Level::Bad => {
            advice.push("Back up anything you cannot lose now, before testing further.".into());
            advice.push("Loose or worn cables cause some of these errors. If they keep growing after reseating or replacing the cable, replace the drive.".into());
        }
        Level::Note => advice.push(
            "Keep a current backup and check again in a week or two. A rising number means the drive is wearing out."
                .into(),
        ),
        Level::Unknown => advice.push(
            "Use \"Read every block\" below to test the disk directly.".into(),
        ),
        Level::Good => {}
    }
    Report {
        level,
        headline: headline.into(),
        points,
        advice,
        raw: s
            .iter()
            .filter(|s| s.name == "smart")
            .flat_map(|s| s.lines.iter().cloned())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Returns whether the drive gave any health data.
fn smart(v: &Value, out: &mut Vec<(Level, String)>) -> bool {
    let u = |p: &str| v.pointer(p).and_then(Value::as_u64);
    let mut known = false;
    if let Some(passed) = v.pointer("/smart_status/passed").and_then(Value::as_bool) {
        known = true;
        out.push(if passed {
            (
                Level::Good,
                "The drive's own overall health check passes.".into(),
            )
        } else {
            (
                Level::Bad,
                "The drive's own health check says it is failing.".into(),
            )
        });
    }
    // SATA: attribute raw values
    let attr = |id: u64| {
        v.pointer("/ata_smart_attributes/table")?
            .as_array()?
            .iter()
            .find(|a| a.get("id").and_then(Value::as_u64) == Some(id))?
            .pointer("/raw/value")?
            .as_u64()
    };
    if let Some(n) = attr(5) {
        known = true;
        out.push(if n == 0 {
            (
                Level::Good,
                "Dead sectors: none. The drive has not had to swap in any spares.".into(),
            )
        } else {
            (
                Level::Note,
                format!(
                    "Dead sectors: {n} replaced. These went bad and the drive now uses spares instead, so nothing is stored on them."
                ),
            )
        });
    }
    if let Some(n) = attr(197) {
        known = true;
        out.push(if n == 0 {
            (Level::Good, "Unreadable sectors waiting: none.".into())
        } else {
            (
                Level::Bad,
                format!(
                    "Unreadable sectors waiting: {n}. The drive cannot read these now. A file stored there is damaged until the sector is rewritten."
                ),
            )
        });
    }
    if let Some(n) = attr(198)
        && n > 0
    {
        out.push((
            Level::Bad,
            format!("Uncorrectable sectors: {n}. The drive's self-test could not recover them."),
        ));
    }
    // SAS
    if let Some(n) = u("/scsi_grown_defect_list") {
        known = true;
        out.push(if n == 0 {
            (Level::Good, "Dead sectors since manufacture: none.".into())
        } else {
            (
                Level::Note,
                format!("Dead sectors since manufacture: {n}, all replaced with spares."),
            )
        });
    }
    // NVMe
    const LOG: &str = "/nvme_smart_health_information_log";
    if v.pointer(LOG).is_some() {
        known = true;
        let n = |k: &str| u(&format!("{LOG}/{k}"));
        match n("media_errors") {
            Some(0) => out.push((
                Level::Good,
                "Blocks the drive could not read back: none.".into(),
            )),
            Some(e) => out.push((
                Level::Bad,
                format!(
                    "Blocks the drive could not read back: {e} over its lifetime. Data was lost or had to be resent."
                ),
            )),
            None => {}
        }
        if let (Some(spare), Some(min)) = (n("available_spare"), n("available_spare_threshold")) {
            out.push(if spare < min {
                (
                    Level::Bad,
                    format!("Spare blocks left: {spare}%, under the drive's own limit of {min}%. It has nearly run out of replacements for dead blocks."),
                )
            } else if spare < 100 {
                (
                    Level::Note,
                    format!("Spare blocks left: {spare}%. Some flash blocks have died and been replaced, which is normal with age. The drive's limit is {min}%."),
                )
            } else {
                (
                    Level::Good,
                    "Spare blocks left: 100%. None have been needed to replace dead ones.".into(),
                )
            });
        }
        if let Some(p) = n("percentage_used") {
            out.push(if p >= 100 {
                (
                    Level::Note,
                    format!(
                        "Rated write life used: {p}%. The drive is past what it was designed for."
                    ),
                )
            } else {
                (Level::Good, format!("Rated write life used: {p}%."))
            });
        }
        if let Some(w) = n("critical_warning").filter(|&w| w != 0) {
            // the bits NVMe defines
            let bits = [
                "spare blocks are low",
                "temperature is out of range",
                "reliability is degraded",
                "it has switched to read-only",
                "its power-loss backup failed",
            ];
            let said: Vec<&str> = bits
                .iter()
                .enumerate()
                .filter(|(i, _)| w & (1 << i) != 0)
                .map(|(_, s)| *s)
                .collect();
            // too hot is a cooling problem, not a dying drive
            out.push((
                if w == 2 { Level::Note } else { Level::Bad },
                if said.is_empty() {
                    format!("The drive raises a warning (code {w}).")
                } else {
                    format!("The drive warns: {}.", said.join(", "))
                },
            ));
        }
    }
    if !known {
        let why = v
            .pointer("/smartctl/messages")
            .and_then(Value::as_array)
            .and_then(|m| m.iter().find_map(|m| m.get("string")?.as_str()));
        out.push((
            Level::Unknown,
            match why {
                Some(w) => format!("No health data from this drive: {w}"),
                None => "This drive does not report health data. That is common for USB sticks and virtual disks.".into(),
            },
        ));
    }
    known
}

/// Result of [`READ_TEST`]; the second value lists the unreadable blocks,
/// in units of [`READ_BLOCK`].
pub fn interpret_read(s: &[Section]) -> (Report, Vec<u64>) {
    let Some(sec) = find(s, "read") else {
        return (Report::new(Level::Unknown, "The test did not run."), vec![]);
    };
    if let Some(tool) = &sec.missing {
        return (
            Report::new(Level::Unknown, super::scan::missing_tool(tool)),
            vec![],
        );
    }
    let bad: Vec<u64> = sec
        .lines
        .iter()
        .filter_map(|l| l.trim().parse().ok())
        .collect();
    let finished = sec.lines.iter().any(|l| l.contains("Pass completed"));
    let mut r = if !bad.is_empty() {
        let mut r = Report::new(
            Level::Bad,
            format!(
                "{} could not be read{}.",
                count(bad.len() as u64, "block", "blocks"),
                if finished {
                    ""
                } else {
                    ", and the test stopped early"
                }
            ),
        );
        r.advice.push(
            "Back up now. Whatever is stored in those blocks is damaged, and more tend to follow."
                .into(),
        );
        r
    } else if finished && sec.code == Some(0) {
        Report::new(Level::Good, "Every block was read without an error.")
    } else {
        let mut r = Report::new(Level::Unknown, "The test could not finish.");
        if let Some(l) = sec.lines.iter().rfind(|l| !l.trim().is_empty()) {
            r.points.push((Level::Unknown, l.trim().to_string()));
        }
        r
    };
    r.raw = sec.lines.join("\n");
    (r, bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(json: &str) -> Report {
        let s = Section {
            name: "smart".into(),
            code: Some(0),
            missing: None,
            lines: json.lines().map(str::to_string).collect(),
        };
        interpret_health(&[s], vec![])
    }

    fn ata(realloc: u64, pending: u64) -> String {
        format!(
            r#"{{"smart_status":{{"passed":true}},"ata_smart_attributes":{{"table":[
            {{"id":5,"raw":{{"value":{realloc}}}}},{{"id":197,"raw":{{"value":{pending}}}}}]}}}}"#
        )
    }

    #[test]
    fn sata_levels_follow_what_the_sectors_mean() {
        assert_eq!(health(&ata(0, 0)).level, Level::Good);
        // replaced sectors hold nothing: watch, not alarm
        assert_eq!(health(&ata(8, 0)).level, Level::Note);
        // pending sectors are unreadable data, even though SMART "passes"
        assert_eq!(health(&ata(0, 1)).level, Level::Bad);
    }

    #[test]
    fn nvme_media_errors_spare_and_warnings() {
        let log = |media: u32, spare: u32, warn: u32| {
            health(&format!(
                r#"{{"smart_status":{{"passed":true}},"nvme_smart_health_information_log":{{"critical_warning":{warn},"available_spare":{spare},"available_spare_threshold":10,"percentage_used":3,"media_errors":{media}}}}}"#
            ))
            .level
        };
        assert_eq!(log(0, 100, 0), Level::Good);
        assert_eq!(log(0, 90, 0), Level::Note);
        assert_eq!(log(0, 9, 1), Level::Bad);
        assert_eq!(log(2, 100, 0), Level::Bad);
        assert_eq!(log(0, 100, 2), Level::Note);
    }

    #[test]
    fn no_health_data_is_unknown_not_good() {
        let r = health(
            r#"{"smartctl":{"messages":[{"string":"Unknown USB bridge","severity":"error"}]}}"#,
        );
        assert_eq!(r.level, Level::Unknown);
        assert!(r.points[0].1.contains("Unknown USB bridge"));
        assert_eq!(health("garbage").level, Level::Unknown);
        let clean = vec![(Level::Good, "fs fine".to_string())];
        assert_eq!(interpret_health(&[], clean).level, Level::Unknown);
    }

    #[test]
    fn read_test_results() {
        let sec = |code, text: &str| {
            [Section {
                name: "read".into(),
                code: Some(code),
                missing: None,
                lines: text.lines().map(str::to_string).collect(),
            }]
        };
        let (r, _) = interpret_read(&sec(
            0,
            "Pass completed, 0 bad blocks found. (0/0/0 errors)",
        ));
        assert_eq!(r.level, Level::Good);
        let (r, bad) = interpret_read(&sec(0, "100\n101\nPass completed, 2 bad blocks found."));
        assert_eq!((r.level, bad), (Level::Bad, vec![100, 101]));
        let (r, _) = interpret_read(&sec(1, "badblocks: No such device"));
        assert_eq!(r.level, Level::Unknown);
        assert_eq!(
            read_progress("  12.34% done, 0:10 elapsed. (0/0/0 errors)"),
            Some(12.34)
        );
        assert_eq!(read_progress("done"), None);
    }
}
