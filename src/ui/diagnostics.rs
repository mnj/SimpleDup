use super::*;
use crate::preview::{Check, diagnostics};

#[derive(Default)]
pub(super) struct Diagnostics {
    open: bool,
    worker: Option<JoinHandle<Vec<Check>>>,
    checks: Vec<Check>,
}

impl Diagnostics {
    pub fn start(&mut self) {
        self.open = true;
        if self.worker.is_none() {
            self.worker = Some(std::thread::spawn(diagnostics));
        }
    }

    pub fn show(&mut self, ctx: &Context) {
        if !self.open {
            return;
        }
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            self.checks = self.worker.take().unwrap().join().unwrap_or_else(|_| {
                vec![Check {
                    name: "Diagnostics",
                    result: Err(anyhow::anyhow!("Worker stopped unexpectedly")),
                }]
            });
        }
        let mut retry = false;
        Window::new("Preview diagnostics")
            .open(&mut self.open)
            .default_width(520.)
            .collapsible(false)
            .vscroll(true)
            .show(ctx, |ui| {
                ui.label("Both decoders need Bubblewrap. Either decoder can provide previews. Each test uses a built-in JPEG.");
                ui.separator();
                if self.worker.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Testing sandbox startup and JPEG decoding…");
                    });
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return;
                }
                for check in &self.checks {
                    let color = if check.result.is_ok() { TEAL } else { WARN };
                    ui.add(Label::new(label(check.summary(), 14., color)).wrap());
                }
                ui.separator();
                ui.horizontal(|ui| {
                    retry = btn(ui, "Run again", false);
                    if btn(ui, "Copy report", false) {
                        let report = self.checks.iter().map(Check::summary).collect::<Vec<_>>().join("\n");
                        ctx.copy_text(format!("SimpleDup {} · Preview diagnostics\n{report}", env!("CARGO_PKG_VERSION")));
                    }
                });
            });
        if retry {
            self.start();
        }
    }
}
