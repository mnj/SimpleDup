use super::*;
use crate::{
    preview,
    report::{Item, MAX_EXPORT, PAGE_SIZE, Pair},
};
use std::{path::Path, sync::atomic::AtomicBool};

pub(super) struct Results {
    report: Option<Arc<Report>>,
    rows: Vec<Item>,
    pub offset: usize,
    per_file: usize,
    export: Option<JoinHandle<anyhow::Result<PathBuf>>>,
    saved: Option<PathBuf>,
    error: String,
    comparison: Option<Comparison>,
}
impl Default for Results {
    fn default() -> Self {
        Self {
            report: None,
            rows: Vec::new(),
            offset: 0,
            per_file: 100,
            export: None,
            saved: None,
            error: String::new(),
            comparison: None,
        }
    }
}
impl Results {
    pub fn clear(&mut self) {
        self.report = None;
        self.comparison = None;
        self.rows.clear();
        self.offset = 0;
        self.error.clear();
        self.saved = None;
    }
    pub fn available(&self) -> bool {
        self.report.is_some()
    }
    pub fn previewing(&self) -> bool {
        self.report.as_ref().is_some_and(|r| r.scratch.is_some())
    }
    pub fn exporting(&self) -> bool {
        self.export.is_some()
    }
    pub fn reload(&mut self, root: &Path) {
        self.clear();
        match Report::latest(root) {
            Ok(Some(report)) => self.load(report),
            Ok(None) => (),
            Err(e) => self.error = format!("Cannot load last results · {e:#}"),
        }
    }
    pub fn load(&mut self, report: Report) {
        self.clear();
        self.report = Some(Arc::new(report));
        self.page(0);
    }
    fn page(&mut self, n: usize) {
        if let Some(report) = &self.report {
            match report.page(n) {
                Ok(rows) => {
                    self.rows = rows;
                    self.offset = n;
                }
                Err(e) => self.error = format!("{e:#}"),
            }
        }
    }
    pub fn poll(&mut self, ctx: &Context) {
        if let Some(job) = &self.export {
            ctx.request_repaint_after(Duration::from_millis(100));
            if job.is_finished() {
                match self.export.take().unwrap().join() {
                    Ok(Ok(path)) => self.saved = Some(path),
                    Ok(Err(e)) => self.error = format!("Export failed · {e:#}"),
                    Err(_) => self.error = "Export worker stopped unexpectedly".into(),
                }
            }
        }
    }
    pub fn show(&mut self, ui: &mut Ui, busy: bool) {
        if !self.error.is_empty() {
            ui.label(label(&self.error, 14., WARN));
        }
        let Some(report) = self.report.clone() else {
            ui.label(label(
                if busy {
                    "Results will appear when the scan finishes."
                } else {
                    "Choose a folder on Scan to view its last report or start a dry run."
                },
                15.,
                SUB,
            ));
            return;
        };
        let mut close = false;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), BUTTON_HEIGHT),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.label(label(&report.kind, 16., TEAL).strong());
                    ui.label(label(
                        format!(
                            "{} indexed   ·   {} duplicates   ·   {}",
                            report.files,
                            report.matches,
                            size(report.amount)
                        ),
                        14.,
                        TEXT,
                    ));
                    if self.previewing() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add_enabled_ui(!self.exporting(), |ui| {
                                close = btn(ui, "Close preview", false)
                            });
                        });
                    }
                },
            );
            ui.add(
                Label::new(label(
                    format!(
                        "{}   ·   Minimum file size   ·   {}",
                        report.root.display(),
                        minimum_label(report.minimum / 1000)
                    ),
                    13.,
                    SUB,
                ))
                .truncate(),
            );
            ui.label(label(&report.details, 13., SUB));
            ui.separator();
            ui.spacing_mut().interact_size.y = BUTTON_HEIGHT;
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!self.exporting(), |ui| {
                    ui.label(label("Rows per HTML page", 14., SUB));
                    preset_menu(
                        ui,
                        "Custom rows",
                        100.,
                        &mut self.per_file,
                        &[
                            1, 10, 25, 50, 100, 250, 500, 1_000, 2_500, 5_000, MAX_EXPORT,
                        ],
                        |rows| rows.to_string(),
                    );
                    if btn(ui, "Export HTML", true) {
                        let report = report.clone();
                        let limit = self.per_file;
                        self.error.clear();
                        self.saved = None;
                        self.export = Some(std::thread::spawn(move || report.export(limit)));
                    }
                });
                if self.exporting() {
                    ui.label(label("Exporting…", 14., TEAL));
                }
                if let Some(path) = &self.saved
                    && btn(ui, "Open report", false)
                    && let Err(e) = std::process::Command::new("xdg-open")
                        .arg(path)
                        .spawn()
                        .map(|mut child| std::thread::spawn(move || child.wait()))
                {
                    self.error = e.to_string();
                }
            });
            if let Some(path) = &self.saved {
                ui.label(label(format!("Saved {}", path.display()), 13., TEAL));
            }
        });
        if close {
            self.reload(&report.root);
            return;
        }
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), BUTTON_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                let pages = report.total.div_ceil(PAGE_SIZE).max(1);
                ui.label(label(
                    format!(
                        "{} entries    /    Page {} of {pages}",
                        report.total,
                        self.offset / PAGE_SIZE + 1
                    ),
                    14.,
                    TEXT,
                ));
                if self.offset > 0 && btn(ui, "Previous", false) {
                    self.page(self.offset - PAGE_SIZE)
                }
                if self.offset + PAGE_SIZE < report.total && btn(ui, "Next", false) {
                    self.page(self.offset + PAGE_SIZE)
                }
            },
        );
        if self.rows.is_empty() {
            ui.label(label("No matches or issues to report.", 14., SUB));
        }
        for (i, item) in self.rows.iter().enumerate() {
            let Some(pair) = &item.pair else {
                ui.label(label(&item.text, 14., SUB));
                ui.separator();
                continue;
            };
            ui.push_id(i, |ui| {
                ui.allocate_ui_with_layout(
                    vec2(ui.available_width(), 70.),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.vertical(|ui| {
                            ui.set_width((ui.available_width() - 145.).max(200.));
                            ui.label(label(
                                format!("{}   ·   {}", item.text, size(pair.size)),
                                13.,
                                TEAL,
                            ));
                            for (prefix, p) in [
                                ("A  /  Original", &pair.original),
                                (
                                    if pair.stage.is_some() {
                                        "B  /  Quarantined"
                                    } else {
                                        "B  /  Duplicate"
                                    },
                                    &pair.duplicate,
                                ),
                            ] {
                                let text = format!("{prefix}    {}", p.display());
                                ui.add(Label::new(label(&text, 14., TEXT)).truncate())
                                    .on_hover_text(text);
                            }
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if btn(ui, "Compare", false) {
                                self.comparison =
                                    Some(Comparison::start(&report.root, pair.clone()));
                            }
                        });
                    },
                );
                ui.separator();
            });
        }
        if let Some(view) = &mut self.comparison
            && view.show(ui.ctx())
        {
            self.comparison = None;
        }
    }
}

impl Drop for Results {
    fn drop(&mut self) {
        if let Some(job) = self.export.take() {
            let _ = job.join();
        }
    }
}

struct Comparison {
    pair: Pair,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<[anyhow::Result<ColorImage>; 2]>>,
    images: Vec<Result<TextureHandle, String>>,
}
impl Comparison {
    fn start(root: &Path, pair: Pair) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let paths = pair.clone();
        let dir = root.to_owned();
        let worker = std::thread::spawn(move || preview::frames(&dir, &paths, &flag));
        Self {
            pair,
            stop,
            worker: Some(worker),
            images: vec![],
        }
    }
    fn show(&mut self, ctx: &Context) -> bool {
        if let Some(job) = &self.worker {
            ctx.request_repaint_after(Duration::from_millis(60));
            if job.is_finished() {
                self.images = match self.worker.take().unwrap().join() {
                    Ok(frames) => frames
                        .into_iter()
                        .map(|frame| {
                            frame
                                .map(|image| {
                                    ctx.load_texture("preview", image, TextureOptions::LINEAR)
                                })
                                .map_err(|e| format!("{e:#}"))
                        })
                        .collect(),
                    Err(_) => vec![Err("Preview worker stopped".into()); 2],
                };
            }
        }
        let dialog = Modal::new(Id::new("compare"))
            .frame(card())
            .show(ctx, |ui| self.content(ui, ctx.content_rect().width()));
        dialog.inner || dialog.should_close()
    }
    fn content(&self, ui: &mut Ui, width: f32) -> bool {
        ui.set_width((width - 90.).min(980.));
        ui.label(label("Compare files", 21., TEXT).strong());
        ui.columns(2, |cols| {
            for (i, col) in cols.iter_mut().enumerate() {
                let (name, p) = if i == 0 {
                    ("A  /  Original", &self.pair.original)
                } else if self.pair.stage.is_some() {
                    ("B  /  Quarantined copy", &self.pair.duplicate)
                } else {
                    ("B  /  Duplicate", &self.pair.duplicate)
                };
                col.label(label(name, 14., TEAL));
                col.add(Label::new(label(p.display().to_string(), 14., TEXT)).truncate())
                    .on_hover_text(p.display().to_string());
                let extent = vec2(col.available_width(), col.available_width() * 9. / 16.);
                match self.images.get(i) {
                    Some(Ok(tex)) => {
                        col.image((tex.id(), extent));
                    }
                    Some(Err(message)) => {
                        ScrollArea::vertical()
                            .id_salt(("preview_error", i))
                            .max_height(extent.y)
                            .show(col, |ui| {
                                ui.add(Label::new(label(message, 14., WARN)).wrap());
                            });
                    }
                    None => {
                        col.spinner();
                    }
                }
            }
        });
        ui.label(label(
            "Images and video show one frame. Audio shows the first ten seconds as a waveform.",
            13.,
            SUB,
        ));
        btn(ui, "Close", false)
    }
}
impl Drop for Comparison {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
