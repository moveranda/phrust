//! Linux platform layer for Phrust.
//!
//! Provides Linux-specific (Wayland) windowing and integration used by the
//! Phrust physics engine's WebGPU frontend.

#[cfg(all(feature = "wayland", any(target_os = "linux", target_os = "freebsd")))]
pub use wayland::{Error, WaylandWindow};

#[cfg(all(feature = "wayland", any(target_os = "linux", target_os = "freebsd")))]
mod wayland;
