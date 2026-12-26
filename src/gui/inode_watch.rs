//! Low-inode notifications: a background check of every disk, the window
//! that reports a low one, and the per-disk choices under Settings.

use super::disk_tools::{file_room_advice, room_color, room_left};
use eframe::egui::{self, RichText};
use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tmog_core::disktools::space::{ROOM_CRITICAL, ROOM_LOW};
use tmog_core::disktools::watch::{self, DiskRoom};
use tmog_core::settings::{Notice, SILENCE_DAYS, Settings};

const EVERY: Duration = Duration::from_secs(60);
/// A filesystem hovering around the limit must climb this far before
/// dropping below it counts as news again.
const RECOVERED: f64 = ROOM_LOW + 2.0;

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Default)]
pub struct InodeWatch {
    rx: Option<Receiver<Vec<DiskRoom>>>,
    disks: Vec<DiskRoom>,
    /// (disk id, mount) the user has read about, and whether it was
    /// critical then
    told: HashMap<(String, String), bool>,
    open: Option<(DiskRoom, bool)>,
}

fn low(d: &DiskRoom) -> impl Iterator<Item = (String, bool)> + '_ {
    d.rooms.iter().filter_map(|(v, r)| {
        let p = r.free_percent().filter(|&p| p < ROOM_LOW)?;
        Some((v.mounts.first()?.clone(), p < ROOM_CRITICAL))
    })
}

impl InodeWatch {
    /// Never checks this machine's disks: what it finds would move the
    /// Settings window around, or cover it.
    #[cfg(test)]
    pub fn off() -> Self {
        InodeWatch {
            rx: Some(channel().1),
            ..Default::default()
        }
    }

    /// Start checking on the first call, then take in new results. The
    /// check runs on its own thread because a failing disk can block it.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let rx = self.rx.get_or_insert_with(|| {
            let (tx, rx) = channel();
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("rstmog-inodes".into())
                .spawn(move || {
                    while tx.send(watch::scan(Path::new("/"))).is_ok() {
                        ctx.request_repaint();
                        std::thread::sleep(EVERY);
                    }
                });
            rx
        });
        if let Some(disks) = rx.try_iter().last() {
            self.take(disks);
        }
    }

    fn take(&mut self, disks: Vec<DiskRoom>) {
        for d in &disks {
            for (v, r) in &d.rooms {
                if let Some(m) = v.mounts.first()
                    && r.free_percent().is_some_and(|p| p >= RECOVERED)
                {
                    self.told.remove(&(d.id.clone(), m.clone()));
                }
            }
        }
        self.disks = disks;
    }

    /// First disk with something new to say that is not silenced or off.
    fn next(&self, settings: &Settings, now: u64) -> Option<DiskRoom> {
        let news = |d: &DiskRoom| {
            low(d).any(|(mount, critical)| {
                self.told
                    .get(&(d.id.clone(), mount))
                    .is_none_or(|&was| critical && !was)
            })
        };
        self.disks
            .iter()
            .find(|d| settings.inode_notice(&d.id, now) == Notice::On && news(d))
            .cloned()
    }

    /// Draw the notification if one is due. True when `settings` changed
    /// and need saving.
    pub fn modal(&mut self, ctx: &egui::Context, settings: &mut Settings, now: u64) -> bool {
        if self.open.is_none() {
            self.open = self.next(settings, now).map(|d| (d, false));
        }
        let Some((disk, silence)) = &mut self.open else {
            return false;
        };
        let ok = egui::Modal::new(egui::Id::new("low-inodes"))
            .show(ctx, |ui| modal_ui(ui, disk, silence))
            .inner;
        if !ok {
            return false;
        }
        let (disk, silence) = (disk.clone(), *silence);
        self.open = None;
        for (mount, critical) in low(&disk) {
            self.told.insert((disk.id.clone(), mount), critical);
        }
        if silence {
            settings.silence_inode_notice(&disk.id, now);
        }
        silence
    }

    /// The Disks section of Settings. True when `settings` changed.
    pub fn settings_ui(&self, ui: &mut egui::Ui, settings: &mut Settings, now: u64) -> bool {
        let mut changed = false;
        ui.label("Notify me when these disks run low on inodes:");
        if self.disks.is_empty() {
            ui.weak("No disks found.");
        }
        egui::ScrollArea::vertical()
            .id_salt("disk_notices")
            .max_height(150.0)
            .show(ui, |ui| {
                for d in &self.disks {
                    let state = settings.inode_notice(&d.id, now);
                    let mut on = state != Notice::Off;
                    if ui.checkbox(&mut on, d.title()).changed() {
                        settings.set_inode_notice(&d.id, on);
                        changed = true;
                    }
                    if let Notice::Silenced { until } = state {
                        ui.indent(&d.id, |ui| {
                            ui.horizontal(|ui| {
                                let days = (until - now).div_ceil(86_400);
                                let s = if days == 1 { "" } else { "s" };
                                ui.weak(format!("Silenced for {days} more day{s}"));
                                if ui.small_button("Notify again").clicked() {
                                    settings.set_inode_notice(&d.id, true);
                                    changed = true;
                                }
                            });
                        });
                    }
                }
            });
        changed
    }
}

/// True when OK was clicked.
fn modal_ui(ui: &mut egui::Ui, disk: &DiskRoom, silence: &mut bool) -> bool {
    ui.set_width(460.0);
    ui.heading("Low on inodes");
    ui.label(RichText::new(disk.title()).strong());
    ui.separator();
    for (v, r) in &disk.rooms {
        let Some(advice) = file_room_advice(v, r) else {
            continue;
        };
        ui.label(RichText::new(v.label()).strong());
        ui.colored_label(room_color(ui, r.free_percent()), room_left(r));
        ui.label(advice);
        ui.add_space(6.0);
    }
    ui.separator();
    ui.checkbox(
        silence,
        format!("Silence this notification for {SILENCE_DAYS} days"),
    )
    .on_hover_text("For this disk only. Change it under Settings, Disks.");
    ui.add_space(4.0);
    ui.vertical_centered(|ui| ui.button("    OK    ").clicked())
        .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmog_core::disktools::{Volume, space::FileRoom};

    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 86_400;

    fn disk(name: &str, fs: &str, free: u64) -> DiskRoom {
        let room = if fs == "btrfs" {
            FileRoom::Metadata {
                total: 100 << 30,
                free: free << 30,
            }
        } else {
            FileRoom::Inodes {
                total: 100_000,
                free: free * 1000,
            }
        };
        DiskRoom {
            name: name.into(),
            id: format!("id-{name}"),
            model: Some("Example Disk".into()),
            rooms: vec![(
                Volume {
                    kname: format!("{name}1"),
                    mapper: None,
                    fs_type: fs.into(),
                    mounts: vec![format!("/{name}")],
                    size_bytes: 1 << 40,
                },
                room,
            )],
        }
    }

    fn text_pos(out: &egui::FullOutput, want: &str) -> Option<egui::Pos2> {
        fn find(s: &egui::Shape, want: &str) -> Option<egui::Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text().contains(want) => {
                    Some(t.visual_bounding_rect().center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, want)),
                _ => None,
            }
        }
        out.shapes.iter().find_map(|s| find(&s.shape, want))
    }

    /// Runs frames, clicking each text in turn; returns the last frame and
    /// whether any frame asked for a save.
    fn drive(
        ctx: &egui::Context,
        clicks: &[&str],
        mut ui: impl FnMut(&egui::Context) -> bool,
    ) -> (egui::FullOutput, bool) {
        let mut save = false;
        let mut frame = |events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                events,
                ..Default::default()
            };
            ctx.run(raw, |ctx| save |= ui(ctx))
        };
        frame(vec![]);
        let mut out = frame(vec![]);
        for c in clicks {
            let pos = text_pos(&out, c).unwrap_or_else(|| panic!("no {c:?} on screen"));
            let press = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(vec![egui::Event::PointerMoved(pos)]);
            frame(vec![press(true)]);
            frame(vec![press(false)]);
            out = frame(vec![]);
        }
        (out, save)
    }

    #[test]
    fn ok_closes_the_window_until_it_gets_worse_or_comes_back() {
        let ctx = egui::Context::default();
        let mut s = Settings::default();
        let mut w = InodeWatch::default();
        w.take(vec![disk("sda", "ext4", 50), disk("sdb", "ext4", 9)]);
        let (out, _) = drive(&ctx, &[], |c| w.modal(c, &mut s, NOW));
        for want in ["Low on inodes", "sdb (Example Disk)", "9,000 of 100,000"] {
            assert!(text_pos(&out, want).is_some(), "{want}");
        }
        let (out, save) = drive(&ctx, &["OK"], |c| w.modal(c, &mut s, NOW));
        assert!(text_pos(&out, "Low on inodes").is_none());
        assert!(!save && s == Settings::default());

        // still low, and wavering around the limit: nothing new
        for free in [8, 11, 9] {
            w.take(vec![disk("sdb", "ext4", free)]);
            assert_eq!(w.next(&s, NOW), None, "{free}");
        }
        w.take(vec![disk("sdb", "ext4", 4)]);
        assert!(w.next(&s, NOW).is_some(), "critical is news");
        drive(&ctx, &["OK"], |c| w.modal(c, &mut s, NOW));
        assert_eq!(w.next(&s, NOW), None);
        w.take(vec![disk("sdb", "ext4", 40)]);
        w.take(vec![disk("sdb", "ext4", 9)]);
        assert!(w.next(&s, NOW).is_some(), "recovered, then low again");
    }

    #[test]
    fn silencing_covers_that_disk_only_for_thirty_days() {
        let ctx = egui::Context::default();
        let mut s = Settings::default();
        let mut w = InodeWatch::default();
        w.take(vec![disk("sda", "ext4", 9), disk("sdb", "btrfs", 3)]);
        let clicks = ["Silence this notification for 30 days", "OK"];
        let (out, save) = drive(&ctx, &clicks, |c| w.modal(c, &mut s, NOW));
        assert!(save);
        assert!(text_pos(&out, "sdb (Example Disk)").is_some(), "next disk");

        // a restart forgets what was read, but not what was silenced
        let mut w = InodeWatch::default();
        w.take(vec![disk("sda", "ext4", 1)]);
        assert_eq!(w.next(&s, NOW + 30 * DAY - 1), None);
        assert!(w.next(&s, NOW + 30 * DAY).is_some());
    }

    #[test]
    fn settings_turn_each_disk_off_and_lift_a_silence() {
        let ctx = egui::Context::default();
        let mut s = Settings::default();
        let mut w = InodeWatch::default();
        w.take(vec![disk("sda", "ext4", 9), disk("sdb", "ext4", 50)]);
        s.silence_inode_notice("id-sda", NOW);
        let show = |clicks: &[&str], s: &mut Settings| {
            drive(&ctx, clicks, |c| {
                egui::CentralPanel::default()
                    .show(c, |ui| w.settings_ui(ui, s, NOW))
                    .inner
            })
        };
        let (out, _) = show(&[], &mut s);
        assert!(text_pos(&out, "Silenced for 30 more days").is_some());
        let (_, save) = show(&["Notify again", "sdb (Example Disk)"], &mut s);
        assert!(save);
        assert_eq!(s.inode_notice("id-sda", NOW), Notice::On);
        assert_eq!(s.inode_notice("id-sdb", NOW), Notice::Off);
    }

    /// `RSTMOG_SHOTS=dir cargo test shots -- --ignored`
    #[test]
    #[ignore]
    fn shots() {
        let dir = std::env::var("RSTMOG_SHOTS").expect("RSTMOG_SHOTS");
        let live = watch::scan(Path::new("/"));
        for theme in ["dark", "light"] {
            let v = || crate::gui::theme_visuals(theme);
            let mut s = Settings::default();
            let mut w = InodeWatch::default();
            let mut both = disk("sda", "ext4", 8);
            both.rooms.extend(disk("sda", "btrfs", 3).rooms);
            w.take(vec![both]);
            let out = Path::new(&dir).join(format!("modal-{theme}.png"));
            crate::headless::render(v(), &out, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| ui.heading("Disks"));
                w.modal(ctx, &mut s, NOW);
            })
            .unwrap();
            w.take(live.clone());
            if let Some(d) = live.first() {
                s.silence_inode_notice(&d.id, NOW);
            }
            let out = Path::new(&dir).join(format!("settings-{theme}.png"));
            crate::headless::render(v(), &out, |ctx| {
                egui::Window::new("Settings").show(ctx, |ui| w.settings_ui(ui, &mut s, NOW));
            })
            .unwrap();
        }
    }
}
