use crate::report::size;
use crate::{report::Report, scan::*, store::*};
mod diagnostics;
mod results;
use eframe::egui::*;
use results::Results;
use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    thread::JoinHandle,
    time::{Duration, Instant},
};

const BASE: Color32 = Color32::from_rgb(22, 23, 25);
const CARD: Color32 = Color32::from_rgb(32, 34, 37);
const EDGE: Color32 = Color32::from_rgb(54, 57, 61);
const TEXT: Color32 = Color32::from_rgb(242, 242, 239);
const SUB: Color32 = Color32::from_rgb(168, 173, 181);
const TEAL: Color32 = Color32::from_rgb(150, 225, 199);
const WARN: Color32 = Color32::from_rgb(255, 172, 140);
const BUTTON_HEIGHT: f32 = 36.;
fn label(s: impl Into<String>, size: f32, col: Color32) -> RichText {
    RichText::new(s).size(size).color(col)
}
fn btn(ui: &mut Ui, s: &str, primary: bool) -> bool {
    let (bg, fg) = if primary { (TEAL, BASE) } else { (EDGE, TEXT) };
    ui.add(
        Button::new(label(s, 14., fg).strong())
            .fill(bg)
            .stroke(Stroke::NONE)
            .corner_radius(9)
            .min_size(vec2(112., BUTTON_HEIGHT)),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
    .clicked()
}
fn diagnostics_button(ui: &mut Ui) -> bool {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(32.), Sense::click());
    response
        .widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), "Diagnostics"));
    let active = response.hovered() || response.has_focus();
    let bg = if active { EDGE } else { CARD };
    ui.painter().rect_filled(rect, 8., bg);
    let points = [
        (-10., 0.),
        (-5., 0.),
        (-2., -8.),
        (2., 8.),
        (5., 0.),
        (10., 0.),
    ]
    .map(|(x, y)| rect.center() + vec2(x, y));
    ui.painter().add(Shape::line(
        points.to_vec(),
        Stroke::new(1.8, if active { TEAL } else { TEXT }),
    ));
    response
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("Diagnostics")
        .clicked()
}

const MINIMUM_PRESETS: &[u64] = &[
    0,
    1,
    10,
    50,
    100,
    250,
    500,
    1_000,
    2_000,
    5_000,
    10_000,
    25_000,
    50_000,
    100_000,
    250_000,
    500_000,
    1_000_000,
    2_000_000,
    5_000_000,
    10_000_000,
    50_000_000,
    100_000_000,
    500_000_000,
    1_000_000_000,
];

fn minimum_label(kb: u64) -> String {
    if kb == 0 {
        return "All nonempty files".into();
    }
    for (factor, unit) in [(1_000_000_000, "TB"), (1_000_000, "GB"), (1_000, "MB")] {
        if kb.is_multiple_of(factor) {
            return format!("{} {unit}", kb / factor);
        }
    }
    format!("{kb} kB")
}

fn preset_menu<T: Copy + Ord + ToString + std::str::FromStr>(
    ui: &mut Ui,
    custom_label: &str,
    width: f32,
    value: &mut T,
    presets: &[T],
    display: impl Fn(T) -> String,
) {
    let draft_id = ui.make_persistent_id((custom_label, "custom"));
    let menu = ComboBox::from_id_salt(custom_label)
        .width(width)
        .height(300.)
        .selected_text(display(*value))
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            ui.spacing_mut().interact_size.y = 24.;
            for &preset in presets {
                if ui
                    .selectable_value(value, preset, display(preset))
                    .clicked()
                {
                    ui.close();
                }
            }
            ui.separator();
            let min = presets[0];
            let max = presets[presets.len() - 1];
            ui.label(format!(
                "{custom_label} ({}–{})",
                min.to_string(),
                max.to_string()
            ));
            let mut draft = ui
                .data_mut(|d| d.get_temp::<String>(draft_id))
                .unwrap_or_else(|| value.to_string());
            ui.horizontal(|ui| {
                let edit = ui.add(TextEdit::singleline(&mut draft).desired_width(100.));
                let parsed = draft
                    .trim()
                    .parse::<T>()
                    .ok()
                    .filter(|n| (min..=max).contains(n));
                let apply = ui
                    .add_enabled(parsed.is_some(), Button::new("Set"))
                    .clicked();
                if let Some(n) = parsed
                    && (apply || edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
                {
                    *value = n;
                    ui.close();
                }
            });
            ui.data_mut(|d| d.insert_temp(draft_id, draft));
        });
    if menu.inner.is_none() {
        ui.data_mut(|d| d.remove::<String>(draft_id));
    }
}

fn card() -> Frame {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1., EDGE))
        .corner_radius(14)
        .inner_margin(18)
}
fn logo(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(35., 34.), Sense::hover());
    for i in (0..3).rev() {
        let c = r.center() + vec2(0., (i - 1) as f32 * 6.);
        let points = [vec2(-14., 0.), vec2(0., -7.), vec2(14., 0.), vec2(0., 7.)].map(|p| c + p);
        ui.painter().add(Shape::convex_polygon(
            points.to_vec(),
            if i == 0 { TEAL } else { BASE },
            Stroke::new(1.7, TEAL),
        ));
    }
}
fn style(ctx: &Context) {
    // The bundled proportional fonts lack the right arrow used in report paths.
    let mut fonts = FontDefinitions::default();
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .push("Hack".into());
    ctx.set_fonts(fonts);
    ctx.set_visuals(Visuals::dark());
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = vec2(10., 10.);
        s.spacing.button_padding = vec2(14., 8.);
        s.visuals.override_text_color = Some(TEXT);
        s.visuals.extreme_bg_color = BASE;
        s.visuals.selection.bg_fill = Color32::from_rgb(52, 88, 80);
        s.visuals.selection.stroke = Stroke::new(1., TEAL);
        s.visuals.widgets.hovered.bg_fill = EDGE;
        s.visuals.widgets.hovered.bg_stroke = Stroke::new(1., TEAL);
        s.visuals.widgets.active.bg_stroke = Stroke::new(1., TEAL);
    });
}
#[derive(Default)]
struct App {
    protection_off: bool,
    scope: crate::memory::Scope,
    setup: Option<JoinHandle<crate::memory::Scope>>,
    next_check: Option<Instant>,
    resident_bytes: Option<u64>,
    root: Option<PathBuf>,
    exclusions: String,
    minimum_kb: u64,
    dry: bool,
    tab: usize,
    shared: Arc<Shared>,
    job: Option<JoinHandle<anyhow::Result<Report>>>,
    results: Results,
    diagnostics: diagnostics::Diagnostics,
    error: String,
    cancelled: bool,
    confirm: bool,
    started: Option<Instant>,
    elapsed: Duration,
}
impl App {
    fn protect(&mut self, enabled: bool) {
        self.protection_off = !enabled;
        let scope = std::mem::take(&mut self.scope);
        self.setup = Some(std::thread::spawn(move || scope.configure(enabled)));
    }
    fn memory_bar(&mut self, ui: &mut Ui) {
        let enabled = !self.protection_off;
        let waiting = self.setup.is_some();
        let fallback = self.scope.partial(enabled);
        ui.horizontal_centered(|ui| {
            let text = if enabled {
                "Memory protection on"
            } else {
                "Memory protection off"
            };
            let button = Button::new(label(text, 13., if enabled { TEAL } else { SUB }))
                .fill(CARD)
                .corner_radius(8);
            let active = self.job.is_none() && !waiting && self.root.is_some() && !self.results.previewing() && !self.results.exporting();
            let mut tip = if waiting {
                "Checking memory limits…".to_owned()
            } else {
                self.scope.summary(enabled)
            };
            if !waiting && !self.scope.note.is_empty() {
                tip.push('\n');
                tip.push_str(&self.scope.note);
            }
            tip.push_str(if active {
                "\n\nClick to toggle memory protection for this master folder."
            } else {
                "\n\nSelect a folder and finish scanning, exporting or previewing to change memory protection."
            });
            let response = ui
                .add_enabled(active, button)
                .on_disabled_hover_text(&tip)
                .on_hover_text(&tip);
            if response.clicked() {
                match save_guard(self.root.as_ref().unwrap(), !enabled) {
                    Ok(()) => self.protect(!enabled),
                    Err(e) => self.error = format!("Could not save memory setting · {e:#}"),
                }
            }
            if waiting {
                ui.label(label("Checking memory limits…", 13., SUB));
            } else if fallback {
                ui.label(label(
                    if enabled { "Fallback" } else { "Check limits" },
                    13.,
                    WARN,
                ))
                .on_hover_text(&tip);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if diagnostics_button(ui) {
                    self.diagnostics.start();
                }
                let usage = self.resident_bytes.map_or_else(
                    || "RSS unavailable".to_owned(),
                    |bytes| format!("RSS {:.1} MiB", bytes as f64 / 1_048_576.),
                );
                ui.label(label(usage, 13., TEAL).strong())
                    .on_hover_text("SimpleDup’s current resident memory, sampled once a second. Kernel limits also account for other memory such as file cache.");
            });
        });
    }
    fn choose(&mut self, path: PathBuf) {
        self.root = None;
        self.results.clear();
        self.cancelled = false;
        self.confirm = false;
        let Ok(root) = path.canonicalize() else {
            self.error = "Cannot open this folder".into();
            return;
        };
        match settings(&root) {
            Ok(s) => {
                self.protect(s.memory_protection);
                self.exclusions = s.exclusions.join("\n");
                self.minimum_kb = s.minimum_kb;
                self.root = Some(root.clone());
                self.error.clear();
                self.confirm = false;
                self.results.reload(&root);
                self.elapsed = Duration::ZERO;
                self.shared = Arc::default();
            }
            Err(e) => self.error = format!("Cannot read folder settings · {e}"),
        }
    }
    fn start(&mut self, mode: Mode) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if self.job.is_some() || self.setup.is_some() || self.results.exporting() {
            return;
        }
        self.shared = Arc::default();
        self.results.clear();
        self.cancelled = false;
        self.error.clear();
        self.confirm = false;
        self.started = Some(Instant::now());
        self.tab = 0;
        let settings = Settings {
            memory_protection: !self.protection_off,
            minimum_kb: self.minimum_kb,
            exclusions: self
                .exclusions
                .lines()
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
        };
        let shared = self.shared.clone();
        self.job = Some(std::thread::spawn(move || {
            run(&root, settings, mode, &shared)
        }));
    }
    fn poll(&mut self, ctx: &Context) {
        self.results.poll(ctx);
        if let Some(setup) = self.setup.as_ref() {
            ctx.request_repaint_after(Duration::from_millis(100));
            if setup.is_finished() {
                self.scope = self.setup.take().unwrap().join().unwrap_or_default();
                self.next_check = None;
            }
        }
        let now = Instant::now();
        let next_check = self.next_check.get_or_insert(now);
        if now >= *next_check {
            self.resident_bytes = crate::memory::rss().ok();
            if self.setup.is_none() {
                self.scope.refresh();
            }
            *next_check = now + Duration::from_secs(1);
        }
        ctx.request_repaint_after(*next_check - now);
        if let Some(t) = self.started {
            self.elapsed = t.elapsed()
        }
        if self.job.as_ref().is_some_and(|j| j.is_finished()) {
            self.started = None;
            match self.job.take().unwrap().join() {
                Ok(Ok(r)) => {
                    self.results.load(r);
                    self.tab = 1;
                }
                Ok(Err(e)) if e.is::<Cancelled>() => self.cancelled = true,
                Ok(Err(e)) => self.error = format!("{e:#}"),
                Err(_) => {
                    self.error =
                        "Worker stopped unexpectedly. Check recovery on the next scan.".into()
                }
            }
        }
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }
    fn draw(&mut self, ui: &mut Ui) {
        self.poll(ui.ctx());
        let busy = self.job.is_some();
        let p = self.shared.data.lock().unwrap().clone();
        Panel::top("nav")
            .exact_size(70.)
            .frame(
                Frame::new()
                    .fill(BASE)
                    .inner_margin(Margin::symmetric(30, 14)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    logo(ui);
                    ui.label(label("SimpleDup", 21., TEXT).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        for (i, s) in [
                            (3, "Quarantine"),
                            (2, "Exclusions"),
                            (1, "Results"),
                            (0, "Scan"),
                        ] {
                            let selected = i == self.tab;
                            if ui
                                .add(
                                    Button::new(label(s, 14., if selected { TEAL } else { SUB }))
                                        .fill(if selected {
                                            Color32::from_rgb(37, 54, 49)
                                        } else {
                                            Color32::TRANSPARENT
                                        })
                                        .stroke(Stroke::NONE)
                                        .corner_radius(10),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.tab = i;
                                self.confirm = false;
                            }
                        }
                    });
                });
            });
        Panel::bottom("protection")
            .exact_size(54.)
            .frame(
                Frame::new()
                    .fill(BASE)
                    .inner_margin(Margin::symmetric(36, 8)),
            )
            .show(ui, |ui| self.memory_bar(ui));
        let frame = Frame::new()
            .fill(BASE)
            .inner_margin(Margin::symmetric(36, 12));
        CentralPanel::default().frame(frame).show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt(("body", self.tab, self.results.offset))
                .show(ui, |ui| self.body(ui, busy, &p));
        });
        self.diagnostics.show(ui.ctx());
    }
    fn body(&mut self, ui: &mut Ui, busy: bool, p: &Progress) {
        ui.set_width(ui.available_width());
        ui.add_space(8.);
        let (title, description) = match self.tab {
            0 => ("Disk scan", "Find duplicate files and keep one original."),
            1 => ("Results", "Review file pairs and export your report."),
            2 => (
                "Exclusions",
                "Skip folders and files inside the selected root.",
            ),
            _ => (
                "Quarantine",
                "Review displaced copies before permanently removing them.",
            ),
        };
        ui.label(label(title, 30., TEXT).strong());
        ui.label(label(description, 15., SUB));
        ui.add_space(6.);
        if self.tab != 1 {
            card().show(ui, |ui| self.folder(ui, busy || self.results.exporting()));
        }
        if !self.error.is_empty() {
            ui.label(label(&self.error, 14., WARN));
        }
        match self.tab {
            0 => self.scan_view(ui, p, busy),
            1 => self.results.show(ui, busy),
            2 => {
                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().interact_size.y = BUTTON_HEIGHT;
                    ui.horizontal(|ui| {
                        ui.label(label("Minimum file size", 15., TEXT));
                        ui.add_enabled_ui(self.root.is_some() && !busy, |ui| {
                            preset_menu(
                                ui,
                                "Custom kB",
                                180.,
                                &mut self.minimum_kb,
                                MINIMUM_PRESETS,
                                minimum_label,
                            );
                        });
                    });
                    ui.label(label(
                        "Skip smaller files. Custom sizes use kB (1,000 bytes).",
                        13.,
                        SUB,
                    ));
                });
                ui.add_space(8.);
                ui.label(label(
                    "One relative path per line, for example Photos/Exports or Projects/.git",
                    14.,
                    SUB,
                ));
                let editor = TextEdit::multiline(&mut self.exclusions)
                    .desired_width(f32::INFINITY)
                    .desired_rows(10)
                    .font(TextStyle::Monospace)
                    .margin(14.)
                    .hint_text("Downloads\nBackups/Archive");
                ui.add_enabled(self.root.is_some() && !busy, editor);
                ui.label(label(
                    "Applied to the next scan. Saved on the master disk during normal scans only.",
                    14.,
                    SUB,
                ));
            }
            _ => self.quarantine(ui, busy, p),
        }
    }
    fn folder(&mut self, ui: &mut Ui, busy: bool) {
        ui.set_width(ui.available_width());
        let name = self
            .root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or("Choose a folder or mounted disk".into());
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width((ui.available_width() - 150.).max(200.));
                ui.label(label("MASTER FOLDER", 11., SUB).strong());
                ui.add(Label::new(label(&name, 16., TEXT)).truncate())
                    .on_hover_text(&name);
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_enabled_ui(!busy && self.setup.is_none(), |ui| {
                    if btn(ui, "Browse…", false)
                        && let Some(p) = rfd::FileDialog::new().pick_folder()
                    {
                        self.choose(p);
                    }
                });
            });
        });
    }
    fn controls(&mut self, ui: &mut Ui, busy: bool) {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!busy, |ui| {
                for (v, s) in [(false, "Automatic"), (true, "Dry run")] {
                    let on = self.dry == v;
                    let button = Button::new(label(s, 14., if on { TEXT } else { SUB }))
                        .corner_radius(8)
                        .fill(if on { EDGE } else { BASE })
                        .stroke(Stroke::NONE);
                    if ui.add(button).clicked() {
                        self.dry = v;
                    }
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if busy {
                    if btn(ui, "Stop scan", false) {
                        self.shared.stop.store(true, Ordering::Relaxed);
                    }
                } else {
                    let active =
                        self.root.is_some() && self.setup.is_none() && !self.results.exporting();
                    ui.add_enabled_ui(active, |ui| {
                        let (name, mode) = if self.dry {
                            ("Preview scan", Mode::Dry)
                        } else {
                            ("Scan & link", Mode::Apply)
                        };
                        if btn(ui, name, true) {
                            self.start(mode)
                        }
                    });
                }
            });
        });
        let message = if self.dry {
            "Preview only. Temporary data stays on this disk until the report closes."
        } else {
            "Replaces verified copies with relative links. Originals are shared. Copies go to quarantine."
        };
        ui.label(label(message, 13., if self.dry { SUB } else { WARN }));
    }
    fn scan_view(&mut self, ui: &mut Ui, p: &Progress, busy: bool) {
        card().show(ui, |ui| self.controls(ui, busy));
        if self.minimum_kb > 0 {
            ui.label(label(
                format!("Minimum file size  ·  {}", minimum_label(self.minimum_kb)),
                13.,
                SUB,
            ));
        }
        if !busy {
            if self.cancelled {
                ui.label(label("Scan cancelled", 16., SUB));
            } else if self.results.available() {
                ui.horizontal(|ui| {
                    if btn(ui, "View results", false) {
                        self.tab = 1;
                    }
                    if self.results.previewing() {
                        ui.label(label("Starting a new scan closes this dry run.", 13., SUB));
                    }
                });
            } else {
                ui.label(label(
                    "Run on a quiet disk. Results open when the scan finishes.",
                    14.,
                    SUB,
                ));
            }
            return;
        }
        let status = if self.shared.stop.load(Ordering::Relaxed) {
            "Stopping…"
        } else {
            &p.phase
        };
        ui.horizontal(|ui| {
            ui.label(label(status, 16., TEAL));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(label(
                    format!(
                        "{}    ·    {} indexed    ·    {} read    ·    {}m {:02}s",
                        p.filesystem,
                        p.count,
                        size(p.read),
                        self.elapsed.as_secs() / 60,
                        self.elapsed.as_secs() % 60
                    ),
                    13.,
                    SUB,
                ));
            });
        });
        if !p.current.as_os_str().is_empty() {
            ui.add(Label::new(label(p.current.display().to_string(), 14., SUB)).truncate());
        }
        if p.skipped_small > 0 {
            ui.label(label(
                format!("{} files below minimum", p.skipped_small),
                13.,
                SUB,
            ));
        }
        {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 3.), Sense::hover());
            ui.painter().rect_filled(r, 2., EDGE);
            let w = r.width() * 0.22;
            let x = (ui.input(|i| i.time) as f32 * 2.).sin() * 0.5 + 0.5;
            ui.painter().rect_filled(
                Rect::from_min_size(r.min + vec2(x * (r.width() - w), 0.), vec2(w, 3.)),
                2.,
                TEAL,
            );
        }
        ui.add_space(4.);
        if let Some((bytes, seconds)) = p.snapshot {
            ui.label(label(
                format!(
                    "Database backup    ·    {}    ·    {seconds:.1}s",
                    size(bytes)
                ),
                13.,
                SUB,
            ));
        }
    }
    fn quarantine(&mut self, ui: &mut Ui, busy: bool, p: &Progress) {
        let Some(root) = &self.root else { return };
        let dir = root.join(".simpledup/quarantine");
        card().show(ui, |ui| self.restore_controls(ui, busy, p, dir));
    }
    fn restore_controls(&mut self, ui: &mut Ui, busy: bool, p: &Progress, dir: PathBuf) {
        ui.set_width(ui.available_width());
        ui.label(label("Manual restoration", 18., TEXT).strong());
        ui.label(label("Copies are grouped by scan and original path. Remove the corresponding symlink before moving a copy back. Stop scans during restoration.",14.,SUB));
        if self.results.available() && !self.elapsed.is_zero() {
            ui.label(label(
                format!("{} held at last check", size(p.held)),
                14.,
                TEAL,
            ));
        }
        ui.add_enabled_ui(
            !busy && self.setup.is_none() && !self.results.exporting() && dir.is_dir(),
            |ui| {
                ui.horizontal(|ui| {
                    if btn(ui, "Open folder", false) {
                        match std::process::Command::new("xdg-open").arg(&dir).spawn() {
                            Ok(mut child) => {
                                std::thread::spawn(move || child.wait());
                            }
                            Err(e) => self.error = e.to_string(),
                        }
                    }
                    if btn(ui, "Empty quarantine…", false) {
                        self.confirm = true;
                    }
                });
            },
        );
        if self.confirm {
            ui.label(label("Permanently delete verified quarantined copies? Changed or unverifiable files will be retained.",14.,WARN));
            ui.horizontal(|ui| {
                if btn(ui, "Cancel", false) {
                    self.confirm = false
                }
                if btn(ui, "Delete copies", false) {
                    self.start(Mode::Empty)
                }
            });
        }
    }
}
impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        self.draw(ui)
    }
}
impl Drop for App {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.job.take() {
            let _ = j.join();
        }
    }
}
pub fn launch() -> eframe::Result {
    let opts = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_inner_size([940., 670.])
            .with_min_inner_size([740., 580.]),
        ..Default::default()
    };
    eframe::run_native(
        "SimpleDup",
        opts,
        Box::new(|cc| {
            style(&cc.egui_ctx);
            let mut app = App::default();
            if let Some(root) = std::env::args_os().nth(1) {
                app.choose(root.into());
            }
            if app.setup.is_none() {
                app.protect(true);
            }
            Ok(Box::new(app))
        }),
    )
}

#[test]
fn minimum_menu_preserves_custom_size_until_selection() {
    let ctx = Context::default();
    style(&ctx);
    let mut kb = 1234;
    let draw = |kb: &mut u64, events| {
        let mut output = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(740., 580.))),
                events,
                ..Default::default()
            },
            |ui| {
                preset_menu(ui, "Custom kB", 180., kb, MINIMUM_PRESETS, minimum_label);
            },
        );
        output.textures_delta.clear();
        output
    };
    let click = |kb: &mut u64, text: &str| {
        let output = draw(kb, vec![]);
        let pos = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(t) if t.galley.text() == text => Some(t.pos + t.galley.size() * 0.5),
                _ => None,
            })
            .unwrap_or_else(|| panic!("Missing menu label {text}"));
        for pressed in [true, false] {
            let _ = draw(
                kb,
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
            );
        }
    };
    let _ = draw(&mut kb, vec![]);
    click(&mut kb, "1234 kB");
    assert_eq!(kb, 1234);
    click(&mut kb, "100 kB");
    assert_eq!(kb, 100);
}

#[test]
fn minimum_presets_use_exact_decimal_units() {
    assert!(MINIMUM_PRESETS.is_sorted());
    assert_eq!(minimum_label(0), "All nonempty files");
    assert_eq!(minimum_label(100), "100 kB");
    assert_eq!(minimum_label(1_234), "1234 kB");
    assert_eq!(minimum_label(10_000), "10 MB");
    assert_eq!(minimum_label(2_000_000), "2 GB");
    assert_eq!(minimum_label(1_000_000_000), "1 TB");
}

#[test]
fn memory_bar_fits_with_live_usage() {
    let ctx = Context::default();
    style(&ctx);
    let mut app = App::default();
    for (off, limits) in [(false, true), (false, false), (true, false), (true, true)] {
        app.protection_off = off;
        app.next_check = None;
        let mut output = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(740. - 72., 38.))),
                ..Default::default()
            },
            |ui| {
                app.poll(ui.ctx());
                assert!(app.resident_bytes.is_some_and(|rss| rss > 0));
                app.scope.high = limits.then_some(1792 << 20);
                app.scope.max = limits.then_some(2048 << 20);
                app.resident_bytes = Some(2048 << 20);
                app.memory_bar(ui);
                assert!(ui.min_rect().width() <= 668. && ui.min_rect().height() <= 38.);
            },
        );
        output.textures_delta.clear();
        let labels: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                Shape::Text(t) => Some(&t.galley),
                _ => None,
            })
            .collect();
        assert!(labels.iter().any(|g| g.text() == "RSS 2048.0 MiB"));
        assert!(labels.iter().all(|g| g.rows.len() == 1));
        assert!(
            labels
                .iter()
                .all(|g| !g.text().contains("MemoryHigh") && !g.text().contains("RSS guard"))
        );
    }
}

#[test]
fn layout() {
    let ctx = Context::default();
    style(&ctx);
    let mut output = ctx.run_ui(RawInput::default(), |ui| {
        assert!(
            ui.ctx()
                .fonts_mut(|fonts| fonts.has_glyph(&FontId::proportional(14.), '→'))
        );
    });
    output.textures_delta.clear();
    let mut app = App::default();
    for tab in [0, 1, 2, 3] {
        app.tab = tab;
        for (w, h) in [(940., 670.), (740., 580.)] {
            let mut output = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(w, h))),
                    ..Default::default()
                },
                |ui| app.draw(ui),
            );
            output.textures_delta.clear();
            let shapes = ctx.tessellate(output.shapes, 1.0);
            assert!(!shapes.is_empty());
        }
    }
}

#[test]
fn cancelling_keeps_scan_controls_in_place() {
    let ctx = Context::default();
    style(&ctx);
    let mut app = App::default();
    let position = |app: &mut App| {
        let mut output = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(940., 670.))),
                ..Default::default()
            },
            |ui| app.draw(ui),
        );
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                Shape::Text(t) if t.galley.text() == "Automatic" => Some(t.pos),
                _ => None,
            })
            .unwrap()
    };
    let before = position(&mut app);
    let job = std::thread::spawn(|| Err(Cancelled.into()));
    while !job.is_finished() {
        std::thread::yield_now();
    }
    app.job = Some(job);
    app.poll(&ctx);
    assert!(app.cancelled && app.error.is_empty());
    assert_eq!(before, position(&mut app));
}
