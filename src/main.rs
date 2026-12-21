mod memory;
mod ops;
mod scan;
mod store;
mod ui;
fn main() -> eframe::Result {
    ui::launch()
}
#[cfg(test)]
mod tests;
