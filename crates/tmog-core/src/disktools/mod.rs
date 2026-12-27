//! Disk tools: filesystem scan, fragmentation check, block types and bad
//! blocks. Everything here is read-only by contract: the scripts only call
//! tools in their report-only modes, and repairs are described, never run.
//!
//! Reading a filesystem's own structures needs root, so those checks go
//! through [`run`], which asks polkit (`pkexec`). Parsing is separate from
//! running and works on plain text.

pub mod badblocks;
pub mod blocks;
pub mod frag;
pub mod partition;
pub mod run;
pub mod scan;
pub mod space;
pub mod volumes;
pub mod watch;

pub use volumes::{FsKind, Volume};

/// How worrying a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Good,
    /// Could not be determined.
    Unknown,
    /// Worth knowing or watching; not a failure.
    Note,
    Bad,
}

/// A check's result in plain words, plus the tools' own output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub level: Level,
    pub headline: String,
    pub points: Vec<(Level, String)>,
    pub advice: Vec<String>,
    pub raw: String,
}

impl Report {
    pub fn new(level: Level, headline: impl Into<String>) -> Self {
        Report {
            level,
            headline: headline.into(),
            points: Vec::new(),
            advice: Vec::new(),
            raw: String::new(),
        }
    }
}

/// `1.8 TiB`, `512 B`.
pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// `1,234,567`
pub fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "1 sector", "2 sectors".
pub(crate) fn count(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", group_digits(n), if n == 1 { one } else { many })
}

/// Value of a `Key:   value` line (dumpe2fs header style).
pub(crate) fn field<'a>(lines: &'a [String], key: &str) -> Option<&'a str> {
    lines
        .iter()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(':').map(str::trim))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_well() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(2 << 20), "2.0 MiB");
        assert_eq!(human_bytes(3 << 30), "3.0 GiB");
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(1234567), "1,234,567");
        assert_eq!(group_digits(123), "123");
        assert_eq!(count(1, "sector", "sectors"), "1 sector");
        assert_eq!(count(2, "sector", "sectors"), "2 sectors");
    }

    #[test]
    fn field_reads_dumpe2fs_headers() {
        let lines: Vec<String> = [
            "Filesystem volume name:   root",
            "Block count:              102400",
            "not a field",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(field(&lines, "Block count"), Some("102400"));
        assert_eq!(field(&lines, "Filesystem volume name"), Some("root"));
        assert_eq!(field(&lines, "Inode count"), None);
    }
}
