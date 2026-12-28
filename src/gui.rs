//! egui/eframe frontend. v1 shell: sidebar nav, page stack, tick loop,
//! status footer. The live data is in `Sampler`'s `Snapshot`.

pub mod disk_tools;
mod gpu_procs;
pub mod graph;
pub mod inode_watch;
mod load_meter;
pub mod mem_dump;
pub mod pages;
pub mod partitions;
pub mod proc_table;
mod status_bar;
mod terminal;

use crate::bg::SamplerHandle;
use eframe::egui;
use std::sync::Arc;
use tmog_core::settings::Settings;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Page {
    Summary,
    Cpu,
    Gpu,
    Memory,
    Disks,
    Network,
    Thermals,
    Processes,
    GpuProcesses,
    System,
}

pub struct App {
    sampler: SamplerHandle,
    /// latest snapshot for the current frame; the UI thread never blocks
    /// on a tick (the sampler thread publishes a fresh Arc each cycle)
    snap: Arc<crate::sampler::Snapshot>,
    page: Page,
    settings: Settings,
    /// where settings are saved; tests must not write the user's own
    settings_path: std::path::PathBuf,
    proc_state: proc_table::ProcTableState,
    gpu_procs: gpu_procs::GpuProcs,
    /// GPU Processes is in the list on the left
    gpu_procs_tab: bool,
    /// text to place on the clipboard next update (Copy command line)
    clipboard_text: Option<String>,
    persisted: bool,
    applied_theme: Option<String>,
    /// system tray (None on sessions without tray support)
    tray: Option<crate::traythread::TrayHandle>,
    /// settings dialog visibility (gear button in the sidebar footer)
    show_settings: bool,
    /// selected logical core on the CPU page (None = no core panel)
    cpu_core_panel: Option<usize>,
    /// Disks page: the Tools window and any check it is running
    disk_tools: disk_tools::DiskTools,
    /// memory dump window and the dump it is making
    mem_dump: mem_dump::MemDump,
    /// low-inode checks and the window that reports them
    inode_watch: inode_watch::InodeWatch,
    partitions: partitions::Partitions,
    /// last settings-save failure; shown until a later save succeeds
    settings_error: Option<String>,
    timer_started: bool,
    /// async process actions: EndTask runs on a worker thread; results
    /// come back over this channel and become footer toasts
    action_tx: crossbeam_channel::Sender<(proc_table::ProcAction, bool, i32)>,
    action_rx: crossbeam_channel::Receiver<(proc_table::ProcAction, bool, i32)>,
    /// footer toast: (message, when it expires)
    toast: Option<(String, std::time::Instant)>,
}

impl App {
    pub fn new() -> Self {
        // user-configurable cadence (Phase 4 settings dialog; TOML today)
        let settings = match tmog_core::settings::load(&tmog_core::settings::default_path()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("settings: {e} (using defaults)");
                Settings::default()
            }
        };
        let sampler = SamplerHandle::start(settings.refresh_ms);
        let snap = sampler.snapshot();
        let (action_tx, action_rx) = crossbeam_channel::unbounded();
        App {
            sampler,
            snap,
            page: Page::Summary,
            settings: settings.clone(),
            settings_path: tmog_core::settings::default_path(),
            proc_state: proc_table::ProcTableState::from_settings(&settings),
            gpu_procs: Default::default(),
            gpu_procs_tab: false,
            clipboard_text: None,
            persisted: false,
            applied_theme: None,
            tray: None,
            show_settings: false,
            cpu_core_panel: None,
            disk_tools: disk_tools::DiskTools::default(),
            inode_watch: inode_watch::InodeWatch::default(),
            partitions: partitions::Partitions::default(),
            mem_dump: mem_dump::MemDump::default(),
            settings_error: None,
            timer_started: false,
            action_tx,
            action_rx,
            toast: None,
        }
    }

    /// Wire the system tray into the app (real GUI only).
    pub fn with_tray(mut self, tray: Option<crate::traythread::TrayHandle>) -> Self {
        self.tray = tray;
        if let Some(tray) = &self.tray {
            tray.set_refresh(self.settings.refresh_ms);
        }
        self
    }

    /// Drain tray menu events into app behavior.
    fn handle_tray_events(&mut self, ctx: &egui::Context) {
        // second-instance ping: surface the window exactly like tray
        // "Open" (Visible+Focus is the app-internal raise path; Wayland
        // forbids raising from outside)
        if crate::single::surface_requested() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        let Some(tray) = &self.tray else { return };
        while let Some(ev) = tray.try_event() {
            match ev {
                crate::icons::TrayEvent::OpenOrShow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                crate::icons::TrayEvent::Quit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                crate::icons::TrayEvent::SetRefresh(ms) => {
                    self.sampler.set_refresh_ms(ms);
                    self.settings.refresh_ms = ms;
                    if let Err(e) = tmog_core::settings::save(&self.settings_path, &self.settings) {
                        eprintln!("settings save: {e}");
                    }
                    tray.set_refresh(ms);
                }
            }
        }
    }

    /// Start the sampler at a fast cadence for headless capture (fills
    /// history quickly). Not used by the real GUI.
    pub fn new_for_capture(refresh_ms: u32) -> Self {
        let sampler = SamplerHandle::start(refresh_ms);
        let snap = sampler.snapshot();
        let settings = Settings::default();
        let (action_tx, action_rx) = crossbeam_channel::unbounded();
        App {
            sampler,
            snap,
            page: Page::Summary,
            proc_state: proc_table::ProcTableState::from_settings(&settings),
            settings,
            settings_path: std::env::temp_dir()
                .join(format!("rstmog-capture-{}", std::process::id()))
                .join("config.toml"),
            gpu_procs: Default::default(),
            gpu_procs_tab: false,
            clipboard_text: None,
            persisted: false,
            applied_theme: None,
            tray: None,
            show_settings: false,
            cpu_core_panel: None,
            disk_tools: disk_tools::DiskTools::default(),
            inode_watch: inode_watch::InodeWatch::default(),
            partitions: partitions::Partitions::default(),
            mem_dump: mem_dump::MemDump::default(),
            settings_error: None,
            timer_started: false,
            action_tx,
            action_rx,
            toast: None,
        }
    }

    /// The background sampler handle (capture waits on its tick counter).
    pub fn sampler(&self) -> &SamplerHandle {
        &self.sampler
    }

    /// Publish the latest snapshot into the frame slot before a capture.
    pub fn pull_snapshot(&mut self) {
        self.snap = self.sampler.snapshot();
    }

    /// Read what the window would fetch in the background (headless capture).
    pub fn load_partitions(&mut self) {
        self.partitions.read_now(&self.snap);
    }

    /// Wait for the GPU Processes page's data (headless capture). Load needs
    /// two readings.
    pub fn load_gpu_procs(&mut self) {
        self.sampler.request_gpu_procs();
        let users = self.sampler.snapshot();
        let clients = users.gpus.iter().flat_map(|g| &g.clients);
        let pids: Vec<u32> = clients.map(|c| c.pid).collect();
        self.sampler.request_detail(&pids);
        let want = self.sampler.snapshot().tick + 5;
        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while self.sampler.snapshot().tick < want && std::time::Instant::now() < give_up {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.pull_snapshot();
    }

    /// Open the Tools window for the first disk (headless capture).
    pub fn open_disk_tools(&mut self) {
        let snap = self.snap.clone();
        let disk = snap.disks.iter().find(|d| {
            tmog_core::diskstats::is_physical_candidate(&d.name)
                && snap.disk_ids.get(&d.name).is_some_and(|i| !i.partition)
        });
        if let Some(d) = disk {
            self.disk_tools.open_for(&snap, &d.name);
        }
    }

    /// Active theme name (for the headless renderer).
    pub fn theme(&self) -> &str {
        &self.settings.theme
    }

    /// Repaint driver: repaint at the sampler's cadence so the UI reflects
    /// each published snapshot. The repaint period tracks the poll rate via
    /// the shared refresh_ms handle (settings dialog can change it live).
    fn schedule(&mut self, ctx: &egui::Context) {
        if self.timer_started {
            return;
        }
        self.timer_started = true;
        let rt = ctx.clone();
        let refresh = self.sampler.refresh_handle();
        std::thread::spawn(move || {
            loop {
                // floor guards against a 0 ms busy loop
                let ms = (refresh.load(std::sync::atomic::Ordering::Relaxed) as u64).max(50);
                // sleep in small steps so a cadence change takes effect quickly
                let step = std::time::Duration::from_millis(ms.min(100));
                let mut waited = 0u64;
                while waited < ms {
                    std::thread::sleep(step);
                    waited += step.as_millis() as u64;
                }
                rt.request_repaint();
                if rt.input(|i| i.viewport().close_requested()) {
                    break;
                }
            }
        });
    }
}

/// Pids to enrich this frame. `selected` is first (refreshed every tick).
/// `on_screen` follows, in the order the table drew them. `widen_to`, when
/// non-empty, is the rest of the process list: a cmdline filter or a name
/// sort cannot see rows that have not been read yet, so those rotate
/// through the sampler's batch after the rows on screen.
fn detail_interest(selected: Option<u32>, on_screen: &[u32], widen_to: &[u32]) -> Vec<u32> {
    let mut pids = Vec::with_capacity(on_screen.len() + widen_to.len() + 1);
    if let Some(sel) = selected {
        pids.push(sel);
    }
    for &pid in on_screen {
        if Some(pid) != selected {
            pids.push(pid);
        }
    }
    if !widen_to.is_empty() {
        let have: std::collections::HashSet<u32> = pids.iter().copied().collect();
        for &pid in widen_to {
            if !have.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    pids
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // apply the persisted theme (TMOG's phosphor palettes are a
        // signature feature); only re-set when the name actually changes
        if self.applied_theme.as_deref() != Some(self.settings.theme.as_str()) {
            ctx.set_visuals(theme_visuals(&self.settings.theme));
            self.applied_theme = Some(self.settings.theme.clone());
        }
        self.schedule(ctx);
        // tray menu events (Open / refresh-rate / Quit)
        self.handle_tray_events(ctx);
        // place any pending clipboard text (Copy command line)
        if let Some(text) = self.clipboard_text.take() {
            ctx.copy_text(text);
        }
        // grab the latest snapshot published by the sampler thread
        self.snap = self.sampler.snapshot();
        let snap = self.snap.clone();
        let snap = &*snap;

        egui::SidePanel::left("nav")
            .default_width(130.0)
            .show(ctx, |ui| {
                ui.heading("rsTMOG");
                ui.separator();
                for (label, p) in [
                    ("Summary", Page::Summary),
                    ("CPU", Page::Cpu),
                    ("GPU", Page::Gpu),
                    ("Memory", Page::Memory),
                    ("Disks", Page::Disks),
                    ("Network", Page::Network),
                    ("Thermals", Page::Thermals),
                    ("Processes", Page::Processes),
                    ("GPU Processes", Page::GpuProcesses),
                    ("System", Page::System),
                ] {
                    if p == Page::GpuProcesses {
                        if self.gpu_procs_tab {
                            self.gpu_procs_nav(ui);
                        }
                        continue;
                    }
                    if ui.selectable_label(self.page == p, label).clicked() {
                        self.page = p;
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.separator();
                    if ui.button("⚙  Settings").clicked() {
                        self.show_settings = !self.show_settings;
                    }
                });
            });

        // settings dialog (before central so clicks land on top)
        if self.show_settings {
            let mut persist_now = false;
            let mut open = self.show_settings;
            egui::Window::new("Settings")
                .open(&mut open)
                .id(egui::Id::new("rstmog-settings"))
                .resizable(false)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.separator();
                    ui.label(egui::RichText::new("Theme").strong());
                    let mut theme = self.settings.theme.clone();
                    egui::ComboBox::from_id_salt("theme_combo")
                        .selected_text(theme.clone())
                        .show_ui(ui, |ui| {
                            for t in ["dark", "green", "amber", "blue", "mono", "light"] {
                                ui.selectable_value(&mut theme, t.to_string(), t);
                            }
                        });
                    if theme != self.settings.theme {
                        self.settings.theme = theme;
                        // re-apply immediately (update() re-sets visuals when
                        // the applied theme differs)
                        persist_now = true;
                    }
                    ui.separator();
                    ui.label(egui::RichText::new("Poll rate").strong());
                    let mut rate = self.settings.refresh_ms;
                    for ms in [500u32, 1000, 2000] {
                        if ui.radio_value(&mut rate, ms, format!("{ms} ms")).clicked() {
                            self.settings.refresh_ms = rate;
                            self.sampler.set_refresh_ms(rate);
                            if let Some(tray) = &self.tray {
                                tray.set_refresh(rate);
                            }
                            persist_now = true;
                        }
                    }
                    ui.separator();
                    ui.label(egui::RichText::new("Processes").strong());
                    let mut tree = self.settings.proc_tree;
                    if ui
                        .checkbox(&mut tree, "Tree view by default")
                        .on_hover_text("Initial state of the Processes page tree toggle")
                        .changed()
                    {
                        self.settings.proc_tree = tree;
                        self.proc_state.tree = tree;
                        persist_now = true;
                    }
                    let mut follow = self.settings.proc_follow;
                    if ui
                        .checkbox(&mut follow, "Follow selection by default")
                        .changed()
                    {
                        self.settings.proc_follow = follow;
                        self.proc_state.follow = follow;
                        persist_now = true;
                    }
                    ui.separator();
                    let now = inode_watch::unix_now();
                    ui.label(egui::RichText::new("Disks").strong());
                    persist_now |= partitions::layout_ui(ui, &mut self.settings.disk_partitions);
                    ui.add_space(4.0);
                    persist_now |= self.inode_watch.settings_ui(ui, &mut self.settings, now);
                    ui.separator();
                    if ui.button("Save now").clicked() {
                        persist_now = true;
                    }
                    if persist_now {
                        match tmog_core::settings::save(&self.settings_path, &self.settings) {
                            Ok(()) => self.settings_error = None,
                            Err(e) => self.settings_error = Some(e.to_string()),
                        }
                    }
                    if let Some(err) = &self.settings_error {
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 120, 120),
                            format!("save failed: {err}"),
                        );
                    }
                });
            self.show_settings = open;
        }

        let hidden = &mut self.settings.status_hidden;
        if status_bar::show(ctx, snap, hidden, &mut self.toast)
            && let Err(e) = tmog_core::settings::save(&self.settings_path, &self.settings)
        {
            self.toast = Some((format!("settings save failed: {e}"), Self::toast_deadline()));
            self.settings_error = Some(e);
        }

        let snap = self.sampler.snapshot();
        self.snap = snap;
        let snap_arc = self.snap.clone();
        egui::CentralPanel::default().show(ctx, |ui| {
            self.render_central(ui, &snap_arc, self.page);
        });
        self.disk_tools.window(ctx);
        self.mem_dump.window(ctx);
        self.inode_watch.poll(ctx);
        let now = inode_watch::unix_now();
        if self.inode_watch.modal(ctx, &mut self.settings, now)
            && let Err(e) = tmog_core::settings::save(&self.settings_path, &self.settings)
        {
            self.toast = Some((format!("settings save failed: {e}"), Self::toast_deadline()));
            self.settings_error = Some(e);
        }

        // slow tier: enrich what the table actually drew (selection first).
        // A cmdline filter or a name or command sort also walks the rest, because
        // those rows cannot match until cmdline has been read.
        if self.page == Page::Processes {
            use tmog_core::process_table::SortKey;
            let widen: Vec<u32> = if !self.proc_state.filter.is_empty()
                || matches!(self.proc_state.sort, SortKey::Name | SortKey::Command)
            {
                snap_arc.procs.iter().map(|r| r.proc.pid).collect()
            } else {
                Vec::new()
            };
            let pids =
                detail_interest(self.proc_state.selected, &self.proc_state.on_screen, &widen);
            self.sampler.request_detail(&pids);
        }
        if self.page == Page::GpuProcesses {
            self.sampler.request_gpu_procs();
            let pids = detail_interest(self.proc_state.selected, &self.gpu_procs.on_screen, &[]);
            self.sampler.request_detail(&pids);
        }
        // CPU page core panel: enrich the rows it shows (top 60 by CPU),
        // not the pid-sorted core list. The sampler rotates past 25.
        if self.page == Page::Cpu
            && let Some(core) = self.cpu_core_panel
            && let Some(pids) = snap_arc.core_usage.get(&(core as u32))
        {
            let cpu_of = |pid: u32| {
                snap_arc
                    .procs
                    .iter()
                    .find(|r| r.proc.pid == pid)
                    .and_then(|r| r.cpu)
                    .unwrap_or(0.0)
            };
            let mut ranked = pids.clone();
            ranked.sort_by(|a, b| {
                cpu_of(*b)
                    .partial_cmp(&cpu_of(*a))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            ranked.truncate(60);
            self.sampler.request_detail(&ranked);
        }

        // async end-task (and anything else) reporting back: drain into toasts
        self.drain_action_results();

        // execute any action the processes context menu requested
        if let Some(action) = self.proc_state.pending_action.take() {
            self.run_proc_action(action);
        }

        // persist table prefs (sort/tree/follow) when the window closes
        if ctx.input(|i| i.viewport().close_requested()) && !self.persisted {
            self.proc_state.persist_into(&mut self.settings);
            if let Err(e) = tmog_core::settings::save(&self.settings_path, &self.settings) {
                eprintln!("settings save: {e}");
            }
            self.persisted = true;
        }
    }
}

impl App {
    /// Execute a process action without blocking the paint path. Quick ones
    /// run here and show their result as a footer toast at once. end_task
    /// waits (SIGTERM→wait→SIGKILL), so it runs on a short-lived worker
    /// thread that reports over a channel, and its toast comes on a later
    /// frame. A memory dump opens its own window. A thread is cheaper than
    /// a tick-loop state machine here: actions are rare and user-initiated.
    fn run_proc_action(&mut self, a: proc_table::ProcAction) {
        use std::time::Duration;
        use tmog_core::actions;
        // fast, non-blocking actions complete inline. Every kernel-facing
        // call goes through the *_ref API, which refuses a recycled pid.
        let inline = match &a {
            proc_table::ProcAction::EndTask(_) => None,
            proc_table::ProcAction::ForceKill(t) => Some(actions::force_kill_ref(*t)),
            proc_table::ProcAction::Suspend(t) => Some(actions::suspend_ref(*t)),
            proc_table::ProcAction::Resume(t) => Some(actions::resume_ref(*t)),
            proc_table::ProcAction::SetNice(t, nice) => Some(actions::set_nice_ref(*t, *nice)),
            proc_table::ProcAction::CopyCmdline(cmd) => {
                self.clipboard_text = Some(cmd.clone());
                return;
            }
            proc_table::ProcAction::MemoryDump(r) => {
                if !self.mem_dump.open(r.clone()) {
                    let msg = "failed: another memory dump is running".to_string();
                    self.toast = Some((msg, Self::toast_deadline()));
                }
                return;
            }
        };
        if let Some(res) = inline {
            self.report_action(&a, res.ok, res.errno);
            return;
        }
        // EndTask: SIGTERM→grace→SIGKILL off the UI thread.
        if let proc_table::ProcAction::EndTask(t) = a {
            let tx = self.action_tx.clone();
            let _ = std::thread::Builder::new()
                .name("rstmog-endtask".into())
                .spawn(move || {
                    let res = actions::end_task_ref(t, Duration::from_secs(3));
                    // a closed receiver just means the app quit mid-kill
                    let _ = tx.send((proc_table::ProcAction::EndTask(t), res.ok, res.errno));
                });
            self.toast = Some((format!("ending task {}…", t.pid), Self::toast_deadline()));
        }
    }

    /// Record a toast + wake factor for surfacing action results.
    fn toast_deadline() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(4)
    }

    /// Drain async action results into the toast slot.
    fn drain_action_results(&mut self) {
        while let Ok((a, ok, errno)) = self.action_rx.try_recv() {
            self.report_action(&a, ok, errno);
        }
    }

    /// Turn an action outcome into a footer toast (success or errno).
    fn report_action(&mut self, a: &proc_table::ProcAction, ok: bool, errno: i32) {
        let what = match a {
            proc_table::ProcAction::EndTask(t) => format!("end task {}", t.pid),
            proc_table::ProcAction::ForceKill(t) => format!("force kill {}", t.pid),
            proc_table::ProcAction::Suspend(t) => format!("suspend {}", t.pid),
            proc_table::ProcAction::Resume(t) => format!("resume {}", t.pid),
            proc_table::ProcAction::SetNice(t, n) => format!("set priority {}→{n}", t.pid),
            proc_table::ProcAction::CopyCmdline(_) | proc_table::ProcAction::MemoryDump(_) => {
                return;
            }
        };
        let msg = if ok {
            format!("{what} ok")
        } else if errno == 3 {
            // ESRCH: gone, or the pid now belongs to a different process
            format!("{what} failed: process has exited")
        } else {
            format!("{what} failed: errno {errno}")
        };
        self.toast = Some((msg, Self::toast_deadline()));
    }
}

/// Map a theme name to egui Visuals. Dark is egui's default; the phosphor
/// palettes tint the window bg + selection to evoke a CRT (TMOG signature).
pub fn theme_visuals(name: &str) -> egui::Visuals {
    use egui::Color32;
    let mut v = match name {
        "light" => egui::Visuals::light(),
        "mono" => {
            let mut v = egui::Visuals::dark();
            let g = Color32::from_gray(200);
            v.widgets.inactive.fg_stroke.color = g;
            v.widgets.hovered.weak_bg_fill = g.linear_multiply(0.25);
            v.widgets.active.weak_bg_fill = g.linear_multiply(0.4);
            v.selection.stroke.color = g;
            v.extreme_bg_color = Color32::BLACK;
            v
        }
        "green" | "amber" | "blue" => {
            let mut v = egui::Visuals::dark();
            let (accent, panel) = match name {
                "green" => (Color32::from_rgb(60, 255, 120), Color32::from_rgb(6, 16, 8)),
                "amber" => (Color32::from_rgb(255, 176, 60), Color32::from_rgb(20, 13, 4)),
                _ /* blue */ => (Color32::from_rgb(90, 180, 255), Color32::from_rgb(4, 10, 20)),
            };
            v.panel_fill = panel;
            v.window_fill = panel;
            v.extreme_bg_color = Color32::from_rgb(2, 6, 3);
            v.widgets.inactive.fg_stroke.color = accent;
            v.widgets.noninteractive.fg_stroke.color = accent;
            v.widgets.hovered.weak_bg_fill = accent.linear_multiply(0.25);
            v.widgets.active.weak_bg_fill = accent.linear_multiply(0.4);
            v.selection.stroke.color = accent;
            v.hyperlink_color = accent;
            v
        }
        _ => egui::Visuals::dark(),
    };
    // keep panel/window fills consistent with dark_mode flag
    v.dark_mode = name != "light";
    v
}

/// Render one page's central panel into `ctx` (used by the window and by
/// the headless capture).
pub fn render_page(ctx: &egui::Context, app: &mut App, page: Page) {
    let snap_arc = app.snap.clone();
    egui::CentralPanel::default().show(ctx, |ui| {
        app.render_central(ui, &snap_arc, page);
    });
    app.disk_tools.window(ctx);
}

impl App {
    /// Central page dispatch. The Processes page uses App-owned table
    /// state (sort/filter/tree/follow/selection + pending actions), and GPU
    /// Processes shares its selection and actions. Double-clicking a CPU or
    /// GPU graph switches `self.page` to the matching process list.
    pub fn render_central(
        &mut self,
        ui: &mut egui::Ui,
        snap: &crate::sampler::Snapshot,
        page: Page,
    ) {
        let mut open = None;
        match page {
            Page::Summary => open = pages::summary_ui(ui, snap),
            Page::Cpu => open = pages::cpu_ui(ui, snap, &mut self.cpu_core_panel),
            Page::Gpu => open = pages::gpu_ui(ui, snap),
            Page::Memory => pages::memory_ui(ui, snap),
            Page::Disks => {
                self.partitions.poll(ui.ctx(), snap);
                egui::ScrollArea::vertical()
                    .id_salt("disks_page")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        pages::disks_ui(
                            ui,
                            snap,
                            &mut self.disk_tools,
                            &self.partitions,
                            &self.settings.disk_partitions,
                        );
                    });
            }
            Page::Network => pages::network_ui(ui, snap),
            Page::Thermals => pages::thermals_ui(ui, snap),
            Page::Processes => proc_table::processes_table_ui(ui, snap, &mut self.proc_state),
            Page::GpuProcesses => {
                gpu_procs::ui(ui, snap, &mut self.gpu_procs, &mut self.proc_state)
            }
            Page::System => pages::system_ui(ui, snap),
        }
        match open {
            Some(pages::Open::Processes) => self.page = Page::Processes,
            Some(pages::Open::GpuProcesses(id)) => {
                self.gpu_procs.gpu = Some(id);
                self.gpu_procs_tab = true;
                self.page = Page::GpuProcesses;
            }
            None => {}
        }
    }

    /// The GPU Processes entry, with a button that puts it away again.
    fn gpu_procs_nav(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let here = self.page == Page::GpuProcesses;
            if ui.selectable_label(here, "GPU Processes").clicked() {
                self.page = Page::GpuProcesses;
            }
            let close = ui.add(egui::Button::new("×").small().frame(false));
            if close.on_hover_text("Hide this tab").clicked() {
                self.gpu_procs_tab = false;
                if here {
                    self.page = Page::Gpu;
                }
            }
        });
    }
}

pub fn run() -> anyhow::Result<()> {
    crate::display::prepare()?;
    // Single instance: one window per session. A second launch focuses the
    // running one (SIGUSR1 → its repaint loop shows/focuses the window)
    // and exits — no new process, no extra sampler thread.
    crate::single::install_surface_handler();
    let lock = crate::single::lock_path().map(|p| crate::single::acquire(&p));
    let _lock = match lock {
        Some(crate::single::Acquisition::Acquired(l)) => Some(l),
        None => {
            eprintln!("rstmog: no private directory for the session lock; starting without it");
            None
        }
        Some(crate::single::Acquisition::Unavailable(e)) => {
            eprintln!("rstmog: cannot use the session lock ({e}); starting without it");
            None
        }
        Some(crate::single::Acquisition::Running { holder }) => {
            match holder {
                Some((pid, born)) if crate::single::request_surface(pid, born) => {
                    // the running instance surfaces its window; we are done
                    return Ok(());
                }
                Some((pid, _)) => {
                    eprintln!("rstmog: already running (pid {pid}) but could not focus it");
                    return Ok(());
                }
                None => {
                    // lock contended but the holder is gone (died between
                    // flock and our read) — refuse rather than open a
                    // second window on a race
                    eprintln!("rstmog: another instance holds the session lock; not opening");
                    return Ok(());
                }
            }
        }
    };
    let app = App::new();
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 700.0])
            // window titlebar + DE taskbar icon (theme-aware "T")
            .with_icon(crate::icons::window_icon(&app.settings.theme))
            // X11/Wayland desktop-file matching name (see packaging/)
            .with_app_id("rstmog")
            .with_title("rsTMOG — Task Manager OG"),
        ..Default::default()
    };
    eframe::run_native(
        "rsTMOG",
        opts,
        // The window runs the same App (and its one sampler thread) that
        // supplied the icon theme above.
        Box::new(move |_cc| {
            // System tray with Open / refresh-rate / Quit menu. Best-effort:
            // platforms without a tray (some Wayland setups) continue without.
            let tray = crate::traythread::spawn("dark", "rsTMOG", 1000);
            if tray.is_none() {
                eprintln!("tray: unavailable on this desktop session");
            }
            Ok(Box::new(app.with_tray(tray)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe: {e}"))
}

#[cfg(test)]
mod menu_tests {
    use super::*;

    type Texts = Vec<(String, egui::Rect)>;

    /// Run one frame of the Processes page; return every text run painted.
    fn frame(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> Texts {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        texts(ctx.run(raw, |ctx| render_page(ctx, app, Page::Processes)))
    }

    fn texts(out: egui::FullOutput) -> Texts {
        fn walk(s: &egui::epaint::Shape, out: &mut Texts) {
            match s {
                egui::epaint::Shape::Text(t) => {
                    out.push((t.galley.text().to_string(), t.visual_bounding_rect()))
                }
                egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for c in &out.shapes {
            walk(&c.shape, &mut texts);
        }
        texts
    }

    /// Move, press, release over three frames (egui hit-tests against the
    /// previous frame's layout). Returns the release frame's text.
    fn click(ctx: &egui::Context, app: &mut App, pos: egui::Pos2, b: egui::PointerButton) -> Texts {
        let m = egui::Modifiers::default();
        frame(ctx, app, vec![egui::Event::PointerMoved(pos)]);
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: b,
            pressed,
            modifiers: m,
        };
        frame(ctx, app, vec![press(true)]);
        frame(ctx, app, vec![press(false)])
    }

    fn find<'a>(texts: &'a Texts, label: &str) -> Option<&'a egui::Rect> {
        texts.iter().find(|(t, _)| t == label).map(|(_, r)| r)
    }

    /// App on the Processes page plus the screen rect of one row's pid
    /// cell (pid 1 sorts stably; any body row works).
    fn setup() -> (egui::Context, App, u32, egui::Rect) {
        let mut app = App::new_for_capture(50);
        app.pull_snapshot();
        let ctx = egui::Context::default();
        let texts = frame(&ctx, &mut app, vec![]);
        let (t, r) = texts
            .iter()
            .find(|(t, r)| r.min.y > 60.0 && t.trim().parse::<u32>().is_ok())
            .expect("a body row pid cell");
        (ctx, app, t.trim().parse().unwrap(), *r)
    }

    #[test]
    fn any_cell_selects_the_row() {
        // previously only the right-most (user) column took clicks
        let (ctx, mut app, pid, cell) = setup();
        click(&ctx, &mut app, cell.center(), egui::PointerButton::Primary);
        assert_eq!(app.proc_state.selected, Some(pid));
    }

    #[test]
    fn context_menu_stays_open_and_acts_on_that_process() {
        let (ctx, mut app, pid, cell) = setup();
        click(
            &ctx,
            &mut app,
            cell.center(),
            egui::PointerButton::Secondary,
        );
        // previously the menu existed only on the click frame and was
        // never visible; it must persist until something is chosen
        let mut texts = frame(&ctx, &mut app, vec![]);
        for _ in 0..3 {
            texts = frame(&ctx, &mut app, vec![]);
        }
        let end = *find(&texts, "End task").expect("menu still open");
        click(&ctx, &mut app, end.center(), egui::PointerButton::Primary);
        let want = tmog_core::actions::ProcRef {
            pid,
            starttime: app
                .snap
                .procs
                .iter()
                .find(|r| r.proc.pid == pid)
                .unwrap()
                .proc
                .starttime,
        };
        assert_eq!(
            app.proc_state.pending_action,
            Some(proc_table::ProcAction::EndTask(want))
        );
    }

    /// Whole window: Settings open over the Disks page, one frame.
    fn whole_frame(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> Texts {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        let mut window = eframe::Frame::_new_kittest();
        texts(ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut window)))
    }

    fn one_partitioned_disk() -> crate::sampler::Snapshot {
        let mut snap = crate::sampler::Snapshot::default();
        for (name, partition) in [("sdtest", false), ("sdtest1", true)] {
            let line = format!("8 0 {name} 10 0 2048 0 10 0 4096 0 0 0 0");
            let counters = tmog_core::diskstats::parse_diskstats_line(&line).unwrap();
            snap.disks.push(counters);
            let id = tmog_core::diskstats::DiskIdentity {
                model: None,
                rotational: None,
                partition,
            };
            snap.disk_ids.insert(name.into(), id);
        }
        snap
    }

    #[test]
    fn choosing_a_partition_layout_changes_the_page_and_is_saved() {
        let mut app = App::new_for_capture(50);
        // made-up disks: a container may show none of its own
        app.sampler = SamplerHandle::fixed(one_partitioned_disk());
        app.pull_snapshot();
        app.load_partitions();
        app.inode_watch = inode_watch::InodeWatch::off();
        app.page = Page::Disks;
        app.show_settings = true;
        let ctx = egui::Context::default();
        // a new window is measured first and placed after that
        let mut seen = Vec::new();
        for _ in 0..5 {
            seen = whole_frame(&ctx, &mut app, vec![]);
        }
        for (label, value) in [
            ("Single lines", "rows"),
            ("Graphs only", "hidden"),
            ("Cards", "cards"),
        ] {
            let at = find(&seen, label).expect(label).center();
            for events in [
                vec![egui::Event::PointerMoved(at)],
                vec![button(at, true)],
                vec![button(at, false)],
                vec![],
            ] {
                seen = whole_frame(&ctx, &mut app, events);
            }
            assert_eq!(app.settings.disk_partitions, value);
            // the page itself differs, not only the setting
            let partition = seen
                .iter()
                .any(|(t, _)| t.starts_with("read ") && t.contains(" · "));
            let disk = seen
                .iter()
                .any(|(t, _)| t.starts_with("read ") && t.contains("  written "));
            assert_eq!(
                (partition, disk),
                (value == "cards", value != "rows"),
                "{value}"
            );
            let saved = tmog_core::settings::load(&app.settings_path).unwrap();
            assert_eq!(saved.disk_partitions, value);
        }
    }

    /// The bottom bar with one GPU of each kind, on any machine.
    fn status_app(name: &str) -> App {
        use tmog_core::gpu::{GpuInfo, GpuKind};
        let mut app = App::new_for_capture(50);
        app.settings_path.set_file_name(format!("{name}.toml"));
        let gpu = |kind, busy, temp_c| GpuInfo {
            id: format!("{kind:?}"),
            kind,
            busy_percent: busy,
            temp_c,
            ..Default::default()
        };
        let snap = crate::sampler::Snapshot {
            cpu_temp: Some(tmog_core::hwmon::Reading {
                chip: "k10temp".into(),
                label: "Tctl".into(),
                kind: tmog_core::hwmon::SensorKind::Temp,
                value: 61.4,
            }),
            gpus: vec![
                gpu(GpuKind::Discrete, Some(12.0), Some(62.0)),
                gpu(GpuKind::Integrated, Some(3.0), None),
            ],
            ..Default::default()
        };
        app.sampler = SamplerHandle::fixed(snap);
        app.inode_watch = inode_watch::InodeWatch::off();
        app
    }

    #[test]
    fn status_bar_shows_temperatures_after_the_names() {
        let mut app = status_app("status-text");
        let seen = whole_frame(&egui::Context::default(), &mut app, vec![]);
        // a GPU without a sensor keeps only its load
        for want in ["GPU 12% 62°C", "iGPU 3%", "CPU (Tctl) 61°C"] {
            assert!(find(&seen, want).is_some(), "{want}: {seen:?}");
        }
    }

    #[test]
    fn right_clicking_the_status_bar_hides_and_shows_each_item() {
        let mut app = status_app("status-menu");
        let ctx = egui::Context::default();
        let click = |app: &mut App, pos, button| {
            let press = |pressed| egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Default::default(),
            };
            whole_frame(&ctx, app, vec![egui::Event::PointerMoved(pos)]);
            whole_frame(&ctx, app, vec![press(true)]);
            whole_frame(&ctx, app, vec![press(false)]);
            // a new menu is measured first and placed after that
            whole_frame(&ctx, app, vec![]);
            whole_frame(&ctx, app, vec![])
        };
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        let items = [
            ("Processes", "0 procs"),
            ("GPU", "GPU 12% 62°C"),
            ("iGPU", "iGPU 3%"),
            ("CPU temperature", "CPU (Tctl) 61°C"),
            ("Version", &version),
        ];
        whole_frame(&ctx, &mut app, vec![]);
        let seen = whole_frame(&ctx, &mut app, vec![]);
        // on an item's text, not only on the empty part
        let bar = find(&seen, "iGPU 3%").unwrap().center();
        // the nav list has some of the same words, further up and left
        let entry = |seen: &Texts, name: &str| {
            let menu = find(seen, "Show in this bar").expect("menu open").min;
            let mut in_menu = seen
                .iter()
                .filter(|(_, r)| r.min.x >= menu.x && r.min.y > menu.y);
            in_menu.find(|(t, _)| t == name).expect(name).1.center()
        };
        let mut seen = click(&mut app, bar, egui::PointerButton::Secondary);
        // all off in one visit, then all on again
        for on in [false, true] {
            for (name, text) in items {
                assert_eq!(find(&seen, text).is_some(), !on, "{text}");
                let at = entry(&seen, name);
                seen = click(&mut app, at, egui::PointerButton::Primary);
                assert_eq!(find(&seen, text).is_some(), on, "{text}");
                let saved = tmog_core::settings::load(&app.settings_path).unwrap();
                assert_eq!(saved.status_hidden, app.settings.status_hidden);
            }
            if !on {
                // an empty bar can still be clicked to get things back
                let away = egui::pos2(900.0, 100.0);
                seen = click(&mut app, away, egui::PointerButton::Primary);
                assert!(find(&seen, "Show in this bar").is_none());
                seen = click(&mut app, bar, egui::PointerButton::Secondary);
            }
        }
        assert!(app.settings.status_hidden.is_empty());
    }

    /// A window with one GPU of each kind and a process on each.
    fn gpu_app() -> App {
        use tmog_core::gpu::GpuClient;
        let mut app = status_app("gpu-procs");
        let mut snap = (*app.sampler.snapshot()).clone();
        let line = vec![(1, 5.0), (2, 9.0)];
        snap.tick = 2;
        snap.hist_cpu = line.clone();
        snap.hist_gpu = Some(line.clone());
        snap.gpu = Some(snap.gpus[0].clone());
        for (g, pid) in snap.gpus.iter_mut().zip([1001, 2002]) {
            g.clients = vec![GpuClient {
                pid,
                graphics: true,
                mem_bytes: Some(300 << 20),
                ..Default::default()
            }];
            snap.gpu_hist.push(crate::sampler::GpuHist {
                id: g.id.clone(),
                busy: line.clone(),
                ..Default::default()
            });
        }
        app.sampler = SamplerHandle::fixed(snap);
        app
    }

    /// Double-click just below the nth text that reads `title`.
    fn double_click_graph(ctx: &egui::Context, app: &mut App, title: &str, nth: usize) -> Texts {
        // time passes, so this is not a third click on the last place
        for _ in 0..60 {
            whole_frame(ctx, app, vec![]);
        }
        let seen = whole_frame(ctx, app, vec![]);
        let mut titles = seen.iter().filter(|(t, _)| t == title);
        let at = titles.nth(nth).expect(title).1.left_bottom() + egui::vec2(60.0, 40.0);
        whole_frame(ctx, app, vec![egui::Event::PointerMoved(at)]);
        for pressed in [true, false, true, false] {
            whole_frame(ctx, app, vec![button(at, pressed)]);
        }
        whole_frame(ctx, app, vec![])
    }

    #[test]
    fn double_clicking_a_graph_opens_its_processes() {
        let ctx = egui::Context::default();
        let mut app = gpu_app();
        let seen = whole_frame(&ctx, &mut app, vec![]);
        assert!(find(&seen, "GPU Processes").is_none(), "hidden at first");

        double_click_graph(&ctx, &mut app, "CPU %", 0);
        assert_eq!(app.page, Page::Processes);
        assert!(!app.gpu_procs_tab);

        app.page = Page::Summary;
        let seen = double_click_graph(&ctx, &mut app, "GPU %", 0);
        assert_eq!(app.page, Page::GpuProcesses);
        // the first GPU's process, not the other one's
        assert!(find(&seen, "1001").is_some() && find(&seen, "2002").is_none());

        app.page = Page::Gpu;
        let seen = double_click_graph(&ctx, &mut app, "GPU %", 1);
        assert_eq!(app.page, Page::GpuProcesses);
        assert!(find(&seen, "2002").is_some() && find(&seen, "1001").is_none());

        // the tab stays until it is put away
        app.page = Page::Memory;
        let seen = whole_frame(&ctx, &mut app, vec![]);
        assert!(find(&seen, "GPU Processes").is_some());
        let at = find(&seen, "×").expect("close button").center();
        whole_frame(&ctx, &mut app, vec![egui::Event::PointerMoved(at)]);
        whole_frame(&ctx, &mut app, vec![button(at, true)]);
        whole_frame(&ctx, &mut app, vec![button(at, false)]);
        let seen = whole_frame(&ctx, &mut app, vec![]);
        assert!(find(&seen, "GPU Processes").is_none());
        assert_eq!(app.page, Page::Memory);
    }

    #[test]
    fn one_click_on_a_graph_does_nothing() {
        let ctx = egui::Context::default();
        let mut app = gpu_app();
        whole_frame(&ctx, &mut app, vec![]);
        let seen = whole_frame(&ctx, &mut app, vec![]);
        let at = find(&seen, "GPU %").unwrap().left_bottom() + egui::vec2(60.0, 40.0);
        whole_frame(&ctx, &mut app, vec![egui::Event::PointerMoved(at)]);
        whole_frame(&ctx, &mut app, vec![button(at, true)]);
        whole_frame(&ctx, &mut app, vec![button(at, false)]);
        assert_eq!(app.page, Page::Summary);
    }

    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn force_kill_needs_a_second_click() {
        let (ctx, mut app, _pid, cell) = setup();
        click(
            &ctx,
            &mut app,
            cell.center(),
            egui::PointerButton::Secondary,
        );
        let texts = frame(&ctx, &mut app, vec![]);
        let fk = *find(&texts, "Force kill").expect("menu open");
        let texts = click(&ctx, &mut app, fk.center(), egui::PointerButton::Primary);
        assert_eq!(
            app.proc_state.pending_action, None,
            "one click must not kill"
        );
        let texts = if find(&texts, "Click again to force kill").is_some() {
            texts
        } else {
            frame(&ctx, &mut app, vec![])
        };
        let confirm = *find(&texts, "Click again to force kill").expect("confirm label");
        click(
            &ctx,
            &mut app,
            confirm.center(),
            egui::PointerButton::Primary,
        );
        assert!(matches!(
            app.proc_state.pending_action,
            Some(proc_table::ProcAction::ForceKill(_))
        ));
    }

    /// `RSTMOG_SHOTS=dir cargo test shots -- --ignored`: the Processes page
    /// at several window sizes.
    #[test]
    #[ignore]
    fn process_shots() {
        let dir = std::env::var("RSTMOG_SHOTS").expect("RSTMOG_SHOTS");
        let mut app = App::new_for_capture(50);
        std::thread::sleep(std::time::Duration::from_millis(500));
        for (theme, w, h, tree) in [
            ("dark", 1800, 900, false),
            ("light", 1000, 500, true),
            ("dark", 560, 400, false),
            ("dark", 380, 300, false),
        ] {
            app.proc_state.tree = tree;
            let out = std::path::Path::new(&dir).join(format!("proc-{w}.png"));
            // the first draw tells the sampler which rows are on screen
            for _ in 0..2 {
                app.pull_snapshot();
                crate::headless::render_sized(theme_visuals(theme), (w, h), &out, |ctx| {
                    render_page(ctx, &mut app, Page::Processes)
                })
                .unwrap();
                app.sampler.request_detail(&app.proc_state.on_screen);
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
        }
    }

    #[test]
    fn on_screen_is_the_rows_the_table_drew() {
        let (_ctx, app, _pid, _cell) = setup();
        assert!(
            !app.proc_state.on_screen.is_empty(),
            "the viewport should report the rows it drew"
        );
        let all: std::collections::HashSet<u32> =
            app.snap.procs.iter().map(|r| r.proc.pid).collect();
        assert!(app.proc_state.on_screen.iter().all(|p| all.contains(p)));
    }

    #[test]
    fn detail_interest_puts_selection_and_screen_ahead_of_the_rest() {
        let pids = detail_interest(Some(7), &[7, 2, 3], &[1, 2, 3, 9]);
        assert_eq!(pids, vec![7, 2, 3, 1, 9]);
        let screen_only = detail_interest(None, &[4, 5], &[]);
        assert_eq!(screen_only, vec![4, 5]);
    }
}
