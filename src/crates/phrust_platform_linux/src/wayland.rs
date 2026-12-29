//! A blank Wayland window, written directly against `wayland-client`: no
//! toolkit, one `Dispatch` impl per interface whose events we need.

use core::ops::RangeInclusive;
use std::io::Write as _;
use std::os::fd::AsFd as _;

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// Errors from connecting to the compositor or drawing.
pub type Error = Box<dyn core::error::Error + Send + Sync + 'static>;

/// Wayland compositor versions supported by this crate.
/// v4 brings `damage_buffer` support.
const WL_COMPOSITOR_VERSIONS: RangeInclusive<u32> = 4..=6;

/// Ping, pong, configure and close all exist in v1.
const XDG_WM_BASE_VERSIONS: RangeInclusive<u32> = 1..=6;

/// `create_pool` and `XRGB8888` are all we need.
const WL_SHM_VERSIONS: RangeInclusive<u32> = 1..=1;

/// XRGB (the top byte is ignored), dark blue-gray background color for the window.
const BACKGROUND_COLOR: u32 = 0xFF_1E_2A_38;

/// Size to use when the compositor lets us pick (it sends 0 x 0).
const DEFAULT_SIZE: (i32, i32) = (640, 480);

/// A desktop window that shows one solid colour.
///
/// Create it with [`WaylandWindow::new`], then call
/// [`WaylandWindow::pump_events`] once per frame until
/// [`WaylandWindow::is_open`] returns `false`.
pub struct WaylandWindow {
    /// Where the compositor's events wait until we dispatch them.
    queue: EventQueue<State>,

    /// Handle that new objects (buffers, pools) register their events with.
    queue_handle: QueueHandle<State>,

    /// Everything the event handlers read or change.
    state: State,

    /// The window role. Kept so the protocol objects live as long as the window.
    _xdg_surface: xdg_surface::XdgSurface,

    /// The desktop-window role. Kept for the same reason.
    _toplevel: xdg_toplevel::XdgToplevel,
}

/// Everything the `Dispatch` impls read or change.
struct State {
    /// The Wayland surface to attach the window to.
    surface: wl_surface::WlSurface,

    /// The shared-memory global, used to make a buffer on each draw.
    shm: wl_shm::WlShm,

    /// The last width of the window the compositor gave us.
    width: i32,

    /// The last height of the window the compositor gave us.
    height: i32,

    /// A flag indicating whether the compositor asked for a new frame.
    needs_redraw: bool,

    /// A flag indicating whether the window is currently open or closed.
    open: bool,
}

impl WaylandWindow {
    /// Connects to `$WAYLAND_DISPLAY` and asks for a window. It appears after
    /// the first [`pump_events`](Self::pump_events) that sees the compositor's
    /// configure.
    ///
    /// # Errors
    /// Fails when there is no compositor, or it lacks a global we need.
    pub fn new(title: &str, app_id: &str) -> Result<Self, Error> {
        // Connect to the Wayland compositor. Fails if no compositor is running or
        // `WAYLAND_DISPLAY` is not set.
        let connection = Connection::connect_to_env()?;
        Self::with_connection(&connection, title, app_id)
    }

    /// Like [`new`](Self::new), on a connection the caller already opened.
    /// The tests use it to talk to an in-process fake compositor.
    fn with_connection(connection: &Connection, title: &str, app_id: &str) -> Result<Self, Error> {
        // Returns the global list and an `EventQueue` for the connection whose events will be
        // dispatched into `State`.
        let (globals, queue) = registry_queue_init::<State>(connection)?;

        // A `QueueHandle`. Every new object needs one, so its future events land in this queue.
        let queue_handle = queue.handle();

        // The type annotation tells `bind` which interface to look for. The trailing `()` is
        // per-object user data, unused here.
        let compositor: wl_compositor::WlCompositor =
            globals.bind(&queue_handle, WL_COMPOSITOR_VERSIONS, ())?;

        // The window manager base.
        let wm_base: xdg_wm_base::XdgWmBase =
            globals.bind(&queue_handle, XDG_WM_BASE_VERSIONS, ())?;

        // The shared memory interface.
        let shm: wl_shm::WlShm = globals.bind(&queue_handle, WL_SHM_VERSIONS, ())?;

        // Just a pixel rectangle so far.
        let surface = compositor.create_surface(&queue_handle, ());

        // Now it is a desktop window. Both objects must live as long as the window; dropping
        // the Rust proxy does not destroy the protocol object.
        let xdg_surface = wm_base.get_xdg_surface(&surface, &queue_handle, ());
        let toplevel = xdg_surface.get_toplevel(&queue_handle, ());

        // Title bar text, and the ID the desktop matches to a `.desktop` file and icon.
        toplevel.set_title(title.to_owned());
        toplevel.set_app_id(app_id.to_owned());

        // No buffer yet. It is only queued; the next `flush` sends it. The compositor
        // answers with a configure, and only then may we attach a buffer.
        surface.commit();

        let state = State {
            surface,
            shm,
            width: DEFAULT_SIZE.0,
            height: DEFAULT_SIZE.1,
            needs_redraw: false,
            open: true,
        };
        Ok(Self { queue, queue_handle, state, _xdg_surface: xdg_surface, _toplevel: toplevel })
    }

    /// `false` once the user closed the window.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.state.open
    }

    /// Sends queued requests, handles every event that has already arrived,
    /// and redraws if the compositor asked for it. Never waits for new events,
    /// so the caller's loop (physics, rendering) keeps running.
    ///
    /// # Errors
    /// Fails when the connection to the compositor breaks.
    pub fn pump_events(&mut self) -> Result<(), Error> {
        // Send our requests (commit, pong, ...).
        self.queue.flush()?;

        // `prepare_read` returns `None` when events are already queued.
        if let Some(guard) = self.queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut fds = [rustix::event::PollFd::new(&fd, rustix::event::PollFlags::IN)];
            let zero = rustix::event::Timespec { tv_sec: 0, tv_nsec: 0 };
            rustix::event::poll(&mut fds, Some(&zero))?;
            if fds[0].revents().is_empty() {
                // Nothing arrived: dropping `guard` cancels the read.
                drop(guard);
            } else {
                // Won't block: the socket has data, or hung up and `read` reports it.
                guard.read()?;
            }
        }

        // Run the `Dispatch` impls for every queued event.
        self.queue.dispatch_pending(&mut self.state)?;

        // Draw after a configure (the first one, and each resize).
        if self.state.needs_redraw {
            self.state.needs_redraw = false;
            self.state.draw(&self.queue_handle)?;
        }
        Ok(())
    }
}

impl State {
    /// Fills the window with [`BACKGROUND_COLOR`] through a shared-memory buffer.
    fn draw(&self, queue_handle: &QueueHandle<Self>) -> Result<(), Error> {
        // 4 bytes per pixel for the XRGB8888 format.
        let stride = self.width * 4;
        let size = stride * self.height;

        // Pixels go in an anonymous in-memory file that the compositor maps too.
        let fd = rustix::fs::memfd_create(c"phrust-shm", rustix::fs::MemfdFlags::CLOEXEC)?;
        let mut file = std::fs::File::from(fd);

        // XRGB8888 is a little-endian `u32`, so the bytes are B, G, R, X.
        let pixel = BACKGROUND_COLOR.to_le_bytes();
        let bytes: Vec<u8> = pixel.iter().copied().cycle().take(usize::try_from(size)?).collect();
        file.write_all(&bytes)?;

        // Sends the fd over the socket; the compositor maps the same memory.
        let pool = self.shm.create_pool(file.as_fd(), size, queue_handle, ());

        // Describes a rectangle of the pool: start at byte 0, this size, this layout.
        let buffer = pool.create_buffer(
            0,
            self.width,
            self.height,
            stride,
            wl_shm::Format::Xrgb8888,
            queue_handle,
            (),
        );

        // Safe: the buffer holds its own reference to the memory.
        pool.destroy();

        // Attach and damage are pending state; `commit` applies them together, so the
        // compositor never shows half a frame. Sent by the next `flush`.
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage_buffer(0, 0, self.width, self.height);
        self.surface.commit();
        Ok(())
    }
}

// Event handlers: one `Dispatch` impl per object whose events we need.

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Globals added or removed later (a new monitor, a new seat) arrive here.
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // "Are you alive?" Without a pong the window is greyed out as not responding.
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // Store the size, but don't draw yet: the batch ends with `xdg_surface.configure`.
            // 0 x 0 means "pick your own size", so we keep the last one.
            xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
                state.width = width;
                state.height = height;
            }
            // The user clicked the close button. Nothing closes on its own.
            xdg_toplevel::Event::Close => state.open = false,
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // End of a configure batch: acknowledge it, then draw at the new size.
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.needs_redraw = true;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The compositor finished reading it. We make a new one per draw, so free it.
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
        }
    }
}

// Objects whose events we ignore. `ignore` drops them quietly; without it an event panics.
delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_shm::WlShm);
// `wl_shm_pool` has no events at all.
delegate_noop!(State: wl_shm_pool::WlShmPool);

#[cfg(test)]
mod tests;
