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

/// Calls `pause` whenever Slint may be about to reconfigure the window's
/// surface. wgpu waits for the device to go idle before it does that, and
/// fails, which panics in Slint, if another thread submits work meanwhile.
///
/// Resize events alone are not enough. Slint also reconfigures while drawing,
/// when the surface turns out to be out of date, and on X11 the window has its
/// new size before the event for it arrives. So this pauses for every draw.
///
/// Slint keeps a single winit event filter per window, and this takes it.
#[cfg(shared_frames)]
pub fn before_reconfigure(window: &slint::Window, pause: impl Fn() + 'static) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};

    window.on_winit_window_event(move |_window, event| {
        if matches!(
            event,
            WindowEvent::Resized(_)
                | WindowEvent::ScaleFactorChanged { .. }
                | WindowEvent::RedrawRequested
        ) {
            pause();
        }
        EventResult::Propagate
    });
}
