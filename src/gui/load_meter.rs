//! Load averages in the status footer, as three small meters.

use tmog_core::loadavg::LoadAvg;

const METER: egui::Vec2 = egui::vec2(40.0, 8.0);

/// Part of the meter to fill. A full meter is one runnable task per CPU
/// thread; load can go past that, and the meter then stays full.
fn fill(load: f64, threads: usize) -> f32 {
    (load / threads.max(1) as f64).clamp(0.0, 1.0) as f32
}

/// Blue with room to spare, amber when nearly full, red when tasks wait.
fn color(load: f64, threads: usize, dark: bool) -> egui::Color32 {
    let per_thread = load / threads.max(1) as f64;
    match (per_thread, dark) {
        (p, true) if p > 1.0 => egui::Color32::from_rgb(220, 90, 90),
        (p, false) if p > 1.0 => egui::Color32::from_rgb(180, 40, 40),
        (p, true) if p >= 0.7 => egui::Color32::from_rgb(230, 176, 90),
        (p, false) if p >= 0.7 => egui::Color32::from_rgb(170, 110, 0),
        (_, true) => egui::Color32::from_rgb(90, 160, 230),
        (_, false) => egui::Color32::from_rgb(30, 100, 180),
    }
}

pub fn load_ui(ui: &mut egui::Ui, l: &LoadAvg, threads: usize) {
    let resp = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label("load");
            for (label, load) in [("1m", l.one), ("5m", l.five), ("15m", l.fifteen)] {
                ui.add_space(3.0);
                ui.label(egui::RichText::new(label).small().weak());
                let (rect, _) = ui.allocate_exact_size(METER, egui::Sense::hover());
                let v = ui.visuals();
                ui.painter().rect_filled(rect, 1.0, v.extreme_bg_color);
                let mut bar = rect;
                // any load at all shows at least a sliver
                let w = METER.x * fill(load, threads);
                bar.set_width(if load > 0.0 { w.max(1.5) } else { 0.0 });
                ui.painter()
                    .rect_filled(bar, 1.0, color(load, threads, v.dark_mode));
                let edge = egui::Stroke::new(1.0_f32, v.weak_text_color());
                ui.painter()
                    .rect_stroke(rect, 1.0, edge, egui::StrokeKind::Outside);
            }
        })
        .response;
    resp.on_hover_ui(|ui| {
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
    });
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
        let c = |l| color(l, 32, true);
        assert_eq!(c(1.0), c(20.0));
        assert_ne!(c(20.0), c(24.0));
        assert_eq!(c(24.0), c(32.0));
        assert_ne!(c(32.0), c(33.0));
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
                (420, 170),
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
                            ui.separator();
                        }
                    });
                },
            )
            .unwrap();
        }
    }
}
