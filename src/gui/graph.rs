//! Scrolling history graph widget for egui.
//!
//! Design: history is stored per-series as `Vec<(f64, f64)>` of
//! `(sample_index, value)` pairs — sample_index is a monotonically
//! increasing counter, so the newest sample is always pinned right and a
//! window of the last N samples scrolls left. Autoscale uses a slow
//! follower (peak-hold with decay) so traces don't thrash the y-axis;
//! a quarter grid plus 0/50/100% (percent mode) or 0/peak (rate mode).
//! Pure mapping math (`window_to_ui`) is unit-tested without egui.

use eframe::egui;

/// One trace: a name, a color, and its samples (sample_index, value).
#[derive(Debug, Clone)]
pub struct Trace {
    /// legend label; rendered with the theme pass
    #[allow(dead_code)]
    pub name: String,
    pub color: egui::Color32,
    pub samples: Vec<(u64, f64)>,
}

impl Trace {
    pub fn new(name: impl Into<String>, color: egui::Color32) -> Self {
        Trace {
            name: name.into(),
            color,
            samples: Vec::new(),
        }
    }

    /// Append a sample at `tick`, trimming to `max_len` (keeps newest).
    pub fn push(&mut self, tick: u64, value: f64, max_len: usize) {
        self.samples.push((tick, value));
        if self.samples.len() > max_len {
            let excess = self.samples.len() - max_len;
            self.samples.drain(0..excess);
        }
    }
}

/// Autoscale follower: tracks a decaying peak so the y-range is stable.
#[derive(Debug, Clone, Copy)]
pub struct ScaleFollower {
    peak: f64,
    /// per-tick decay toward the observed max (0.0..1.0; smaller = stiffer)
    decay: f64,
    floor: f64,
}

impl ScaleFollower {
    pub fn new(floor: f64, decay: f64) -> Self {
        ScaleFollower {
            peak: floor,
            decay: decay.clamp(0.0, 1.0),
            floor: floor.max(1e-9),
        }
    }

    /// Feed the max value of the current window; returns the y-max to use.
    pub fn observe(&mut self, window_max: f64) -> f64 {
        let target = window_max.max(self.floor);
        // rise fast, fall slow: never shrink the axis faster than decay
        self.peak = if target > self.peak {
            target
        } else {
            self.peak * (1.0 - self.decay) + target * self.decay
        };
        self.peak.max(self.floor)
    }

    pub fn current(&self) -> f64 {
        self.peak.max(self.floor)
    }
}

/// Map a (tick, value) point into a ui rectangle given the visible tick
/// window and y-max. Pure function so it is testable without a GUI.
///
/// - `ticks`: (oldest_visible_tick, newest_visible_tick)
/// - `y_max`: top of the graph in value units (> 0)
/// - returns ui-space Pos2; values above y_max clamp to the top edge.
pub fn window_to_ui(
    rect: egui::Rect,
    tick: u64,
    value: f64,
    ticks: (u64, u64),
    y_max: f64,
) -> egui::Pos2 {
    let (t0, t1) = ticks;
    let span = (t1.saturating_sub(t0)).max(1) as f64;
    let fx = ((tick.saturating_sub(t0)) as f64 / span).clamp(0.0, 1.0) as f32;
    let fy = (value / y_max.max(1e-9)).clamp(0.0, 1.0) as f32;
    egui::pos2(
        rect.left() + fx * rect.width(),
        rect.bottom() - fy * rect.height(),
    )
}

/// A graph with one or more traces sharing a tick window + autoscale.
#[derive(Debug, Clone)]
pub struct GraphModel {
    pub traces: Vec<Trace>,
    pub newest_tick: u64,
    /// number of samples visible (window width in ticks)
    pub window: usize,
    pub scale: ScaleFollower,
    /// percent mode draws 0/25/50/75/100 gridlines; rate mode 0..peak
    pub percent_mode: bool,
    /// unit suffix for rate-mode axis labels (e.g. " °C"). Empty by
    /// default so CPU/disk/net graphs keep their bare numbers.
    pub unit: String,
    /// Axis values are bytes per second; label them as KB/s, MB/s, GB/s.
    pub bytes_per_sec: bool,
    /// Some((min, max)) overrides the autoscale follower entirely: the
    /// y-axis spans exactly this band (used for temperature, where a
    /// peak-hold 0..peak axis crushes a 58-64 °C swing into a flat
    /// line). None = autoscale as before.
    pub band: Option<(f64, f64)>,
}

/// Live-app ticks flow through `Sampler`; the GUI builds models from
/// stored history and paints them directly, so `advance`/`push` are the
/// headless + test-driven path.
#[allow(dead_code)]
impl GraphModel {
    pub fn new(traces: Vec<Trace>, window: usize, percent_mode: bool) -> Self {
        let floor = if percent_mode { 100.0 } else { 1.0 };
        GraphModel {
            traces,
            newest_tick: 0,
            window: window.max(2),
            scale: ScaleFollower::new(floor, 0.1),
            percent_mode,
            unit: String::new(),
            bytes_per_sec: false,
            band: None,
        }
    }

    /// Advance the model to `tick`, appending each provided value to its
    /// trace (order must match `traces`), recompute the autoscale.
    pub fn advance(&mut self, tick: u64, values: &[f64]) {
        self.newest_tick = tick;
        for (tr, &v) in self.traces.iter_mut().zip(values) {
            tr.push(tick, v, self.window * 2); // keep headroom beyond window
        }
        // observed max across the visible window
        let t0 = self.newest_tick.saturating_sub(self.window as u64);
        let mut mx = 0.0f64;
        for tr in &self.traces {
            for (t, v) in &tr.samples {
                if *t >= t0 {
                    mx = mx.max(*v);
                }
            }
        }
        self.scale.observe(mx);
    }

    pub fn tick_window(&self) -> (u64, u64) {
        (
            self.newest_tick.saturating_sub(self.window as u64),
            self.newest_tick,
        )
    }

    fn axis_label(&self, value: f64) -> String {
        if self.bytes_per_sec {
            fmt_bytes_per_sec(value)
        } else {
            format!("{value:.0}{}", self.unit)
        }
    }

    /// Paint into `rect`: quarter grid, then each trace as a line with a
    /// faint fill under it, broken where samples are missing.
    pub fn paint(&self, ui: &mut egui::Ui, rect: egui::Rect) {
        let painter = ui.painter();
        // band mode: values are shifted by the band floor so mapping is
        // 0..(band span); the follower is bypassed.
        let (y_base, y_max) = match self.band {
            Some((lo, hi)) => (lo, (hi - lo).max(1e-9)),
            None => (0.0, self.scale.current()),
        };
        let ticks = self.tick_window();

        // background + border
        painter.rect_filled(rect, 2.0, egui::Color32::from_gray(18));
        painter.rect_stroke(
            rect,
            2.0,
            egui::Stroke::new(1.0_f32, egui::Color32::from_gray(60)),
            egui::StrokeKind::Inside,
        );

        // horizontal gridlines
        let lines = 4; // 4 divisions on the y-axis in both modes
        for i in 0..=lines {
            let f = i as f32 / lines as f32;
            let y = rect.bottom() - f * rect.height();
            let color = if i == 0 {
                egui::Color32::from_gray(70)
            } else {
                egui::Color32::from_gray(40)
            };
            painter.line_segment(
                [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
                egui::Stroke::new(1.0_f32, color),
            );
            let label = if self.percent_mode {
                Some(format!("{:.0}", f * 100.0_f32))
            } else if i == lines {
                Some(self.axis_label(y_base + y_max))
            } else if i == 2 {
                Some(self.axis_label(y_base + y_max / 2.0))
            } else if i == 0 {
                Some(self.axis_label(y_base))
            } else {
                None
            };
            if let Some(label) = label {
                // inside the frame, vertically centered on the gridline
                // (LEFT_TOP at y-8 put the topmost label on the frame
                // edge where it collided with the column title)
                let (anchor, off) = if i == lines {
                    (egui::Align2::LEFT_TOP, 3.0_f32)
                } else {
                    (egui::Align2::LEFT_CENTER, 0.0_f32)
                };
                painter.text(
                    egui::pos2(rect.left() + 3.0, y + off),
                    anchor,
                    label,
                    egui::FontId::proportional(9.0),
                    egui::Color32::from_gray(110),
                );
            }
        }

        // traces: each unbroken run on its own, so a missing sample leaves
        // a visible gap
        for tr in &self.traces {
            for run in runs(&tr.samples, ticks) {
                let mut pts: Vec<egui::Pos2> = run
                    .iter()
                    .map(|(t, v)| window_to_ui(rect, *t, *v - y_base, ticks, y_max))
                    .collect();
                if let [p] = pts[..] {
                    // one sample between two gaps: a dot, not nothing
                    pts = vec![p - egui::vec2(0.75, 0.0), p + egui::vec2(0.75, 0.0)];
                }
                painter.add(area_under(
                    &pts,
                    rect.bottom(),
                    tr.color.linear_multiply(0.16),
                ));
                // trace line as filled quad segments (not a stroked
                // Shape::line): stroked paths tessellate to feather-AA
                // quads that sample the atlas edge, which the software
                // capture rasterizer clips out. Solid quads render
                // identically in egui's GPU path and in the capture.
                let half = 0.75f32; // ~1.5 px
                for w in pts.windows(2) {
                    let (a, b) = (w[0], w[1]);
                    let (dx, dy) = (b.x - a.x, b.y - a.y);
                    let len = (dx * dx + dy * dy).max(1e-6).sqrt();
                    let (nx, ny) = (-dy / len * half, dx / len * half);
                    painter.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(a.x + nx, a.y + ny),
                            egui::pos2(b.x + nx, b.y + ny),
                            egui::pos2(b.x - nx, b.y - ny),
                            egui::pos2(a.x - nx, a.y - ny),
                        ],
                        tr.color,
                        egui::Stroke::NONE,
                    ));
                }
            }
        }
    }
}

/// The samples inside `window`, split wherever one is missing: a NaN (the
/// read failed) or a skipped tick (the device was away).
fn runs(samples: &[(u64, f64)], window: (u64, u64)) -> Vec<&[(u64, f64)]> {
    samples
        .chunk_by(|a, b| a.1.is_finite() && b.1.is_finite() && b.0 == a.0 + 1)
        .filter(|run| run[0].1.is_finite())
        .filter_map(|run| {
            let from = run.partition_point(|s| s.0 < window.0);
            let to = run.partition_point(|s| s.0 <= window.1);
            (from < to).then(|| &run[from..to])
        })
        .collect()
}

/// Fill between a trace and the baseline. The area under a spiky line is
/// concave, and `Shape::convex_polygon` fans it from the first point, which
/// painted wedges above the trace. One strip of quads follows the line.
fn area_under(pts: &[egui::Pos2], bottom: f32, color: egui::Color32) -> egui::Shape {
    let mut mesh = egui::Mesh::default();
    for p in pts {
        mesh.colored_vertex(*p, color);
        mesh.colored_vertex(egui::pos2(p.x, bottom), color);
    }
    for i in 0..pts.len().saturating_sub(1) as u32 {
        let (top, base) = (i * 2, i * 2 + 1);
        mesh.add_triangle(top, base, top + 2);
        mesh.add_triangle(base, base + 2, top + 2);
    }
    egui::Shape::mesh(mesh)
}

fn fmt_bytes_per_sec(v: f64) -> String {
    let (scaled, unit) = match v {
        v if v >= 1e9 => (v / 1e9, "GB/s"),
        v if v >= 1e6 => (v / 1e6, "MB/s"),
        v if v >= 1e3 => (v / 1e3, "KB/s"),
        v if v > 0.0 => (v, "B/s"),
        _ => return "0".into(),
    };
    if scaled < 10.0 && unit != "B/s" {
        format!("{scaled:.1} {unit}")
    } else {
        format!("{scaled:.0} {unit}")
    }
}

/// Convenience widget: reserve space and paint a `GraphModel`.
pub fn graph_ui(ui: &mut egui::Ui, model: &GraphModel, height: f32) {
    let (rect, _resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    model.paint(ui, rect);
}

/// A graph that leads somewhere. True when it was double-clicked.
pub fn graph_link(ui: &mut egui::Ui, model: &GraphModel, height: f32, hint: &str) -> bool {
    let size = egui::vec2(ui.available_width(), height);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    model.paint(ui, rect);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text_at_pointer(hint)
        .double_clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_to_ui_maps_ends_and_clamps() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 50.0));
        // oldest tick -> left edge; value 0 -> bottom
        let p = window_to_ui(rect, 10, 0.0, (10, 20), 100.0);
        assert_eq!((p.x, p.y), (0.0, 50.0));
        // newest tick -> right edge; value == ymax -> top
        let p = window_to_ui(rect, 20, 100.0, (10, 20), 100.0);
        assert_eq!((p.x, p.y), (100.0, 0.0));
        // mid
        let p = window_to_ui(rect, 15, 50.0, (10, 20), 100.0);
        assert_eq!((p.x, p.y), (50.0, 25.0));
        // out-of-range clamps
        let p = window_to_ui(rect, 5, 999.0, (10, 20), 100.0);
        assert_eq!((p.x, p.y), (0.0, 0.0));
    }

    /// A spike must not shade anything above the line between its
    /// neighbours: the old fan fill reached from the spike to the far left.
    #[test]
    fn fill_stays_under_a_spiky_trace() {
        let ys = [100.0, 100.0, 100.0, 10.0, 100.0, 100.0, 40.0, 100.0];
        let pts: Vec<egui::Pos2> = ys
            .iter()
            .enumerate()
            .map(|(i, y)| egui::pos2(i as f32 * 10.0, *y))
            .collect();
        let egui::Shape::Mesh(mesh) = area_under(&pts, 100.0, egui::Color32::WHITE) else {
            panic!("expected a mesh");
        };
        let line_y = |x: f32| {
            let i = ((x / 10.0) as usize).min(pts.len() - 2);
            let f = (x - pts[i].x) / 10.0;
            pts[i].y + f * (pts[i + 1].y - pts[i].y)
        };
        let mut area = 0.0;
        for tri in mesh.indices.chunks(3) {
            let [a, b, c] = [0, 1, 2].map(|k| mesh.vertices[tri[k] as usize].pos);
            area += ((b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y)).abs() / 2.0;
            let mid = egui::pos2((a.x + b.x + c.x) / 3.0, (a.y + b.y + c.y) / 3.0);
            assert!(
                mid.y >= line_y(mid.x) - 1e-3,
                "filled above the line at {mid:?}"
            );
        }
        // two triangles: 20 wide by 90 and by 60
        assert!((area - 1500.0).abs() < 0.1, "area {area}");
    }

    #[test]
    fn a_missing_sample_splits_the_trace() {
        let nan = f64::NAN;
        let s = [
            (1, 1.0),
            (2, 2.0),
            (3, nan),
            (4, nan),
            (5, 5.0),
            (6, nan),
            (7, 7.0),
            (8, 8.0),
            (11, 11.0),
            (12, 12.0),
        ];
        let ticks = |w| -> Vec<Vec<u64>> {
            let runs = runs(&s, w);
            runs.iter()
                .map(|r| r.iter().map(|s| s.0).collect())
                .collect()
        };
        assert_eq!(
            ticks((0, 20)),
            [vec![1, 2], vec![5], vec![7, 8], vec![11, 12]]
        );
        assert_eq!(ticks((2, 7)), [vec![2], vec![5], vec![7]]);
        assert!(ticks((3, 4)).is_empty());
        assert!(runs(&[], (0, 20)).is_empty());
    }

    /// What is painted, not just how it is split: nothing of the trace's
    /// colour may fall inside the gap, and a lone sample still shows.
    #[test]
    fn the_gap_is_visible() {
        let color = egui::Color32::from_rgb(80, 200, 120);
        let mut tr = Trace::new("t", color);
        tr.samples = (0u64..=60)
            .map(|t| {
                let missing = (20..=40).contains(&t) && t != 30;
                (t, if missing { f64::NAN } else { 50.0 })
            })
            .collect();
        let mut m = GraphModel::new(vec![tr], 60, true);
        m.newest_tick = 60;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 90.0));
        let ctx = egui::Context::default();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| m.paint(ui, rect));
        });
        let fill = color.linear_multiply(0.16);
        let mut spans = Vec::new();
        for s in &out.shapes {
            let r = match &s.shape {
                egui::Shape::Path(p) if p.fill == color => s.shape.visual_bounding_rect(),
                egui::Shape::Mesh(mesh) if mesh.vertices[0].color == fill => mesh.calc_bounds(),
                _ => continue,
            };
            spans.push((r.left(), r.right()));
        }
        let x = |t: u64| window_to_ui(rect, t, 0.0, m.tick_window(), 100.0).x;
        let hit = |t: u64| spans.iter().any(|(l, r)| *l <= x(t) && x(t) <= *r);
        assert!(hit(10) && hit(30) && hit(50), "a trace is missing");
        for t in [21, 25, 29, 31, 35, 39] {
            assert!(!hit(t), "tick {t} is drawn over the gap");
        }
    }

    #[test]
    fn byte_rates_get_units() {
        assert_eq!(fmt_bytes_per_sec(0.0), "0");
        assert_eq!(fmt_bytes_per_sec(500.0), "500 B/s");
        assert_eq!(fmt_bytes_per_sec(1_000.0), "1.0 KB/s");
        assert_eq!(fmt_bytes_per_sec(298_704.0), "299 KB/s");
        assert_eq!(fmt_bytes_per_sec(3_400_000_000.0), "3.4 GB/s");
    }

    #[test]
    fn scale_follower_rises_fast_falls_slow() {
        let mut s = ScaleFollower::new(100.0, 0.1);
        assert_eq!(s.observe(50.0), 100.0); // floor held
        assert_eq!(s.observe(250.0), 250.0); // rises immediately
        let after = s.observe(50.0);
        assert!(after < 250.0 && after > 200.0, "falls slowly, got {after}");
    }

    #[test]
    fn trace_push_trims_to_max_len() {
        let mut tr = Trace::new("t", egui::Color32::WHITE);
        for i in 0..10u64 {
            tr.push(i, i as f64, 4);
        }
        assert_eq!(tr.samples.len(), 4);
        assert_eq!(tr.samples[0].0, 6); // oldest kept is 6
        assert_eq!(tr.samples[3].0, 9);
    }

    #[test]
    fn advance_updates_window_and_scale() {
        let mut g = GraphModel::new(vec![Trace::new("a", egui::Color32::WHITE)], 5, false);
        g.advance(1, &[10.0]);
        g.advance(2, &[80.0]);
        assert_eq!(g.newest_tick, 2);
        assert_eq!(g.tick_window(), (0, 2));
        assert!(g.scale.current() >= 80.0);
    }

    #[test]
    fn advance_trims_older_than_headroom() {
        let mut g = GraphModel::new(vec![Trace::new("a", egui::Color32::WHITE)], 3, false);
        for t in 0..20u64 {
            g.advance(t, &[t as f64]);
        }
        let g_first = g.traces[0].samples.first().unwrap().0;
        // window*2 headroom = keep ~6 newest
        assert!(g_first >= 14, "oldest kept {g_first}");
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    /// The real bug repro: three same-sized graph widgets in one row must
    /// all paint (CPU + GPU + temp). Previously the GPU column drew its
    /// frame but no trace — suspected egui id collision with the CPU graph
    /// via allocate_exact_size.
    #[test]
    fn three_graphs_in_a_row_all_paint() {
        let ctx = egui::Context::default();
        let mk = |name: &str, c: egui::Color32, v: f64| {
            let mut tr = Trace::new(name, c);
            tr.samples = (0u64..60).map(|t| (t, v)).collect();
            let mut m = GraphModel::new(vec![tr], 60, true);
            m.newest_tick = 59;
            m
        };
        let cpu = mk("cpu", egui::Color32::from_rgb(80, 200, 120), 15.0);
        let gpu = mk("gpu", egui::Color32::from_rgb(150, 120, 230), 26.0);
        let full_output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for m in [&cpu, &gpu] {
                        ui.vertical(|ui| {
                            graph_ui(ui, m, 90.0);
                        });
                    }
                });
            });
        });
        let clipped = ctx.tessellate(full_output.shapes, 1.0);
        // count filled quads tinted GPU-purple vs CPU-green
        let mut purple = 0u32;
        let mut green = 0u32;
        for c in &clipped {
            let mesh = match &c.primitive {
                egui::epaint::Primitive::Mesh(m) => m,
                egui::epaint::Primitive::Callback(_) => continue,
            };
            for v in mesh.vertices.iter() {
                let (r, g, b, _a) = (v.color.r(), v.color.g(), v.color.b(), v.color.a());
                if r > 120 && r < 180 && g > 90 && g < 150 && b > 200 {
                    purple += 1;
                }
                if r < 110 && g > 160 && b > 80 && b < 160 {
                    green += 1;
                }
            }
        }
        assert!(green > 0, "CPU trace vertices missing");
        assert!(purple > 0, "GPU trace vertices missing (the bug)");
    }
}

#[cfg(test)]
mod label_tests {
    use super::*;

    /// The top "100" gridline label must render fully INSIDE the frame
    /// (the overlap bug: it sat on the frame's top edge and collided
    /// with the column title above the graph).
    #[test]
    fn percent_top_label_stays_inside_frame() {
        let ctx = egui::Context::default();
        let mut tr = Trace::new("cpu", egui::Color32::from_rgb(80, 200, 120));
        tr.samples = (0u64..60).map(|t| (t, 15.0)).collect();
        let mut m = GraphModel::new(vec![tr], 60, true);
        m.newest_tick = 59;
        let full_output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                graph_ui(ui, &m, 90.0);
            });
        });
        let clipped = ctx.tessellate(full_output.shapes, 1.0);
        // graph frame: find the border rect (gray 60 stroke)
        let mut frame_top = f32::MAX;
        let mut label_rows: Vec<f32> = Vec::new();
        for c in &clipped {
            let mesh = match &c.primitive {
                egui::epaint::Primitive::Mesh(m) => m,
                egui::epaint::Primitive::Callback(_) => continue,
            };
            for v in mesh.vertices.iter() {
                let [r, g, b, _] = v.color.to_array();
                if (60..=61).contains(&r) && (60..=61).contains(&g) {
                    frame_top = frame_top.min(v.pos.y);
                }
                if (109..=111).contains(&r) && (109..=111).contains(&g) && (109..=111).contains(&b)
                {
                    label_rows.push(v.pos.y);
                }
            }
        }
        assert!(frame_top < f32::MAX, "frame border not found");
        assert!(!label_rows.is_empty(), "no gridline labels painted");
        let label_min = label_rows.iter().cloned().fold(f32::INFINITY, f32::min);
        assert!(
            label_min >= frame_top,
            "label pixels above the frame top edge: label_min={label_min} frame_top={frame_top}"
        );
    }
}
