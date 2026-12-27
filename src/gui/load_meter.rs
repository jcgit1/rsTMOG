//! Load averages as three small meters, in the status footer and on the
//! Summary page.

use tmog_core::loadavg::LoadAvg;

const METER: egui::Vec2 = egui::vec2(40.0, 8.0);
const ROW_METER: egui::Vec2 = egui::vec2(64.0, 9.0);

/// Part of the meter to fill. A full meter is one runnable task per CPU
/// thread; load can go past that, and the meter then stays full.
fn fill(load: f64, threads: usize) -> f32 {
    (load / threads.max(1) as f64).clamp(0.0, 1.0) as f32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shade {
    Normal,
    High,
    Over,
}

/// A small framed meter, `frac` of it filled.
pub fn paint(ui: &egui::Ui, rect: egui::Rect, frac: f32, shade: Shade) {
    let v = ui.visuals();
    let color = match (shade, v.dark_mode) {
        (Shade::Over, true) => egui::Color32::from_rgb(220, 90, 90),
        (Shade::Over, false) => egui::Color32::from_rgb(180, 40, 40),
        (Shade::High, true) => egui::Color32::from_rgb(230, 176, 90),
        (Shade::High, false) => egui::Color32::from_rgb(170, 110, 0),
        (Shade::Normal, true) => egui::Color32::from_rgb(90, 160, 230),
        (Shade::Normal, false) => egui::Color32::from_rgb(30, 100, 180),
    };
    ui.painter().rect_filled(rect, 1.0, v.extreme_bg_color);
    let mut bar = rect;
    // anything above nothing shows at least a sliver
    let w = rect.width() * frac;
    bar.set_width(if frac > 0.0 { w.max(1.5) } else { 0.0 });
    ui.painter().rect_filled(bar, 1.0, color);
    let edge = egui::Stroke::new(1.0_f32, v.weak_text_color());
    ui.painter()
        .rect_stroke(rect, 1.0, edge, egui::StrokeKind::Outside);
}

/// Blue with room to spare, amber when nearly full, red when tasks wait.
fn shade(load: f64, threads: usize) -> Shade {
    match load / threads.max(1) as f64 {
        p if p > 1.0 => Shade::Over,
        p if p >= 0.7 => Shade::High,
        _ => Shade::Normal,
    }
}

/// How many tasks fill a meter: the CPU threads the sampler sees.
pub fn threads(s: &crate::sampler::Snapshot) -> usize {
    match s.per_core.len() {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
        n => n,
    }
}

/// The status footer's version: small meters, numbers on hover.
pub fn load_ui(ui: &mut egui::Ui, l: &LoadAvg, threads: usize) {
    let resp = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label("load");
            for (label, load) in [("1m", l.one), ("5m", l.five), ("15m", l.fifteen)] {
                ui.add_space(3.0);
                meter(ui, label, load, threads, METER);
            }
        })
        .response;
    resp.on_hover_ui(|ui| detail(ui, l, threads));
}

/// The Summary page's version: wider meters, each followed by its number.
pub fn load_row(ui: &mut egui::Ui, l: &LoadAvg, threads: usize) {
    let resp = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (label, load) in [("1m", l.one), ("5m", l.five), ("15m", l.fifteen)] {
                meter(ui, label, load, threads, ROW_METER);
                // room for two digits, so 9.99 → 10.00 moves nothing
                let start = ui.cursor().left();
                let room = egui::WidgetText::from("00.00")
                    .into_galley(ui, None, f32::INFINITY, egui::TextStyle::Body)
                    .size()
                    .x;
                let shown = ui.label(format!("{load:.2}")).rect.right() - start;
                ui.add_space((room - shown).max(0.0) + 8.0);
            }
        })
        .response;
    resp.on_hover_ui(|ui| detail(ui, l, threads));
}

fn meter(ui: &mut egui::Ui, label: &str, load: f64, threads: usize, size: egui::Vec2) {
    ui.label(egui::RichText::new(label).small().weak());
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    paint(ui, rect, fill(load, threads), shade(load, threads));
}

fn detail(ui: &mut egui::Ui, l: &LoadAvg, threads: usize) {
    egui::Grid::new("load_detail").show(ui, |ui| {
        for (label, load) in [
            ("last minute", l.one),
            ("last 5 minutes", l.five),
            ("last 15 minutes", l.fifteen),
        ] {
            ui.label(label);
            ui.monospace(format!("{load:.2}"));
            ui.end_row();
        }
    });
    ui.weak(format!(
        "tasks running or waiting; a full meter is {threads}, one per CPU thread"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_meter_is_one_task_per_thread() {
        assert_eq!(fill(0.0, 32), 0.0);
        assert_eq!(fill(16.0, 32), 0.5);
        assert_eq!(fill(90.0, 32), 1.0);
        assert_eq!(fill(1.0, 0), 1.0); // thread count unknown
        let c = |l| shade(l, 32);
        assert_eq!([c(1.0), c(20.0)], [Shade::Normal; 2]);
        assert_eq!([c(24.0), c(32.0)], [Shade::High; 2]);
        assert_eq!(c(33.0), Shade::Over);
    }

    #[test]
    fn thread_count_comes_from_the_snapshot_when_it_has_cores() {
        let s = crate::sampler::Snapshot {
            per_core: vec![("cpu0".into(), Some(1.0)), ("cpu1".into(), Some(2.0))],
            ..Default::default()
        };
        assert_eq!(threads(&s), 2);
        assert!(threads(&crate::sampler::Snapshot::default()) >= 1);
    }

    /// The meters after a number must stay put when it gains a digit.
    #[test]
    fn numbers_do_not_push_the_meters_around() {
        let width = |one| {
            let l = LoadAvg {
                one,
                five: 1.0,
                fifteen: 1.0,
                running: 1,
                total: 1,
            };
            let mut w = 0.0;
            let _ = egui::Context::default().run(Default::default(), |c| {
                egui::CentralPanel::default().show(c, |ui| {
                    w = ui
                        .horizontal(|ui| load_row(ui, &l, 32))
                        .response
                        .rect
                        .width();
                });
            });
            w
        };
        assert!(width(9.99) > 3.0 * ROW_METER.x);
        assert!((width(9.99) - width(10.0)).abs() < 0.5);
    }

    /// `RSTMOG_SHOTS=dir cargo test shots -- --ignored`
    #[test]
    #[ignore]
    fn load_shots() {
        let dir = std::env::var("RSTMOG_SHOTS").expect("RSTMOG_SHOTS");
        for theme in ["dark", "light"] {
            let out = std::path::Path::new(&dir).join(format!("load-{theme}.png"));
            crate::headless::render_sized(
                super::super::theme_visuals(theme),
                (420, 320),
                &out,
                |c| {
                    egui::CentralPanel::default().show(c, |ui| {
                        for (one, five, fifteen) in [
                            (0.37, 1.07, 1.17),
                            (8.0, 4.0, 2.0),
                            (30.0, 24.0, 12.0),
                            (70.0, 40.0, 28.0),
                        ] {
                            let l = LoadAvg {
                                one,
                                five,
                                fifteen,
                                running: 1,
                                total: 1,
                            };
                            load_ui(ui, &l, 32);
                            load_row(ui, &l, 32);
                            ui.separator();
                        }
                    });
                },
            )
            .unwrap();
        }
    }
}
