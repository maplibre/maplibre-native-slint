//! What the window is drawn with, and how the map stays out of its way.

/// Draws the window with FemtoVG through wgpu, so the map can render on the same
/// device and its frames can be shown as textures. `MAPLIBRE_READBACK=1` keeps
/// that but reads frames back, to compare; `SLINT_BACKEND` overrides the lot.
/// Where no GPU is fit for sharing, FemtoVG draws through OpenGL instead and
/// frames are read back as well.
///
/// Returns whether the map should share its frames with the window rather than
/// have them read back.
#[cfg(shared_frames)]
pub fn select_renderer() -> Result<bool, slint::PlatformError> {
    use slint::wgpu_30::{WGPUConfiguration, WGPUSettings, wgpu};

    if std::env::var_os("SLINT_BACKEND").is_some() {
        return Ok(false);
    }
    let renderer = |name: &str| slint::BackendSelector::new().renderer_name(name.to_owned());
    if std::env::var_os("MAPLIBRE_READBACK").is_some() {
        renderer("femtovg-wgpu").select()?;
        return Ok(false);
    }

    let mut settings = WGPUSettings::default();
    settings.backends = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    };
    // Slint asks for WebGL2's limits by default, which allow no storage buffers
    // in a vertex shader. The map's shaders use them, so ask for WebGPU's own
    // defaults, which is what mln-rs asks for when it makes a device itself.
    settings.device_required_limits = wgpu::Limits::default();
    let shared = renderer("femtovg-wgpu")
        .require_wgpu_30(WGPUConfiguration::Automatic(settings))
        .with_winit_custom_application_handler(LoopWatcher)
        .select();
    match shared {
        Ok(()) => Ok(true),
        // Such as a Linux machine without a Vulkan driver for its GPU. Slint
        // has not settled on a backend yet, so another can still be selected.
        // Left to itself it would skip OpenGL and draw in software.
        Err(error) => {
            eprintln!("cannot share frames with the window: {error}; reading frames back");
            renderer("femtovg").select()?;
            Ok(false)
        }
    }
}

#[cfg(not(shared_frames))]
pub fn select_renderer() -> Result<bool, slint::PlatformError> {
    Ok(false)
}

/// What keeps the map off the window's device while Slint may reconfigure the
/// window's surface.
#[cfg(shared_frames)]
struct Gate {
    pause: Box<dyn Fn()>,
    resume: Box<dyn Fn()>,
}

#[cfg(shared_frames)]
thread_local! {
    /// The backend is selected, and takes its handler, before there is a map to
    /// pause, so `LoopWatcher` finds the map's gate here.
    static GATE: std::cell::OnceCell<Gate> = const { std::cell::OnceCell::new() };
}

/// Pauses the map while the event loop is awake, and lets it go on once the
/// loop is about to sleep.
#[cfg(shared_frames)]
struct LoopWatcher;

#[cfg(shared_frames)]
impl slint::winit_030::CustomApplicationHandler for LoopWatcher {
    fn new_events(
        &mut self,
        _event_loop: &slint::winit_030::winit::event_loop::ActiveEventLoop,
        _cause: slint::winit_030::winit::event::StartCause,
    ) -> slint::winit_030::EventResult {
        crate::trace::count("ui.loop.new_events");
        let _s = crate::trace::span("ui.loop.pause_new_events");
        GATE.with(|gate| {
            if let Some(gate) = gate.get() {
                (gate.pause)();
            }
        });
        slint::winit_030::EventResult::Propagate
    }

    fn about_to_wait(
        &mut self,
        _event_loop: &slint::winit_030::winit::event_loop::ActiveEventLoop,
    ) -> slint::winit_030::EventResult {
        crate::trace::count("ui.loop.about_to_wait");
        GATE.with(|gate| {
            if let Some(gate) = gate.get() {
                (gate.resume)();
            }
        });
        slint::winit_030::EventResult::Propagate
    }
}

/// Calls `pause` whenever Slint may be about to reconfigure the window's
/// surface, and `resume` once it no longer is. wgpu waits for the device to go
/// idle before it reconfigures, and fails, which panics in Slint, if another
/// thread submits work meanwhile.
///
/// Slint reconfigures in three places:
///
/// - On a resize event.
/// - While drawing, when the surface turns out to be out of date. On X11 the
///   window has its new size before the event for it arrives.
/// - From a timer, when it resizes the window itself, such as to fit a minimum
///   size that changed. On Wayland it does not wait for an event to do so.
///
/// No window event announces the last, so `LoopWatcher` pauses for as long as
/// the event loop is awake. The map may resume before that, once Slint has
/// drawn the window, so this pauses again for every resize and draw.
///
/// Slint keeps a single winit event filter per window, and this takes it.
#[cfg(shared_frames)]
pub fn before_reconfigure(
    window: &slint::Window,
    pause: impl Fn() + Clone + 'static,
    resume: impl Fn() + 'static,
) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

    let gate = Gate {
        pause: Box::new(pause.clone()),
        resume: Box::new(resume),
    };
    let first = GATE.with(|slot| slot.set(gate).is_ok());
    debug_assert!(first, "only one map can share the window's device");

    window.on_winit_window_event(move |_window, event| {
        if matches!(
            event,
            WindowEvent::Resized(_)
                | WindowEvent::ScaleFactorChanged { .. }
                | WindowEvent::RedrawRequested
        ) {
            crate::trace::count("ui.event.pause_reconfigure");
            let _s = crate::trace::span("ui.event.pause");
            pause();
        }
        EventResult::Propagate
    });
}
