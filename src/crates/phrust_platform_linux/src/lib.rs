//! Linux platform layer for Phrust.
//!
//! Provides Linux-specific (Wayland) windowing and integration used by the
//! Phrust physics engine's WebGPU frontend.

#[cfg(all(feature = "wayland", any(target_os = "linux", target_os = "freebsd")))]
pub use wayland::{Error, WaylandWindow};

#[cfg(all(feature = "wayland", any(target_os = "linux", target_os = "freebsd")))]
mod wayland;

#[cfg(test)]
mod tests {
    /// Placeholder that runs on every platform, so the test step has at least
    /// one test on Windows and macOS, where the Wayland tests are compiled out.
    /// Remove it once code that builds everywhere has tests of its own.
    #[test]
    fn crate_builds_on_every_platform() {
        let wayland =
            cfg!(all(feature = "wayland", any(target_os = "linux", target_os = "freebsd")));
        let unix_wayland_os = cfg!(any(target_os = "linux", target_os = "freebsd"));
        assert!(
            !wayland || unix_wayland_os,
            "the Wayland backend is only built on Linux and FreeBSD"
        );
    }
}
