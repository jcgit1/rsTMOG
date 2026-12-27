//! Persistent settings: TOML at `<config_dir>/rstmog/config.toml`.
//! Unknown keys in an existing file survive round-trips (we parse into a
//! map, merge our known fields, and write back in a stable order).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Known, typed settings. Add new fields with serde defaults so old
/// config files keep loading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// "dark" | "green" | "amber" | "blue" | "mono" | "light"
    pub theme: String,
    /// sampling cadence: 500 | 1000 | 2000 ms
    pub refresh_ms: u32,
    /// process table sort: pid|name|cpu|mem|user|threads|command
    pub proc_sort: String,
    pub proc_sort_desc: bool,
    pub proc_tree: bool,
    pub proc_follow: bool,
    /// Disks page: cards | rows (disks too) | hidden (graphs, no partitions)
    pub disk_partitions: String,
    /// What the bottom bar leaves out. New items show until hidden.
    pub status_hidden: Vec<String>,
    /// Notification choices, by hardware identity. A disk without an
    /// entry notifies.
    pub disks: BTreeMap<String, DiskNotices>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskNotices {
    pub low_inodes: bool,
    /// unix seconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_inodes_silenced_until: Option<u64>,
}

impl Default for DiskNotices {
    fn default() -> Self {
        DiskNotices {
            low_inodes: true,
            low_inodes_silenced_until: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    On,
    Silenced { until: u64 },
    Off,
}

pub const SILENCE_DAYS: u64 = 30;
const SILENCE_SECS: u64 = SILENCE_DAYS * 86_400;

impl Settings {
    pub fn inode_notice(&self, disk_id: &str, now: u64) -> Notice {
        match self.disks.get(disk_id) {
            Some(d) if !d.low_inodes => Notice::Off,
            // An end further away than a silence can last means the clock
            // was wrong when it was set.
            Some(DiskNotices {
                low_inodes_silenced_until: Some(until),
                ..
            }) if *until > now && until - now <= SILENCE_SECS => Notice::Silenced { until: *until },
            _ => Notice::On,
        }
    }

    pub fn silence_inode_notice(&mut self, disk_id: &str, now: u64) {
        let d = self.disks.entry(disk_id.to_string()).or_default();
        d.low_inodes_silenced_until = Some(now + SILENCE_SECS);
    }

    /// Turns the notice on or off, and ends any silence.
    pub fn set_inode_notice(&mut self, disk_id: &str, on: bool) {
        if on {
            self.disks.remove(disk_id);
        } else {
            let d = DiskNotices {
                low_inodes: false,
                ..Default::default()
            };
            self.disks.insert(disk_id.to_string(), d);
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: "dark".into(),
            refresh_ms: 1000,
            proc_sort: "cpu".into(),
            proc_sort_desc: true,
            proc_tree: false,
            proc_follow: false,
            disk_partitions: "cards".into(),
            status_hidden: Vec::new(),
            disks: BTreeMap::new(),
        }
    }
}

/// Config file location: `$XDG_CONFIG_HOME` (via `dirs`) or
/// `~/.config`, then `rstmog/config.toml`.
pub fn default_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("rstmog")
        .join("config.toml")
}

/// Load; missing file → Default. A corrupt file is returned as an Err
/// (the GUI shows a warning and falls back to defaults; we never silently
/// discard a user's settings). Values are normalized, so a hand-edited
/// `refresh_ms = 0` cannot spin the sampler at 100% CPU.
pub fn load(path: &Path) -> Result<Settings, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let mut s: Settings =
                toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            normalize(&mut s);
            Ok(s)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

/// Serialize with unknown keys preserved: we round-trip through a
/// toml::Value map so user-added future keys survive. If the existing file
/// does not parse, it is copied to `config.toml.bak` before being replaced,
/// so a typo never silently wipes the user's settings.
pub fn save(path: &Path, s: &Settings) -> Result<(), String> {
    let mut map: toml::Table = match std::fs::read_to_string(path) {
        Ok(text) => match text.parse::<toml::Table>() {
            Ok(existing) => existing,
            Err(_) => {
                let bak = path.with_extension("toml.bak");
                std::fs::write(&bak, &text)
                    .map_err(|e| format!("back up unparsable {}: {e}", path.display()))?;
                toml::Table::new()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let known = s.clone().into_table()?;
    for (k, v) in known {
        map.insert(k, v);
    }
    let text = toml::to_string_pretty(&map).map_err(|e| format!("serialize: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create dir: {e}"))?;
    }
    // atomic-ish: write temp then rename
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("write: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename: {e}"))?;
    Ok(())
}

impl Settings {
    fn into_table(self) -> Result<toml::Table, String> {
        let mut t = toml::Table::new();
        t.insert("theme".into(), self.theme.into());
        t.insert("refresh_ms".into(), self.refresh_ms.into());
        t.insert("proc_sort".into(), self.proc_sort.into());
        t.insert("proc_sort_desc".into(), self.proc_sort_desc.into());
        t.insert("proc_tree".into(), self.proc_tree.into());
        t.insert("proc_follow".into(), self.proc_follow.into());
        t.insert("disk_partitions".into(), self.disk_partitions.into());
        t.insert("status_hidden".into(), self.status_hidden.into());
        let disks = toml::Value::try_from(self.disks).map_err(|e| format!("serialize: {e}"))?;
        t.insert("disks".into(), disks);
        Ok(t)
    }
}

/// Validate-and-normalize loaded values: refresh clamps to the supported
/// ladder; an unknown theme, process sort or partition display falls back
/// to its default.
pub fn normalize(s: &mut Settings) {
    const THEMES: [&str; 6] = ["dark", "green", "amber", "blue", "mono", "light"];
    if !THEMES.contains(&s.theme.as_str()) {
        s.theme = "dark".into();
    }
    s.refresh_ms = match s.refresh_ms {
        0..=700 => 500,
        701..=1500 => 1000,
        _ => 2000,
    };
    const SORTS: [&str; 7] = ["pid", "name", "cpu", "mem", "user", "threads", "command"];
    if !SORTS.contains(&s.proc_sort.as_str()) {
        s.proc_sort = "cpu".into();
    }
    if !["cards", "rows", "hidden"].contains(&s.disk_partitions.as_str()) {
        s.disk_partitions = "cards".into();
    }
}

/// For tests: parse a map form directly (bypasses files).
#[allow(dead_code)]
fn as_map(s: &Settings) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("theme".into(), s.theme.clone());
    m.insert("refresh_ms".into(), s.refresh_ms.to_string());
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_layout_is_saved_and_a_wrong_one_becomes_cards() {
        let p = tmpdir("partitions").join("config.toml");
        let mut s = Settings::default();
        assert_eq!(s.disk_partitions, "cards");
        s.disk_partitions = "rows".into();
        save(&p, &s).unwrap();
        assert_eq!(load(&p).unwrap().disk_partitions, "rows");
        s.disk_partitions = "tiles".into();
        normalize(&mut s);
        assert_eq!(s.disk_partitions, "cards");
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rstmog-settings-test-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn missing_file_is_defaults() {
        let s = load(Path::new("/nonexistent/rstmog/config.toml")).unwrap();
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn round_trip_exact() {
        let dir = tmpdir("rt");
        let path = dir.join("config.toml");
        let s = Settings {
            theme: "amber".into(),
            refresh_ms: 500,
            proc_tree: true,
            ..Default::default()
        };
        save(&path, &s).unwrap();
        let back = load(&path).unwrap();
        assert_eq!(back, s);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn disk_notices_are_saved_per_disk_and_expire() {
        let dir = tmpdir("disks");
        let path = dir.join("config.toml");
        let now = 1_800_000_000;
        let mut s = Settings::default();
        s.silence_inode_notice("eui.0025 \"x\"", now);
        s.set_inode_notice("naa.5000", false);
        save(&path, &s).unwrap();
        let mut back = load(&path).unwrap();
        assert_eq!(back, s);
        let id = "eui.0025 \"x\"";
        let until = now + 30 * 86_400;
        assert_eq!(back.inode_notice(id, now), Notice::Silenced { until });
        assert_eq!(back.inode_notice(id, until), Notice::On);
        assert_eq!(back.inode_notice(id, now - 86_400), Notice::On);
        assert_eq!(back.inode_notice("naa.5000", until), Notice::Off);
        assert_eq!(back.inode_notice("another", now), Notice::On);
        back.set_inode_notice("naa.5000", true);
        back.set_inode_notice(id, true);
        save(&path, &back).unwrap();
        assert_eq!(load(&path).unwrap(), Settings::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_keys_survive() {
        let dir = tmpdir("unk");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "theme = \"green\"\nrefresh_ms = 2000\nfuture_widget.enabled = true\n",
        )
        .unwrap();
        let mut s = load(&path).unwrap();
        s.theme = "blue".into();
        save(&path, &s).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("future_widget"), "unknown key lost:\n{text}");
        let back = load(&path).unwrap();
        assert_eq!(back.theme, "blue");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_file_errors_not_silent() {
        let dir = tmpdir("corrupt");
        let path = dir.join("config.toml");
        std::fs::write(&path, "this is = = not toml").unwrap();
        assert!(load(&path).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_backs_up_an_unparsable_file() {
        let dir = tmpdir("backup");
        let path = dir.join("config.toml");
        let broken = "theme = \"amber\"\nrefresh_ms = = 500\n";
        std::fs::write(&path, broken).unwrap();
        save(&path, &Settings::default()).unwrap();
        let bak = std::fs::read_to_string(dir.join("config.toml.bak")).unwrap();
        assert_eq!(bak, broken, "original text must be preserved");
        assert_eq!(load(&path).unwrap(), Settings::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_normalizes_out_of_range_values() {
        let dir = tmpdir("norm");
        let path = dir.join("config.toml");
        std::fs::write(&path, "refresh_ms = 0\ntheme = \"hotpink\"\n").unwrap();
        let s = load(&path).unwrap();
        assert_eq!(s.refresh_ms, 500);
        assert_eq!(s.theme, "dark");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn partial_file_uses_defaults() {
        let dir = tmpdir("partial");
        let path = dir.join("config.toml");
        std::fs::write(&path, "theme = \"mono\"\n").unwrap();
        let s = load(&path).unwrap();
        assert_eq!(s.theme, "mono");
        assert_eq!(s.refresh_ms, 1000); // serde(default)
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn normalize_ladders() {
        let mut s = Settings {
            theme: "hotpink".into(),
            refresh_ms: 750,
            proc_sort: "bogus".into(),
            ..Default::default()
        };
        normalize(&mut s);
        assert_eq!(s.theme, "dark");
        assert_eq!(s.refresh_ms, 1000);
        assert_eq!(s.proc_sort, "cpu");
        let mut s2 = Settings {
            refresh_ms: 100,
            ..Default::default()
        };
        normalize(&mut s2);
        assert_eq!(s2.refresh_ms, 500);
    }

    #[test]
    fn save_creates_app_dir() {
        let dir = tmpdir("mkdir");
        let path = dir.join("nested").join("deeper").join("config.toml");
        save(&path, &Settings::default()).unwrap();
        assert!(path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}
