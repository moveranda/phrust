//! Tests for [`WaylandWindow`] against a fake compositor.
//!
//! The fake runs on its own thread in the same process, built with
//! `wayland-server` on one end of a socket pair. It records every request
//! the window sends and sends the events a test asks for, so the tests need
//! no desktop session and run the same on CI as on a developer machine.

use core::time::Duration;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use wayland_client::Connection;
use wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::protocol::{wl_buffer, wl_compositor, wl_shm, wl_shm_pool, wl_surface};
use wayland_server::{Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, New};

use super::{BACKGROUND_COLOR, DEFAULT_SIZE, WaylandWindow};

/// How long a test waits for the window and the fake to agree before failing.
const DEADLINE: Duration = Duration::from_secs(5);

/// A `wl_shm_pool` the window created.
struct Pool {
    /// The memory the window filled with pixels.
    fd: OwnedFd,

    /// The size the window gave the pool, in bytes.
    size: i32,
}

/// A `wl_buffer` the window created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Buffer {
    offset: i32,
    width: i32,
    height: i32,
    stride: i32,
    format: wl_shm::Format,
}

/// Everything the window asked the fake compositor to do.
#[derive(Default)]
struct Log {
    title: Option<String>,
    app_id: Option<String>,
    pongs: Vec<u32>,
    acks: Vec<u32>,
    pools: Vec<Pool>,
    buffers: Vec<Buffer>,
    destroyed_buffers: usize,
    attaches: usize,
    damage: Vec<(i32, i32, i32, i32)>,
    commits: usize,
}

/// What a test asks the fake compositor to send.
enum Command {
    /// `xdg_toplevel.configure` with this size, then `xdg_surface.configure`.
    Configure { width: i32, height: i32, serial: u32 },

    /// `xdg_wm_base.ping`.
    Ping(u32),

    /// `xdg_toplevel.close`.
    Close,

    /// `wl_buffer.release` on the newest buffer.
    ReleaseNewestBuffer,

    /// Drop the connection, as a crashed compositor would.
    Disconnect,
}

/// The fake compositor's state, owned by its thread.
struct Server {
    log: Arc<Mutex<Log>>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    buffers: Vec<wl_buffer::WlBuffer>,
}

impl Server {
    /// Writes to the shared log.
    fn log(&self, f: impl FnOnce(&mut Log)) {
        f(&mut self.log.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// Sends the events for `command`.
    fn run(&mut self, command: &Command) {
        match *command {
            Command::Configure { width, height, serial } => {
                self.toplevel.as_ref().expect("no toplevel yet").configure(
                    width,
                    height,
                    Vec::new(),
                );
                self.xdg_surface.as_ref().expect("no xdg_surface yet").configure(serial);
            }
            Command::Ping(serial) => {
                self.wm_base.as_ref().expect("no xdg_wm_base yet").ping(serial);
            }
            Command::Close => self.toplevel.as_ref().expect("no toplevel yet").close(),
            Command::ReleaseNewestBuffer => self.buffers.last().expect("no buffer yet").release(),
            Command::Disconnect => {}
        }
    }
}

/// The window, connected to a fake compositor on another thread.
struct Harness {
    window: WaylandWindow,
    commands: mpsc::Sender<Command>,
    log: Arc<Mutex<Log>>,
    server: Option<JoinHandle<()>>,
}

impl Harness {
    /// Starts the fake compositor and opens a window on it.
    fn new() -> Self {
        let (client_socket, server_socket) = UnixStream::pair().expect("socket pair");
        let log = Arc::new(Mutex::new(Log::default()));
        let (commands, receiver) = mpsc::channel();
        let server = {
            let log = Arc::clone(&log);
            std::thread::spawn(move || serve(server_socket, &log, &receiver))
        };

        let connection = Connection::from_socket(client_socket).expect("client connection");
        let window = WaylandWindow::with_connection(&connection, "Test title", "test.app.id")
            .expect("window on the fake compositor");
        let mut harness = Self { window, commands, log, server: Some(server) };

        // `new` only queues the window requests; the first pump sends them.
        harness.pump_until("the toplevel to exist", |_, log| log.app_id.is_some());
        harness
    }

    /// Asks the fake compositor to send something.
    fn send(&self, command: Command) {
        self.commands.send(command).expect("fake compositor stopped");
    }

    /// Reads the shared log.
    fn log<R>(&self, f: impl FnOnce(&Log) -> R) -> R {
        f(&self.log.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Pumps the window until `done` holds, or panics after [`DEADLINE`].
    fn pump_until(&mut self, what: &str, done: impl Fn(&WaylandWindow, &Log) -> bool) {
        let start = Instant::now();
        loop {
            self.window.pump_events().expect("pump_events");
            if self.log(|log| done(&self.window, log)) {
                return;
            }
            assert!(start.elapsed() < DEADLINE, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Pumps for a short while, for checks that something does *not* happen.
    fn pump_for(&mut self, duration: Duration) {
        let start = Instant::now();
        while start.elapsed() < duration {
            self.window.pump_events().expect("pump_events");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Sends a configure and pumps until the window has drawn `draws` frames.
    fn configure(&mut self, width: i32, height: i32, serial: u32, draws: usize) {
        self.send(Command::Configure { width, height, serial });
        self.pump_until("a draw", |_, log| log.attaches >= draws);
    }

    /// The size of the newest buffer the window drew.
    fn newest_buffer_size(&self) -> (i32, i32) {
        self.log(|log| {
            let buffer = log.buffers.last().expect("no buffer");
            (buffer.width, buffer.height)
        })
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Ignored: the thread is gone already after `Command::Disconnect`.
        let _ = self.commands.send(Command::Disconnect);
        if let Some(server) = self.server.take() {
            let result = server.join();
            if !std::thread::panicking() {
                result.expect("fake compositor panicked");
            }
        }
    }
}

/// The fake compositor's thread: serves one client until told to stop.
fn serve(socket: UnixStream, log: &Arc<Mutex<Log>>, commands: &mpsc::Receiver<Command>) {
    let mut display = Display::<Server>::new().expect("server display");
    let handle = display.handle();
    handle.create_global::<Server, wl_compositor::WlCompositor, ()>(6, ());
    handle.create_global::<Server, xdg_wm_base::XdgWmBase, ()>(6, ());
    handle.create_global::<Server, wl_shm::WlShm, ()>(1, ());
    display.handle().insert_client(socket, Arc::new(TestClient)).expect("insert client");

    let mut server = Server {
        log: Arc::clone(log),
        wm_base: None,
        xdg_surface: None,
        toplevel: None,
        buffers: Vec::new(),
    };
    loop {
        match commands.try_recv() {
            Ok(Command::Disconnect) | Err(mpsc::TryRecvError::Disconnected) => return,
            Ok(command) => server.run(&command),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        display.dispatch_clients(&mut server).expect("dispatch");
        display.flush_clients().expect("flush");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Per-client data `wayland-server` requires. We keep none.
struct TestClient;

impl ClientData for TestClient {
    fn initialized(&self, _: ClientId) {}

    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

/// Globals whose objects the fake does not keep: bind with no user data.
macro_rules! bind_global {
    ($($interface:ty),*) => {$(
        impl GlobalDispatch<$interface, ()> for Server {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<$interface>,
                (): &(),
                data_init: &mut DataInit<'_, Self>,
            ) {
                data_init.init(resource, ());
            }
        }
    )*};
}

bind_global!(wl_compositor::WlCompositor, wl_shm::WlShm);

impl GlobalDispatch<xdg_wm_base::XdgWmBase, ()> for Server {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<xdg_wm_base::XdgWmBase>,
        (): &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        state.wm_base = Some(data_init.init(resource, ()));
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &wl_compositor::WlCompositor,
        request: wl_compositor::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_compositor::Request::CreateSurface { id } = request {
            data_init.init(id, ());
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &wl_surface::WlSurface,
        request: wl_surface::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_surface::Request::Attach { buffer: Some(_), .. } => {
                state.log(|log| log.attaches += 1);
            }
            wl_surface::Request::DamageBuffer { x, y, width, height } => {
                state.log(|log| log.damage.push((x, y, width, height)));
            }
            wl_surface::Request::Commit => state.log(|log| log.commits += 1),
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &xdg_wm_base::XdgWmBase,
        request: xdg_wm_base::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_wm_base::Request::GetXdgSurface { id, .. } => {
                state.xdg_surface = Some(data_init.init(id, ()));
            }
            xdg_wm_base::Request::Pong { serial } => state.log(|log| log.pongs.push(serial)),
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &xdg_surface::XdgSurface,
        request: xdg_surface::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_surface::Request::GetToplevel { id } => {
                state.toplevel = Some(data_init.init(id, ()));
            }
            xdg_surface::Request::AckConfigure { serial } => state.log(|log| log.acks.push(serial)),
            _ => {}
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &xdg_toplevel::XdgToplevel,
        request: xdg_toplevel::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_toplevel::Request::SetTitle { title } => state.log(|log| log.title = Some(title)),
            xdg_toplevel::Request::SetAppId { app_id } => {
                state.log(|log| log.app_id = Some(app_id));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &wl_shm::WlShm,
        request: wl_shm::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_shm::Request::CreatePool { id, fd, size } = request {
            data_init.init(id, ());
            state.log(|log| log.pools.push(Pool { fd, size }));
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &wl_shm_pool::WlShmPool,
        request: wl_shm_pool::Request,
        (): &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_shm_pool::Request::CreateBuffer { id, offset, width, height, stride, format } =
            request
        {
            let format = format.into_result().expect("known format");
            state.buffers.push(data_init.init(id, ()));
            state.log(|log| log.buffers.push(Buffer { offset, width, height, stride, format }));
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for Server {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &wl_buffer::WlBuffer,
        request: wl_buffer::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let wl_buffer::Request::Destroy = request {
            state.log(|log| log.destroyed_buffers += 1);
        }
    }
}

#[test]
fn new_window_sends_title_and_app_id_and_waits_for_configure() {
    let mut harness = Harness::new();
    harness.pump_for(Duration::from_millis(50));

    assert!(harness.window.is_open());
    harness.log(|log| {
        assert_eq!(log.title.as_deref(), Some("Test title"));
        assert_eq!(log.app_id.as_deref(), Some("test.app.id"));
        // One empty commit, and no buffer until the compositor configures us.
        assert_eq!(log.commits, 1);
        assert_eq!(log.attaches, 0);
        assert!(log.buffers.is_empty());
    });
}

#[test]
fn first_configure_acks_and_draws_a_solid_frame() {
    let mut harness = Harness::new();
    harness.configure(0, 0, 7, 1);

    let (width, height) = DEFAULT_SIZE;
    harness.log(|log| {
        assert_eq!(log.acks, [7]);
        assert_eq!(
            log.buffers,
            [Buffer {
                offset: 0,
                width,
                height,
                stride: width * 4,
                format: wl_shm::Format::Xrgb8888
            }]
        );
        assert_eq!(log.damage, [(0, 0, width, height)]);
        assert_eq!(log.commits, 2);

        let [pool] = log.pools.as_slice() else {
            panic!("expected one pool, got {}", log.pools.len())
        };
        assert_eq!(pool.size, width * 4 * height);
        let mut pixels = vec![0; usize::try_from(pool.size).unwrap()];
        std::fs::File::from(pool.fd.try_clone().unwrap()).read_exact_at(&mut pixels, 0).unwrap();
        for pixel in pixels.as_chunks::<4>().0 {
            assert_eq!(*pixel, BACKGROUND_COLOR.to_le_bytes());
        }
    });
}

#[test]
fn configure_size_is_used_only_when_both_sides_are_positive() {
    let default = DEFAULT_SIZE;
    for (configured, expected) in [
        ((800, 600), (800, 600)),
        ((0, 0), default),
        ((800, 0), default),
        ((0, 600), default),
        ((-1, 600), default),
    ] {
        let mut harness = Harness::new();
        harness.configure(configured.0, configured.1, 1, 1);
        assert_eq!(harness.newest_buffer_size(), expected, "configure {configured:?}");
    }
}

#[test]
fn each_configure_redraws_once_at_the_new_size() {
    let mut harness = Harness::new();
    harness.configure(800, 600, 1, 1);
    harness.configure(1024, 768, 2, 2);
    assert_eq!(harness.newest_buffer_size(), (1024, 768));

    // A 0 x 0 configure keeps the last size, not the default.
    harness.configure(0, 0, 3, 3);
    assert_eq!(harness.newest_buffer_size(), (1024, 768));

    // No configure, no draw.
    harness.pump_for(Duration::from_millis(50));
    harness.log(|log| {
        assert_eq!(log.acks, [1, 2, 3]);
        assert_eq!(log.attaches, 3);
        assert_eq!(log.buffers.len(), 3);
    });
}

#[test]
fn ping_is_answered_with_pong() {
    let mut harness = Harness::new();
    harness.send(Command::Ping(42));
    harness.pump_until("a pong", |_, log| !log.pongs.is_empty());
    harness.log(|log| assert_eq!(log.pongs, [42]));
}

#[test]
fn close_event_closes_the_window() {
    let mut harness = Harness::new();
    harness.configure(0, 0, 1, 1);
    assert!(harness.window.is_open());

    harness.send(Command::Close);
    harness.pump_until("the window to close", |window, _| !window.is_open());
}

#[test]
fn released_buffer_is_destroyed() {
    let mut harness = Harness::new();
    harness.configure(0, 0, 1, 1);
    harness.log(|log| assert_eq!(log.destroyed_buffers, 0));

    harness.send(Command::ReleaseNewestBuffer);
    harness.pump_until("the buffer to be destroyed", |_, log| log.destroyed_buffers == 1);
}

#[test]
fn lost_connection_is_an_error() {
    let mut harness = Harness::new();
    harness.send(Command::Disconnect);
    harness.server.take().expect("server thread").join().expect("fake compositor panicked");

    let start = Instant::now();
    while harness.window.pump_events().is_ok() {
        assert!(
            start.elapsed() < DEADLINE,
            "pump_events kept succeeding after the compositor left"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}
