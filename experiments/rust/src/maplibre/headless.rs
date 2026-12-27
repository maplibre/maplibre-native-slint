//! The map, rendered with mln-rs on a thread of its own.
//!
//! mln-rs drives a map on the thread that owns it: style loading, tile layout
//! and drawing are all calls made from that thread, while its network and tile
//! work runs on threads of its own. So the map lives on a render thread, and
//! the UI thread only posts commands and picks up finished frames.
//!
//! - [`MapLibre`] is the UI thread's handle.
//! - [`Inbox`] is what the two threads meet at.
//! - [`Engine`] owns the map on the render thread.

#[cfg(shared_frames)]
use std::cell::RefCell;
use std::path::{Path, PathBuf};
#[cfg(shared_frames)]
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mln_rs::mln_engine::camera::{
    AnimationOptions, Camera, CameraCommandId, CameraOptions, CameraUpdate, CameraUpdateMode,
};
use mln_rs::mln_engine::map::MapEvent;
use mln_rs::mln_style::geo::LatLng;
use mln_rs::mln_style::size::Size as MapSize;
#[cfg(shared_frames)]
use mln_rs::{AcquiredFrame, BorrowedRing, ConsumerSync, Device, GpuSync, SyncKind, SyncKinds};
use mln_rs::{
    Context, ContextOptions, DemandMode, FrameDisposition, LogicalExtent, Map, MapOptions,
    MapTarget,
};
#[cfg(shared_frames)]
use slint::wgpu_30::wgpu;

#[cfg(shared_frames)]
use super::shared::{Bridge, Gpu, RING_DEPTH, SharedFrame};
use crate::Size;

const MIN_ZOOM: f64 = 0.0;
const MAX_ZOOM: f64 = 22.0;
const MIN_PITCH: f64 = 0.0;
const MAX_PITCH: f64 = 60.0;
const MAX_ABS_LAT: f64 = 85.0;
const WHEEL_STEP: f64 = 0.5;
const DOUBLE_CLICK_STEP: f64 = 1.0;

/// How long the render thread sleeps with nothing to do before looking again.
/// Only a safety net: the map wakes the inbox whenever it has something new,
/// and a scheduled repaint sets its own deadline.
const IDLE_TICK: Duration = Duration::from_millis(250);

/// How often the render thread polls the window's device for frames coming
/// back while every texture of the ring is held.
const STALL_POLL: Duration = Duration::from_millis(1);

/// Minimum interval between consecutive frames, so continuous animations do
/// not spin the render thread far past the display refresh rate or exhaust the
/// shared texture ring.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// When to try again something that failed for want of a resource, such as GPU
/// memory, which may come back without anything telling the map. Waits longer
/// after each failure in a row.
#[derive(Debug, Default)]
struct Retry {
    /// Not before this, once a try has failed.
    at: Option<Instant>,
    /// How long the last failure waits.
    wait: Duration,
}

impl Retry {
    const FIRST: Duration = Duration::from_secs(1);
    const LONGEST: Duration = Duration::from_secs(10);

    fn due(&self, now: Instant) -> bool {
        self.at.is_none_or(|at| at <= now)
    }

    fn failed(&mut self, now: Instant) {
        self.wait = (self.wait * 2).clamp(Self::FIRST, Self::LONGEST);
        self.at = Some(now + self.wait);
    }

    fn succeeded(&mut self) {
        *self = Self::default();
    }
}

/// Fly-to duration. The map picks one from the distance when none is given;
/// `MAPLIBRE_FLY_MS` overrides it, for GPUs too slow to animate a long flight.
fn fly_duration() -> Option<Duration> {
    super::env_value("MAPLIBRE_FLY_MS")
        .and_then(|value| value.parse().ok())
        .map(Duration::from_millis)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MapCamera {
    pub lat: f64,
    pub lon: f64,
    pub zoom: f64,
    pub bearing: f64,
    pub pitch: f64,
}

impl MapCamera {
    pub fn clamped(self) -> Self {
        Self {
            lat: clamp_lat(self.lat),
            lon: normalize_lon(self.lon),
            zoom: clamp_zoom(self.zoom),
            bearing: normalize_bearing(self.bearing),
            pitch: clamp_pitch(self.pitch),
        }
    }

    /// The camera the map reported.
    fn reported(camera: &Camera) -> Self {
        Self {
            lat: camera.center.latitude(),
            lon: camera.center.longitude(),
            zoom: camera.zoom,
            bearing: camera.bearing,
            pitch: camera.pitch,
        }
    }

    /// The camera as the map takes it.
    fn options(self) -> CameraOptions {
        CameraOptions {
            center: LatLng::new(self.lat, self.lon).ok(),
            zoom: Some(self.zoom),
            bearing: Some(self.bearing),
            pitch: Some(self.pitch),
            ..Default::default()
        }
    }
}

/// Camera state and the pointer interactions that change it. Kept free of any
/// rendering so it can be exercised in tests.
#[derive(Debug, Default)]
struct CameraController {
    camera: MapCamera,
    /// Where the pointer was last seen during a drag.
    drag_from: Option<(f32, f32)>,
}

impl CameraController {
    fn mouse_moved(&mut self, x: f32, y: f32) -> bool {
        let Some(last) = self.drag_from.replace((x, y)) else {
            self.drag_from = None;
            return false;
        };
        let dx = f64::from(x - last.0);
        let dy = f64::from(y - last.1);

        // A drag is in screen space, so it has to be un-rotated by the bearing
        // or the map runs off sideways.
        let camera = &mut self.camera;
        let (sin, cos) = camera.bearing.to_radians().sin_cos();
        let east = dx * cos - dy * sin;
        let north = -dx * sin - dy * cos;

        let (lon_per_px, lat_per_px) = degrees_per_pixel(camera.zoom, camera.lat);
        camera.lon = normalize_lon(camera.lon - east * lon_per_px);
        camera.lat = clamp_lat(camera.lat - north * lat_per_px);
        true
    }

    fn wheel_zoomed(&mut self, delta: f32) -> bool {
        if delta == 0.0 {
            return false;
        }
        let direction = if delta > 0.0 { -1.0 } else { 1.0 };
        self.camera.zoom = clamp_zoom(self.camera.zoom + direction * WHEEL_STEP);
        true
    }

    fn double_clicked(&mut self, shift: bool) {
        let step = if shift {
            -DOUBLE_CLICK_STEP
        } else {
            DOUBLE_CLICK_STEP
        };
        self.camera.zoom = clamp_zoom(self.camera.zoom + step);
    }
}

/// A frame read back from the GPU, as premultiplied RGBA ready for Slint
/// without a second copy on the UI thread.
pub type Pixels = slint::SharedPixelBuffer<slint::Rgba8Pixel>;

/// A rendered map image.
pub enum Frame {
    Pixels(Pixels),
    /// A texture the window's device can sample as it is.
    #[cfg(shared_frames)]
    Shared(SharedFrame),
}

/// A frame on its way to the UI thread.
struct Delivery {
    frame: Frame,
    /// Where the map has its own camera, sent while it is flying and once it
    /// has landed so the UI can follow.
    camera: Option<MapCamera>,
    /// The latest fly-to the render thread had taken on when it drew this.
    flight: u64,
    rendered_at: Option<Instant>,
}

enum Command {
    Resize((u32, u32)),
    Style(String),
    Camera(MapCamera),
    /// Hand the camera to the map and let it fly there itself.
    FlyTo {
        camera: MapCamera,
        duration: Option<Duration>,
        id: u64,
    },
    /// The window's device, which the map renders on from now on.
    #[cfg(shared_frames)]
    Gpu(Gpu),
    /// The UI is done with a frame of a ring.
    #[cfg(shared_frames)]
    Release {
        ring: u64,
        slot: usize,
    },
}

/// Map state the UI shows, written by the render thread. Kept out of
/// [`Delivery`] because the map can settle without drawing another frame.
#[derive(Default)]
struct Status {
    style_loaded: AtomicBool,
    idle: AtomicBool,
}

/// UI-thread handle to the map. Every change is forwarded to the render
/// thread; finished frames are picked up with [`MapLibre::take_frame`].
pub struct MapLibre {
    /// Where commands go; closing it is what tells the render thread to
    /// return.
    inbox: Arc<Inbox>,
    render_thread: Option<JoinHandle<()>>,
    frames: Receiver<Delivery>,
    status: Arc<Status>,
    controller: CameraController,
    size: (u32, u32),
    /// Counts fly-tos, so a frame can be matched to the one it was drawn for.
    flight: u64,
    /// Puts shared frames on screen and hands them back once drawn.
    #[cfg(shared_frames)]
    bridge: Rc<RefCell<Bridge>>,
}

impl MapLibre {
    /// `on_frame` is called on the render thread each time a frame is ready to
    /// be taken. `share` hands frames over as textures once the window's device
    /// is known; see [`MapLibre::attach_window`].
    pub fn new(
        size: Size,
        style_url: String,
        camera: MapCamera,
        share: bool,
        on_frame: impl Fn() + Send + 'static,
    ) -> Self {
        let size = safe_size(size);
        let inbox = Arc::new(Inbox::default());
        let status = Arc::new(Status::default());
        // A single slot: if the UI falls behind there is no point queueing
        // stale frames.
        let (frame_tx, frames) = sync_channel(1);
        let render_thread = std::thread::Builder::new()
            .name("maplibre-render".to_owned())
            .spawn({
                let inbox = Arc::clone(&inbox);
                let status = Arc::clone(&status);
                move || {
                    crate::trace::register_thread("maplibre-render");
                    let mut engine = Engine::new(size, style_url, camera, inbox, status);
                    engine.share = share;
                    render_loop(engine, &frame_tx, &on_frame);
                }
            })
            .expect("spawning the map render thread");

        Self {
            inbox,
            render_thread: Some(render_thread),
            frames,
            status,
            controller: CameraController {
                camera,
                drag_from: None,
            },
            size,
            flight: 0,
            #[cfg(shared_frames)]
            bridge: Rc::default(),
        }
    }

    /// Lets shared frames reach `window`: hands the map the window's device
    /// once Slint has set it up, and learns when each draw is submitted, which
    /// has to happen before the frames it showed can be handed back.
    #[cfg(shared_frames)]
    pub fn attach_window(&self, window: &slint::Window) {
        let inbox = Arc::clone(&self.inbox);
        let drawn = Arc::clone(&self.inbox);
        Bridge::attach(
            &self.bridge,
            window,
            move |gpu| inbox.send(Command::Gpu(gpu)),
            // By now Slint has done any reconfiguring this draw needed.
            move || drawn.resume(),
        );
    }

    /// Keeps the map off the shared device, until Slint has drawn the window
    /// or `resume_after_window` is called.
    #[cfg(shared_frames)]
    pub fn pause_for_window(&self) -> impl Fn() + Clone + 'static {
        let inbox = Arc::clone(&self.inbox);
        move || inbox.pause()
    }

    /// Lets the map back onto the shared device, for when no draw does.
    #[cfg(shared_frames)]
    pub fn resume_after_window(&self) -> impl Fn() + 'static {
        let inbox = Arc::clone(&self.inbox);
        move || inbox.resume()
    }

    /// The image to show for a shared frame, or `None` if it cannot be shown,
    /// in which case the frame is handed straight back.
    #[cfg(shared_frames)]
    pub fn show_shared(&mut self, frame: SharedFrame) -> Option<slint::Image> {
        self.bridge.borrow_mut().show(frame)
    }

    /// Takes the newest finished frame, if there is one since the last call.
    pub fn take_frame(&mut self) -> Option<Frame> {
        let mut latest = None;
        let mut skipped = 0u64;
        for delivery in self.frames.try_iter() {
            if latest.is_some() {
                skipped += 1;
            }
            latest = Some(delivery);
        }
        if skipped > 0 {
            crate::trace::count_by("ui.take_frame.skipped", skipped);
        }
        let delivery = latest?;
        self.inbox.frame_taken();
        crate::trace::record_since("e2e.delivery_latency", delivery.rendered_at);
        // While the map is flying it owns the camera, so follow it. A frame
        // drawn before the latest command reached the render thread still
        // carries the flight before it, and its camera is out of date.
        if let Some(camera) = delivery.camera
            && delivery.flight == self.flight
        {
            self.controller.camera = camera;
        }
        Some(delivery.frame)
    }

    pub fn camera(&self) -> MapCamera {
        self.controller.camera
    }

    pub fn style_loaded(&self) -> bool {
        self.status.style_loaded.load(Ordering::Relaxed)
    }

    pub fn map_idle(&self) -> bool {
        self.status.idle.load(Ordering::Relaxed)
    }

    pub fn load_style(&mut self, style_url: &str) {
        self.inbox.send(Command::Style(style_url.to_owned()));
    }

    pub fn resize(&mut self, size: Size) {
        let size = safe_size(size);
        if self.size != size {
            self.size = size;
            self.inbox.send(Command::Resize(size));
        }
    }

    /// Lets the map fly to a place. Anything else that moves the camera
    /// cancels the flight, because it sends an absolute camera.
    pub fn fly_to(&mut self, lat: f64, lon: f64, zoom: f64) {
        self.controller.drag_from = None;
        self.flight += 1;
        self.inbox.send(Command::FlyTo {
            camera: MapCamera {
                lat,
                lon,
                zoom,
                ..self.controller.camera
            }
            .clamped(),
            duration: fly_duration(),
            id: self.flight,
        });
    }

    /// Sends the camera as it is now, which cancels a flight.
    fn push_camera(&mut self) {
        // Frames of the cancelled flight may still be on their way. Counting
        // up makes `take_frame` ignore the camera they carry.
        self.flight += 1;
        self.inbox.send(Command::Camera(self.controller.camera));
    }

    pub fn set_zoom(&mut self, zoom: f64) {
        self.controller.camera.zoom = clamp_zoom(zoom);
        self.push_camera();
    }

    pub fn set_pitch(&mut self, pitch: f64) {
        self.controller.camera.pitch = clamp_pitch(pitch);
        self.push_camera();
    }

    pub fn set_bearing(&mut self, bearing: f64) {
        self.controller.camera.bearing = normalize_bearing(bearing);
        self.push_camera();
    }

    pub fn mouse_pressed(&mut self, x: f32, y: f32) {
        self.controller.drag_from = Some((x, y));
    }

    pub fn mouse_released(&mut self) {
        self.controller.drag_from = None;
    }

    pub fn mouse_moved(&mut self, x: f32, y: f32) {
        if self.controller.mouse_moved(x, y) {
            self.push_camera();
        }
    }

    pub fn wheel_zoomed(&mut self, delta: f32) {
        if self.controller.wheel_zoomed(delta) {
            self.push_camera();
        }
    }

    pub fn double_clicked(&mut self, shift: bool) {
        self.controller.double_clicked(shift);
        self.push_camera();
    }
}

impl Drop for MapLibre {
    fn drop(&mut self) {
        self.inbox.close();
        // The frames on screen go back too, or their textures would outlive
        // the map that drew them.
        #[cfg(shared_frames)]
        self.bridge.borrow_mut().let_go_of_all();
        // Waiting lets the map tear down its renderer and close the tile cache
        // properly. The render thread never blocks on the frame channel.
        if let Some(handle) = self.render_thread.take() {
            let _ = handle.join();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What reaches the render thread: the UI's commands, and wakes from the map
/// for work it has finished on its own threads.
///
/// It also keeps the map off the window's device while Slint may reconfigure
/// the window's surface; see `window::before_reconfigure`.
#[derive(Default)]
struct Inbox {
    state: Mutex<InboxState>,
    changed: Condvar,
    /// Slint may be about to reconfigure the window's surface: the map draws
    /// nothing until it no longer is.
    paused: AtomicBool,
    /// Set by the render thread when it actually hits a pause, so `resume`
    /// only wakes it when a draw was held back.
    #[cfg(shared_frames)]
    wake_on_resume: AtomicBool,
    /// A finished frame is sitting in the channel waiting for the UI thread to
    /// take it, so rendering another would only overwrite or drop it.
    frame_pending: AtomicBool,
    /// Held while the map draws, so a pause can wait for a frame under way.
    drawing: Mutex<()>,
}

#[derive(Default)]
struct InboxState {
    commands: Vec<Command>,
    /// Something arrived since the render thread last waited.
    woken: bool,
    /// The UI has let go of the map.
    closed: bool,
}

impl Inbox {
    fn send(&self, command: Command) {
        let mut state = lock(&self.state);
        state.commands.push(command);
        state.woken = true;
        self.changed.notify_all();
    }

    fn wake(&self) {
        lock(&self.state).woken = true;
        self.changed.notify_all();
    }

    fn close(&self) {
        lock(&self.state).closed = true;
        self.changed.notify_all();
    }

    /// Blocks until something arrives or `deadline` passes.
    fn wait(&self, deadline: Instant) {
        let _s = crate::trace::span("render.wait");
        let mut state = lock(&self.state);
        while !state.woken && !state.closed {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            state = self
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        state.woken = false;
    }

    /// The commands that have arrived, or `None` once the inbox has closed.
    fn take(&self) -> Option<Vec<Command>> {
        let mut state = lock(&self.state);
        (!state.closed).then(|| std::mem::take(&mut state.commands))
    }

    /// Keeps the map off the device from now on, waiting out a frame it has
    /// under way.
    #[cfg(shared_frames)]
    fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        let start = crate::trace::now();
        drop(lock(&self.drawing));
        if let Some(start) = start {
            let end = Instant::now();
            crate::trace::record_span("ui.inbox.pause_wait", start, end);
            if end.saturating_duration_since(start) >= Duration::from_micros(100) {
                crate::trace::count("ui.inbox.pause_contended");
            }
        }
    }

    /// Lets the map draw again after a pause, waking the render thread only if
    /// it actually tried to render while paused.
    #[cfg(shared_frames)]
    fn resume(&self) {
        if self.paused.swap(false, Ordering::SeqCst)
            && self.wake_on_resume.swap(false, Ordering::SeqCst)
        {
            self.wake();
        }
    }

    /// Returns whether the map is paused; if so, asks `resume` to wake the
    /// render thread once the pause ends.
    fn is_paused_for_render(&self) -> bool {
        if !self.paused.load(Ordering::SeqCst) {
            return false;
        }
        #[cfg(shared_frames)]
        {
            self.wake_on_resume.store(true, Ordering::SeqCst);
            if !self.paused.load(Ordering::SeqCst) {
                self.wake_on_resume.store(false, Ordering::Relaxed);
                return false;
            }
        }
        true
    }

    fn mark_frame_sent(&self) {
        self.frame_pending.store(true, Ordering::Release);
    }

    fn frame_taken(&self) {
        if self.frame_pending.swap(false, Ordering::AcqRel) {
            self.wake();
        }
    }

    fn frame_pending(&self) -> bool {
        self.frame_pending.load(Ordering::Acquire)
    }

    fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Leave to use the device, held until dropped, or `None` while paused.
    fn draw(&self) -> Option<MutexGuard<'_, ()>> {
        let guard = {
            let _s = crate::trace::span("render.draw_lock_wait");
            lock(&self.drawing)
        };
        if self.is_paused_for_render() {
            crate::trace::count("render.draw_paused");
            None
        } else {
            Some(guard)
        }
    }
}

/// The ring of textures the map renders into on the window's device.
#[cfg(shared_frames)]
struct Ring {
    /// Tells a frame handed back from this ring from one of a ring replaced
    /// since.
    id: u64,
    /// The device the textures are on.
    device: wgpu::Device,
    textures: Vec<wgpu::Texture>,
    /// The frames the UI holds, by slot.
    held: Vec<Option<AcquiredFrame>>,
}

#[cfg(shared_frames)]
impl Ring {
    /// The pixel format `slint::Image` takes.
    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

    /// A ring of textures on the window's device, and the same textures as the
    /// map borrows them. Fails if the device cannot make them, such as for want
    /// of memory.
    fn new(gpu: &Gpu, (width, height): (u32, u32)) -> Result<(Self, BorrowedRing), String> {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

        let descriptor = wgpu::TextureDescriptor {
            label: Some("map frame"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: Self::FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        // wgpu panics on an error that no scope takes. Scopes belong to the
        // thread, so these take none of the window's.
        let memory = gpu.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let textures: Vec<_> = {
            let _s = crate::trace::span("render.ring_create_textures");
            (0..RING_DEPTH)
                .map(|_| gpu.device.create_texture(&descriptor))
                .collect()
        };
        let (validation, memory) = {
            let _s = crate::trace::span("render.ring_error_scope_pop");
            (
                pollster::block_on(validation.pop()),
                pollster::block_on(memory.pop()),
            )
        };
        if let Some(error) = memory.or(validation) {
            return Err(error.to_string());
        }
        crate::trace::count("render.ring.created");
        let borrowed = BorrowedRing::webgpu(mln_rs::mln_webgpu::BorrowedTextures {
            textures: textures.clone(),
            size: mln_rs::mln_gfx::Size::new(width, height),
            depth_textures: Vec::new(),
        });
        let ring = Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            device: gpu.device.clone(),
            held: (0..textures.len()).map(|_| None).collect(),
            textures,
        };
        Ok((ring, borrowed))
    }
}

/// Owns the map for the lifetime of the render thread.
struct Engine {
    // Fields drop in order: the map has to go before the context, which
    // flushes the tile cache once its last map has gone.
    map: Option<Map>,
    context: Option<Context>,
    inbox: Arc<Inbox>,
    status: Arc<Status>,
    /// The size the UI asked for.
    size: (u32, u32),
    /// The size of the map's render target, which `render` brings to `size`.
    target_size: (u32, u32),
    style_url: String,
    camera: MapCamera,
    /// A fly-to that has not been started yet.
    pending_fly: Option<(MapCamera, Option<Duration>)>,
    /// The camera command flying the map, while one is.
    flying: Option<CameraCommandId>,
    /// The last fly-to taken on.
    flight: u64,
    /// Send the camera with the next frame even though nothing is flying, so
    /// the UI learns where a flight ended.
    report_camera: bool,
    /// Something the UI asked for has not been drawn yet.
    dirty: bool,
    /// The last frame said the map changes without new commands: a transition
    /// runs, or symbols are fading in.
    animating: bool,
    /// Every texture of the ring is held by the UI, so there is nowhere to
    /// draw until one comes back.
    stalled: bool,
    /// When the last frame was delivered to the UI, for frame pacing.
    last_sent: Option<Instant>,
    /// Render into a ring on the window's device once it is known, rather
    /// than reading frames back.
    #[cfg_attr(not(shared_frames), allow(dead_code))]
    share: bool,
    /// When to make a map again after failing to.
    map_retry: Retry,
    #[cfg(shared_frames)]
    gpu: Option<Gpu>,
    #[cfg(shared_frames)]
    ring: Option<Ring>,
    /// When to try sharing again after failing to.
    #[cfg(shared_frames)]
    share_retry: Retry,
}

impl Engine {
    fn new(
        size: (u32, u32),
        style_url: String,
        camera: MapCamera,
        inbox: Arc<Inbox>,
        status: Arc<Status>,
    ) -> Self {
        Self {
            map: None,
            context: None,
            inbox,
            status,
            size,
            target_size: size,
            style_url,
            camera,
            pending_fly: None,
            flying: None,
            flight: 0,
            report_camera: false,
            dirty: true,
            animating: false,
            stalled: false,
            last_sent: None,
            share: false,
            map_retry: Retry::default(),
            #[cfg(shared_frames)]
            gpu: None,
            #[cfg(shared_frames)]
            ring: None,
            #[cfg(shared_frames)]
            share_retry: Retry::default(),
        }
    }

    /// Takes on what a command asks for. Leaves anything that needs the device
    /// to [`Engine::render`], as the map may be paused.
    fn apply(&mut self, command: Command) {
        match command {
            Command::Resize(size) => {
                if self.size != size {
                    self.size = size;
                    // The ring is replaced, whoever holds its textures.
                    self.stalled = false;
                    self.mark_dirty();
                }
            }
            Command::Style(url) => {
                if self.style_url != url {
                    self.style_url = url;
                    self.status.style_loaded.store(false, Ordering::Relaxed);
                    if let Some(map) = &mut self.map {
                        map.load_style_url(&self.style_url);
                    }
                    self.mark_dirty();
                }
            }
            Command::Camera(camera) => {
                self.pending_fly = None;
                if self.flying.take().is_some()
                    && let Some(map) = &mut self.map
                {
                    map.cancel_transitions();
                }
                self.report_camera = false;
                self.camera = camera;
                self.mark_dirty();
            }
            Command::FlyTo {
                camera,
                duration,
                id,
            } => {
                self.flight = id;
                self.pending_fly = Some((camera, duration));
                self.mark_dirty();
            }
            #[cfg(shared_frames)]
            Command::Gpu(gpu) => {
                if self.share {
                    self.gpu = Some(gpu);
                    self.share_retry.succeeded();
                    self.stalled = false;
                    self.mark_dirty();
                }
            }
            #[cfg(shared_frames)]
            Command::Release { ring, slot } => self.release(ring, slot),
        }
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.status.idle.store(false, Ordering::Relaxed);
    }

    fn drop_map(&mut self) {
        self.map = None;
        self.flying = None;
        self.animating = false;
        self.stalled = false;
        self.status.style_loaded.store(false, Ordering::Relaxed);
        #[cfg(shared_frames)]
        {
            self.ring = None;
        }
    }

    /// Whether the map has something new to render right now, ignoring
    /// backpressure and frame pacing.
    fn has_work(&self, now: Instant) -> bool {
        if self.map.is_none() {
            return self.map_retry.due(now);
        }
        self.dirty
            || self.animating
            || self.share_due()
            || self.map.as_ref().is_some_and(|map| {
                map.has_pending_update() || map.repaint_at().is_some_and(|at| at <= now)
            })
    }

    /// If frame pacing is holding back the next frame, returns when it may
    /// proceed.
    fn paced_until(&self, now: Instant) -> Option<Instant> {
        let last = self.last_sent?;
        let deadline = last + FRAME_INTERVAL;
        (now < deadline).then_some(deadline)
    }

    /// Whether another frame is worth rendering.
    fn wants_frame(&self) -> bool {
        if self.stalled || self.inbox.frame_pending() {
            return false;
        }
        let now = Instant::now();
        if !self.has_work(now) || self.paced_until(now).is_some() {
            return false;
        }
        !self.inbox.is_paused_for_render()
    }

    /// When the render thread has to look again with nothing arriving.
    fn next_deadline(&self) -> Instant {
        let now = Instant::now();
        if self.stalled {
            return now + STALL_POLL;
        }
        let idle = now + IDLE_TICK;
        // A pending channel frame ends with a wake from `take_frame`, so no
        // shorter deadline is needed meanwhile.
        if self.inbox.frame_pending() {
            return idle;
        }
        if self.has_work(now)
            && let Some(at) = self.paced_until(now)
        {
            return at.min(idle);
        }
        // If `wants_frame` was blocked only by `paused`, `wake_on_resume` is
        // armed and `resume` will wake us immediately.
        if self.inbox.paused() {
            return idle;
        }
        self.map
            .as_ref()
            .and_then(Map::repaint_at)
            .map_or(idle, |at| at.min(idle))
    }

    /// Takes in what the map has done on its own since the last pass: the
    /// style loading, a flight landing, everything having settled.
    fn pump(&mut self) {
        let _s = crate::trace::span("render.pump");
        #[cfg(shared_frames)]
        if self.stalled
            && let Some(gpu) = &self.gpu
        {
            // The UI hands a frame back from a callback that runs when the
            // device is polled, and it polls only when it draws, which it may
            // be waiting on the map for. Polling here breaks that tie.
            crate::trace::count("render.stall_poll");
            let _s = crate::trace::span("render.stall_poll");
            let _ = gpu.device.poll(wgpu::PollType::Poll);
        }
        let Some(map) = &mut self.map else { return };
        {
            let _s = crate::trace::span("render.process_events");
            map.process_events();
        }
        for event in map.drain_events() {
            match event {
                MapEvent::StyleLoaded => self.status.style_loaded.store(true, Ordering::Relaxed),
                MapEvent::Idle if !self.dirty => self.status.idle.store(true, Ordering::Relaxed),
                MapEvent::LoadingFailed(error) => {
                    eprintln!("loading the style {} failed: {error:?}", self.style_url);
                }
                MapEvent::RenderError(error) => eprintln!("drawing the map failed: {error}"),
                _ => {}
            }
        }
        // Every camera command ends with one, the jumps included.
        let flying = self.flying;
        if map
            .drain_command_ends()
            .filter(|end| Some(end.command) == flying)
            .count()
            > 0
        {
            self.flying = None;
            // Take the camera the flight ended on before the next jump, which
            // would otherwise pin the map to the last position drawn mid-air.
            self.camera = MapCamera::reported(&map.camera());
            self.report_camera = true;
            self.dirty = true;
        }
    }

    /// Renders one frame, if there is one to render.
    fn render(&mut self) -> Option<Delivery> {
        let inbox = Arc::clone(&self.inbox);
        let _drawing = inbox.draw()?;
        let _render_span = crate::trace::span("render.total");
        {
            let _s = crate::trace::span("render.prepare");
            if !self.prepare() {
                return None;
            }
        }

        // Only on a change: a camera update is drawn, so sending one every
        // time would keep the map drawing forever.
        let forced = std::mem::take(&mut self.dirty);
        if forced {
            let _s = crate::trace::span("render.sync_camera");
            self.sync_camera();
        }
        let mode = if forced {
            DemandMode::Force
        } else {
            DemandMode::IfChanged
        };
        self.animating = false;
        let result = {
            let _s = crate::trace::span("render.mln_render");
            match self.map.as_mut()?.render(mode) {
                Ok(result) => result,
                Err(error) => {
                    eprintln!("rendering a frame failed: {error}");
                    return None;
                }
            }
        };
        match result.disposition {
            FrameDisposition::Rendered => {
                crate::trace::count("render.disposition.rendered");
            }
            FrameDisposition::TargetNotReady => {
                crate::trace::count("render.disposition.target_not_ready");
                // Every texture of the ring is on screen or waiting for the
                // GPU: try again once the UI hands one back.
                self.stalled = self.sharing();
                self.dirty = forced;
                return None;
            }
            FrameDisposition::Failed => {
                crate::trace::count("render.disposition.failed");
                eprintln!("the render target failed");
                return None;
            }
            FrameDisposition::NoUpdate => {
                crate::trace::count("render.disposition.no_update");
                return None;
            }
            FrameDisposition::Superseded => {
                crate::trace::count("render.disposition.superseded");
                return None;
            }
        }
        self.animating = result.needs_repaint;
        let frame = {
            let _s = crate::trace::span("render.take_rendered");
            self.take_rendered()?
        };

        // The camera this frame drew, so it matches the picture.
        let report = self.flying.is_some() || std::mem::take(&mut self.report_camera);
        let camera = result
            .view
            .as_ref()
            .filter(|_| report)
            .map(|view| MapCamera::reported(&view.camera));
        if let Some(camera) = camera {
            self.camera = camera;
        }
        Some(Delivery {
            frame,
            camera,
            flight: self.flight,
            rendered_at: crate::trace::now(),
        })
    }

    /// Makes the map if there is none and brings its render target up to date.
    /// Returns whether there is a map to render.
    fn prepare(&mut self) -> bool {
        if self.map.is_none() {
            let _s = crate::trace::span("render.create_map");
            if let Err(error) = self.create_map() {
                eprintln!("creating the map failed: {error}");
                self.map_retry.failed(Instant::now());
                return false;
            }
            self.map_retry.succeeded();
        }
        // First, as it takes the current size, and a ring of a device the
        // window has left is not worth resizing.
        #[cfg(shared_frames)]
        if self.share_due() {
            let _s = crate::trace::span("render.start_sharing");
            self.start_sharing();
        }
        if self.target_size != self.size {
            let _s = crate::trace::span("render.resize_target");
            self.resize_target();
        }
        self.map.is_some()
    }

    /// Whether to try rendering on the window's device: it is known, the map
    /// is not on it yet, and the last failure is long enough ago.
    fn share_due(&self) -> bool {
        #[cfg(shared_frames)]
        return self.gpu.as_ref().is_some_and(|gpu| {
            self.ring
                .as_ref()
                .is_none_or(|ring| ring.device != gpu.device)
        }) && self.share_retry.due(Instant::now());
        #[cfg(not(shared_frames))]
        false
    }

    /// Whether the map renders into a ring on the window's device.
    fn sharing(&self) -> bool {
        #[cfg(shared_frames)]
        return self.ring.is_some();
        #[cfg(not(shared_frames))]
        false
    }

    /// Takes the frame just drawn, as a texture or as pixels.
    fn take_rendered(&mut self) -> Option<Frame> {
        #[cfg(shared_frames)]
        if self.sharing() {
            let _s = crate::trace::span("render.acquire_shared");
            return self.acquire_shared().map(Frame::Shared);
        }

        let image = {
            let _s = crate::trace::span("render.read_pixels");
            match self.map.as_mut()?.read_pixels() {
                Ok(image) => image,
                Err(error) => {
                    eprintln!("reading the frame back failed: {error}");
                    return None;
                }
            }
        };
        let _s = crate::trace::span("render.read_pixels_copy");
        let (width, height) = (image.size.width, image.size.height);
        // Slint panics on a buffer that does not match its dimensions.
        let length = width as usize * height as usize * 4;
        let bytes = image.data.get(..length)?;
        Some(Frame::Pixels(Pixels::clone_from_slice(
            bytes, width, height,
        )))
    }

    /// Holds the frame just drawn into the ring for the UI, which hands it
    /// back by dropping it.
    #[cfg(shared_frames)]
    fn acquire_shared(&mut self) -> Option<SharedFrame> {
        let ring = self.ring.as_mut()?;
        let frame = match self.map.as_mut()?.acquire_frame() {
            Ok(frame) => frame?,
            Err(error) => {
                eprintln!("acquiring a frame failed: {error}");
                return None;
            }
        };
        let (id, slot) = (ring.id, frame.slot());
        let texture = ring.textures.get(slot)?.clone();
        ring.held[slot] = Some(frame);
        let inbox = Arc::clone(&self.inbox);
        Some(SharedFrame::new(texture, move || {
            inbox.send(Command::Release { ring: id, slot });
        }))
    }

    /// Hands a slot the UI has finished with back to the map. The UI only lets
    /// go once the GPU has finished sampling it, so the map can draw into it
    /// straight away.
    #[cfg(shared_frames)]
    fn release(&mut self, ring: u64, slot: usize) {
        let (Some(map), Some(current)) = (&mut self.map, &mut self.ring) else {
            return;
        };
        // A frame of a replaced ring: the map was done with it already.
        if current.id != ring {
            return;
        }
        let Some(frame) = current.held.get_mut(slot).and_then(Option::take) else {
            return;
        };
        let sync = ConsumerSync::of(GpuSync::of(SyncKind::CpuComplete));
        if let Err(error) = map.release_frame(frame, sync) {
            eprintln!("handing a frame back failed: {}", error.error);
        }
        if std::mem::take(&mut self.stalled) {
            self.mark_dirty();
        }
    }

    /// Moves the map onto the window's device, or has its frames read back until
    /// the next try if that fails.
    #[cfg(shared_frames)]
    fn start_sharing(&mut self) {
        match self.attach_ring() {
            Ok(()) => {
                if self.share_retry.at.is_some() {
                    eprintln!("rendering on the window's device again");
                }
                self.share_retry.succeeded();
                self.dirty = true;
            }
            Err(error) => {
                self.sharing_failed(&error);
                // The map keeps the target it had. That is a ring only if the
                // window has moved to another device since.
                if self.sharing() {
                    self.stop_sharing();
                }
            }
        }
    }

    /// Puts off the next try, and says so once for failures in a row.
    #[cfg(shared_frames)]
    fn sharing_failed(&mut self, error: &str) {
        if self.share_retry.at.is_none() {
            eprintln!(
                "rendering on the window's device failed: {error}; reading frames back until it works"
            );
        }
        self.share_retry.failed(Instant::now());
    }

    /// Has the map render into a ring of textures on the window's device. If
    /// that fails, it goes on rendering where it did.
    #[cfg(shared_frames)]
    fn attach_ring(&mut self) -> Result<(), String> {
        let (Some(map), Some(gpu)) = (&mut self.map, &self.gpu) else {
            return Ok(());
        };
        let (ring, borrowed) = Ring::new(gpu, self.size)?;
        let device = Device::webgpu(
            gpu.instance.clone(),
            gpu.device.clone(),
            gpu.queue.clone(),
            Ring::FORMAT,
        );
        map.set_target(MapTarget::Borrowed {
            size: MapSize::new(self.size.0, self.size.1),
            ring: borrowed,
            device,
            // Slint draws on the very queue the map submits to, so a frame is
            // drawn before the window samples it without waiting for the GPU.
            producer_sync_kinds: SyncKinds::of(&[SyncKind::QueueOrder]),
        })
        .map_err(|error| error.to_string())?;
        self.ring = Some(ring);
        self.target_size = self.size;
        self.stalled = false;
        Ok(())
    }

    /// Moves the map back to a device of its own, keeping its style.
    #[cfg(shared_frames)]
    fn stop_sharing(&mut self) {
        let Some(map) = &mut self.map else { return };
        let size = MapSize::new(self.size.0, self.size.1);
        if let Err(error) = map.set_target(MapTarget::Offscreen { size, device: None }) {
            eprintln!("reading frames back failed: {error}");
            self.drop_map();
            return;
        }
        self.ring = None;
        self.stalled = false;
        self.target_size = self.size;
        self.dirty = true;
    }

    /// Brings the render target to the current size, rather than making the map
    /// again: that keeps the renderer, the tiles and the loaded style.
    fn resize_target(&mut self) {
        #[cfg(shared_frames)]
        if self.sharing() {
            match self.resize_ring() {
                Ok(()) => self.target_size = self.size,
                Err(error) => {
                    self.sharing_failed(&error);
                    self.stop_sharing();
                }
            }
            return;
        }
        let Some(map) = &mut self.map else { return };
        let extent = LogicalExtent::new(MapSize::new(self.size.0, self.size.1), 1.0);
        match map.resize(extent) {
            Ok(()) => self.target_size = self.size,
            Err(error) => {
                eprintln!("resizing the render target failed: {error}");
                self.drop_map();
            }
        }
    }

    /// Replaces the ring by one of the current size.
    #[cfg(shared_frames)]
    fn resize_ring(&mut self) -> Result<(), String> {
        let _s = crate::trace::span("render.resize_ring");
        let (Some(map), Some(ring), Some(gpu)) = (&mut self.map, &mut self.ring, &self.gpu) else {
            return Ok(());
        };
        // A ring's textures have a fixed size, and the map takes new ones only
        // once none of the old is acquired. The UI's are given up: the map
        // never draws into a replaced texture again, and the window keeps its
        // own reference to the one on screen.
        for frame in ring.held.iter_mut().filter_map(Option::take) {
            if let Err(error) = map.discard_frame(frame) {
                eprintln!("giving up a frame failed: {}", error.error);
            }
        }
        let (replacement, borrowed) = Ring::new(gpu, self.size)?;
        let extent = LogicalExtent::new(MapSize::new(self.size.0, self.size.1), 1.0);
        map.set_ring(extent, borrowed)
            .map_err(|error| error.to_string())?;
        *ring = replacement;
        self.stalled = false;
        Ok(())
    }

    /// Starts a fly-to that is waiting, or otherwise puts the camera where the
    /// UI has it. The map drives its own camera while a flight is in the air.
    fn sync_camera(&mut self) {
        let Some(map) = &mut self.map else { return };
        if let Some((camera, duration)) = self.pending_fly.take() {
            self.flying = Some(map.update_camera(&CameraUpdate {
                mode: CameraUpdateMode::Fly,
                camera: camera.options(),
                animation: AnimationOptions {
                    duration,
                    ..Default::default()
                },
                ..Default::default()
            }));
        } else if self.flying.is_none() {
            map.update_camera(&CameraUpdate {
                mode: CameraUpdateMode::Jump,
                camera: self.camera.options(),
                ..Default::default()
            });
        }
    }

    /// Creates the map, starts loading its style and attaches a render target on
    /// a device of the map's own. `prepare` moves it to the window's.
    fn create_map(&mut self) -> Result<(), String> {
        if self.context.is_none() {
            let options = ContextOptions {
                cache_path: Some(cache_path()),
                ..Default::default()
            };
            self.context = Some(mln_rs::context(&options).map_err(|error| error.to_string())?);
        }
        let context = self.context.as_ref().expect("created above");

        let size = MapSize::new(self.size.0, self.size.1);
        let mut map = context
            .create_map(MapOptions {
                size,
                pixel_ratio: 1.0,
                ..Default::default()
            })
            .map_err(|error| error.to_string())?;
        let inbox = Arc::clone(&self.inbox);
        map.set_waker(Some(Arc::new(move || inbox.wake())));
        map.load_style_url(&self.style_url);
        map.set_target(MapTarget::Offscreen { size, device: None })
            .map_err(|error| error.to_string())?;
        self.map = Some(map);
        self.target_size = self.size;
        self.dirty = true;
        Ok(())
    }
}

/// Render thread body: take whatever has arrived, let the map catch up, then
/// render at most one frame per pass.
fn render_loop(mut engine: Engine, frames: &SyncSender<Delivery>, on_frame: &dyn Fn()) {
    let inbox = Arc::clone(&engine.inbox);
    loop {
        // Only park when there is nothing to draw.
        if !engine.wants_frame() {
            inbox.wait(engine.next_deadline());
        }
        let Some(commands) = inbox.take() else {
            break;
        };
        {
            let _s = crate::trace::span("render.apply");
            for command in commands {
                engine.apply(command);
            }
        }
        engine.pump();
        if !engine.wants_frame() {
            continue;
        }
        let Some(delivery) = engine.render() else {
            continue;
        };
        // Mark the channel busy *before* sending so a concurrent `take_frame`
        // on the UI thread cannot pop the frame and clear `frame_pending`
        // before we set it.
        inbox.mark_frame_sent();
        match frames.try_send(delivery) {
            Ok(()) => {
                crate::trace::count("render.delivery.sent");
                engine.last_sent = Some(Instant::now());
                on_frame();
            }
            Err(error) => {
                crate::trace::count("render.delivery.dropped_full");
                let (std::sync::mpsc::TrySendError::Full(dropped)
                | std::sync::mpsc::TrySendError::Disconnected(dropped)) = error;
                engine.report_camera |= dropped.camera.is_some();
                engine.dirty = true;
            }
        }
        // What the frame settled, such as the map going idle.
        engine.pump();
    }
}

fn cache_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("maplibre_database.sqlite")
}

fn safe_size(size: Size) -> (u32, u32) {
    ((size.width as u32).max(1), (size.height as u32).max(1))
}

fn clamp_zoom(zoom: f64) -> f64 {
    zoom.clamp(MIN_ZOOM, MAX_ZOOM)
}

fn clamp_pitch(pitch: f64) -> f64 {
    pitch.clamp(MIN_PITCH, MAX_PITCH)
}

fn clamp_lat(lat: f64) -> f64 {
    lat.clamp(-MAX_ABS_LAT, MAX_ABS_LAT)
}

fn normalize_lon(lon: f64) -> f64 {
    let wrapped = (lon + 180.0).rem_euclid(360.0) - 180.0;
    if wrapped == -180.0 { 180.0 } else { wrapped }
}

fn normalize_bearing(bearing: f64) -> f64 {
    bearing.rem_euclid(360.0)
}

fn degrees_per_pixel(zoom: f64, lat: f64) -> (f64, f64) {
    // mln-rs's world is 512 pixels wide at zoom 0.
    let scale = 512.0 * 2.0_f64.powf(zoom);
    let lon_per_px = 360.0 / scale;
    let lat_per_px = lon_per_px * lat.to_radians().cos().abs().max(0.1);
    (lon_per_px, lat_per_px)
}

#[cfg(test)]
mod tests;
