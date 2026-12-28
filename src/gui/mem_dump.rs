//! "Create memory dump..." on the Processes page: asks where to put it,
//! then shows progress and the result.

use super::terminal;
use eframe::egui::{self, RichText};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tmog_core::actions::ProcRef;
use tmog_core::disktools::{human_bytes, run::RunError, space};
use tmog_core::memdump::{self, Dump, KEEP_FREE};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub target: ProcRef,
    pub name: String,
    pub uid: Option<u32>,
    /// Resident plus swapped bytes when the menu was open.
    pub memory: u64,
}

struct Job {
    cancel: Arc<AtomicBool>,
    /// (gdb is running, bytes written)
    status: Arc<Mutex<(bool, u64)>>,
    rx: crossbeam_channel::Receiver<Result<Dump, RunError>>,
    began: Instant,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct MemDump {
    request: Option<Request>,
    password: bool,
    folder: String,
    job: Option<Job>,
    result: Option<Result<Dump, String>>,
    /// Why the last dump could not be opened in gdb.
    open_error: Option<String>,
}

/// The gdb command that opens a dump. Without the program, whether there are
/// symbols depends on gdb finding it by itself.
fn gdb_command(d: &Dump) -> Vec<OsString> {
    let mut c: Vec<OsString> = vec!["gdb".into(), "-c".into(), d.path.clone().into()];
    c.extend(d.program.clone().map(OsString::from));
    c
}

/// Space where the dump would go; the folder itself may not exist yet.
fn free_at(folder: &str) -> Option<u64> {
    Path::new(folder)
        .ancestors()
        .find(|p| p.is_absolute() && p.exists())
        .and_then(space::available)
}

impl MemDump {
    /// Show the window for a process. False while a dump is running.
    pub fn open(&mut self, r: Request) -> bool {
        if self.job.is_some() {
            return false;
        }
        if self.folder.is_empty() {
            let home = std::env::var_os("HOME").map_or(PathBuf::from("/tmp"), PathBuf::from);
            self.folder = home.join("rstmog-dumps").to_string_lossy().into_owned();
        }
        self.password = memdump::needs_password(r.uid);
        self.request = Some(r);
        self.result = None;
        self.open_error = None;
        true
    }

    pub fn window(&mut self, ctx: &egui::Context) {
        if let Some(job) = &self.job {
            use crossbeam_channel::TryRecvError;
            let done = match job.rx.try_recv() {
                Ok(r) => Some(r),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(RunError::Failed(
                    "The dump stopped unexpectedly.".into(),
                ))),
            };
            if let Some(r) = done {
                self.job = None;
                self.result = Some(r.map_err(|e| match e {
                    RunError::Cancelled => "Cancelled. Nothing was kept.".into(),
                    RunError::Denied => {
                        "Not created: the administrator password was not given.".into()
                    }
                    RunError::Failed(why) => why,
                }));
            }
        }
        let Some(r) = self.request.clone() else {
            return;
        };
        let mut open = true;
        let mut w = egui::Window::new(format!("Memory dump: {} ({})", r.name, r.target.pid))
            .id(egui::Id::new("rstmog-memdump"))
            .collapsible(false)
            .resizable(false)
            .default_pos(ctx.content_rect().center() - egui::vec2(240.0, 140.0));
        // closing the window mid-dump would hide a paused process
        if self.job.is_none() {
            w = w.open(&mut open);
        }
        w.show(ctx, |ui| {
            ui.set_width(480.0);
            self.contents(ui, &r);
        });
        if !open {
            self.request = None;
        }
    }

    fn contents(&mut self, ui: &mut egui::Ui, r: &Request) {
        ui.label("Saves the process's memory, registers and threads as a core file for a debugger such as gdb.");
        ui.label("The process is paused while the dump is written, then carries on.");
        ui.label(
            "A dump can contain passwords and other private data. Only you can read the file.",
        );
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Folder");
            ui.add_enabled(
                self.job.is_none(),
                egui::TextEdit::singleline(&mut self.folder).desired_width(420.0),
            );
        });
        let free = free_at(&self.folder);
        ui.label(format!(
            "Memory in use: {}    Free space there: {}",
            human_bytes(r.memory),
            free.map_or("unknown".into(), human_bytes)
        ));
        let fits = free.is_none_or(|f| f > r.memory.saturating_add(KEEP_FREE));
        if self.password {
            ui.weak("Asks for the administrator password, then runs: gdb (gcore)");
        }
        ui.add_space(4.0);
        if let Some(j) = &self.job {
            let (started, bytes) = *j.status.lock().unwrap_or_else(|e| e.into_inner());
            let stopping = j.cancel.load(Ordering::Relaxed);
            let secs = j.began.elapsed().as_secs();
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(if stopping {
                    "Stopping...".to_string()
                } else if started || !self.password {
                    format!(
                        "Writing, {}:{:02}  {}",
                        secs / 60,
                        secs % 60,
                        human_bytes(bytes)
                    )
                } else {
                    "Waiting for the administrator password...".to_string()
                });
                if ui
                    .add_enabled(!stopping, egui::Button::new("Cancel"))
                    .clicked()
                {
                    j.cancel.store(true, Ordering::Relaxed);
                }
            });
            return;
        }
        let label = if self.result.is_some() {
            "Create another"
        } else {
            "Create dump"
        };
        if ui
            .add_enabled(fits, egui::Button::new(label))
            .on_disabled_hover_text("Not enough free space: 1 GiB is always left over")
            .clicked()
        {
            self.start(r.clone(), ui.ctx().clone());
        }
        let (bad, good) = if ui.visuals().dark_mode {
            (
                egui::Color32::from_rgb(235, 110, 110),
                egui::Color32::from_rgb(120, 220, 140),
            )
        } else {
            (
                egui::Color32::from_rgb(180, 40, 40),
                egui::Color32::from_rgb(20, 120, 50),
            )
        };
        if !fits {
            ui.colored_label(bad, "There is not enough free space in this folder.");
        }
        match &self.result {
            None => {}
            Some(Err(why)) => {
                ui.colored_label(bad, why);
            }
            Some(Ok(d)) => {
                ui.colored_label(good, format!("Saved, {} on disk.", human_bytes(d.bytes)));
                if d.partial {
                    ui.label("Some regions could not be read and are zeros in the file.");
                }
                ui.label(RichText::new(d.path.to_string_lossy()).monospace());
                ui.horizontal(|ui| {
                    if ui.button("Open folder").clicked()
                        && let Some(dir) = d.path.parent().map(Path::to_path_buf)
                    {
                        // waits on a thread so the child is reaped
                        std::thread::spawn(move || {
                            let _ = std::process::Command::new("xdg-open").arg(dir).status();
                        });
                    }
                    if ui.button("Copy path").clicked() {
                        ui.ctx().copy_text(d.path.to_string_lossy().into_owned());
                    }
                    if ui
                        .button("Open in gdb")
                        .on_hover_text("Opens the dump in gdb, in a terminal window")
                        .clicked()
                    {
                        self.open_error = terminal::run(&gdb_command(d), d.path.parent()).err();
                    }
                });
                if let Some(why) = &self.open_error {
                    ui.colored_label(bad, why);
                }
            }
        }
    }

    fn start(&mut self, r: Request, ctx: egui::Context) {
        self.result = None;
        self.open_error = None;
        let cancel = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new((false, 0)));
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (c, st) = (cancel.clone(), status.clone());
        let dir = PathBuf::from(self.folder.trim());
        let file = memdump::file_name(&r.name, r.target.pid, super::inode_watch::unix_now());
        let spawned = std::thread::Builder::new()
            .name("rstmog-memdump".into())
            .spawn(move || {
                let on = |started, bytes| {
                    *st.lock().unwrap_or_else(|e| e.into_inner()) = (started, bytes);
                    ctx.request_repaint();
                };
                let res = memdump::create(r.target, r.uid, &dir, &file, &c, &on);
                let _ = tx.send(res);
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => {
                self.job = Some(Job {
                    cancel,
                    status,
                    rx,
                    began: Instant::now(),
                })
            }
            Err(e) => self.result = Some(Err(format!("Could not start the dump: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request {
            target: ProcRef {
                pid: 4242,
                starttime: 1,
            },
            name: "example".into(),
            uid: Some(1000),
            memory: 300 << 20,
        }
    }

    #[test]
    fn a_second_dump_waits_and_a_folder_without_room_is_refused() {
        let mut m = MemDump::default();
        assert!(m.open(request()));
        assert!(m.folder.ends_with("/rstmog-dumps"));
        assert!(free_at("/no/such/folder").is_some());
        assert_eq!(free_at("relative"), None);
        let (_tx, rx) = crossbeam_channel::bounded(1);
        m.job = Some(Job {
            cancel: Arc::default(),
            status: Arc::default(),
            rx,
            began: Instant::now(),
        });
        assert!(!m.open(request()));
    }

    #[test]
    fn gdb_gets_the_dump_and_the_program_when_known() {
        let mut d = Dump {
            path: "/d/my dumps/a.core".into(),
            bytes: 1,
            partial: false,
            program: Some("/usr/bin/a".into()),
        };
        assert_eq!(
            gdb_command(&d),
            ["gdb", "-c", "/d/my dumps/a.core", "/usr/bin/a"]
        );
        d.program = None;
        assert_eq!(gdb_command(&d), ["gdb", "-c", "/d/my dumps/a.core"]);
    }

    /// `RSTMOG_SHOTS=dir cargo test shots -- --ignored`
    #[test]
    #[ignore]
    fn shots() {
        let dir = std::env::var("RSTMOG_SHOTS").expect("RSTMOG_SHOTS");
        for theme in ["dark", "light"] {
            let mut m = MemDump::default();
            m.open(request());
            m.folder = "/home/user/rstmog-dumps".into();
            m.password = true;
            if theme == "light" {
                m.result = Some(Ok(Dump {
                    path: "/home/user/rstmog-dumps/example-4242-20261226T151200Z.core".into(),
                    bytes: 291 << 20,
                    partial: false,
                    program: None,
                }));
            }
            let out = Path::new(&dir).join(format!("dump-{theme}.png"));
            crate::headless::render(crate::gui::theme_visuals(theme), &out, |ctx| m.window(ctx))
                .unwrap();
        }
    }
}
