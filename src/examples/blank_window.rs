//! Opens a blank Wayland window and keeps it alive until it is closed.
//!
//! Run with `cargo run --example blank_window`.

use core::time::Duration;

use phrust_platform_linux::{Error, WaylandWindow};

fn main() -> Result<(), Error> {
    let mut window = WaylandWindow::new("Phrust", "io.github.moveranda.Phrust")?;
    while window.is_open() {
        window.pump_events()?;
        // Stand-in for a physics step and a frame: roughly 60 laps a second.
        std::thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}
