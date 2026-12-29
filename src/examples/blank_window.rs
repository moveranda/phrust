//! Opens a blank Wayland window and keeps it alive until it is closed.
//!
//! Run with `cargo run --example blank_window`. Wayland exists only on Linux
//! and FreeBSD; elsewhere the example builds but only prints a note, so
//! `cargo test --all-targets` still passes on Windows and macOS.

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn main() -> Result<(), phrust_platform_linux::Error> {
    use core::time::Duration;

    use phrust_platform_linux::WaylandWindow;

    let mut window = WaylandWindow::new("Phrust", "io.github.moveranda.Phrust")?;
    while window.is_open() {
        window.pump_events()?;
        // Stand-in for a physics step and a frame: roughly 60 laps a second.
        std::thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn main() {
    eprintln!("The blank_window example needs Wayland, so it runs only on Linux and FreeBSD.");
}
