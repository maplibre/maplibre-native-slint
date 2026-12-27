//! Frames handed to Slint as textures instead of being read back.
//!
//! Slint's FemtoVG draws the window through wgpu, and mln-rs renders through
//! wgpu as well, so the map is handed the window's own device: it renders
//! into a ring of textures made on that device, and each frame goes to
//! `slint::Image` as the `wgpu::Texture` it already is. A frame then costs the
//! UI thread nothing: no readback, no copy into a pixel buffer, no upload, and
//! no second device to import it into.
//!
//! Each frame stays acquired from the map while the UI shows it, so the map
//! never draws into a texture that is on screen. The UI hands it back only
//! once the GPU has finished every draw that sampled it; see [`Bridge`].

use std::cell::RefCell;
use std::rc::Rc;

use slint::wgpu_30::wgpu;

/// Textures in a ring. One is drawn into, one is on screen, one or two wait
/// for the GPU to finish sampling them, and one may sit in the frame channel.
pub const RING_DEPTH: usize = 5;

/// The window's device, for the map to render on.
#[derive(Clone)]
pub struct Gpu {
    pub instance: wgpu::Instance,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}

/// A frame drawn into a slot of the ring, which the map leaves alone until
/// this is dropped.
pub struct SharedFrame {
    texture: wgpu::Texture,
    /// Hands the slot back to the map.
    release: Option<Box<dyn FnOnce() + Send>>,
    acquired_at: Option<std::time::Instant>,
}

impl SharedFrame {
    pub fn new(texture: wgpu::Texture, release: impl FnOnce() + Send + 'static) -> Self {
        Self {
            texture,
            release: Some(Box::new(release)),
            acquired_at: crate::trace::now(),
        }
    }
}

impl Drop for SharedFrame {
    /// Hands the slot back. A frame is only dropped once nothing the GPU still
    /// has to do reads it.
    fn drop(&mut self) {
        crate::trace::record_since("e2e.shared_frame_hold", self.acquired_at.take());
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// The window's queue, once Slint has set it up with wgpu.
struct Consumer {
    device: wgpu::Device,
    queue: wgpu::Queue,
}

/// The UI side: hands the window's device to the map, and keeps every frame
/// acquired until the GPU has finished the draws that sampled it.
#[derive(Default)]
pub struct Bridge {
    consumer: Option<Consumer>,
    /// The frame Slint is showing.
    shown: Option<SharedFrame>,
    /// Frames taken off screen since the last draw. A draw already submitted
    /// may still be sampling them.
    retiring: Vec<SharedFrame>,
}

impl Bridge {
    /// Installs the rendering notifier through which the bridge learns the
    /// window's device, which goes to `on_gpu`, and when each draw has been
    /// submitted, which `on_drawn` hears of too.
    pub fn attach(
        bridge: &Rc<RefCell<Self>>,
        window: &slint::Window,
        on_gpu: impl Fn(Gpu) + 'static,
        on_drawn: impl Fn() + 'static,
    ) {
        let bridge = Rc::downgrade(bridge);
        let result = window.set_rendering_notifier(move |state, api| {
            let Some(bridge) = bridge.upgrade() else {
                return;
            };
            let drawn = matches!(state, slint::RenderingState::AfterRendering);
            if let Some(gpu) = bridge.borrow_mut().notify(state, api) {
                on_gpu(gpu);
            }
            if drawn {
                on_drawn();
            }
        });
        if let Err(error) = result {
            eprintln!("watching the window's rendering failed: {error:?}");
        }
    }

    /// Returns the window's device when Slint has just set it up.
    fn notify(&mut self, state: slint::RenderingState, api: &slint::GraphicsAPI) -> Option<Gpu> {
        match state {
            slint::RenderingState::RenderingSetup => {
                if let slint::GraphicsAPI::WGPU30 {
                    instance,
                    device,
                    queue,
                    ..
                } = api
                {
                    self.consumer = Some(Consumer {
                        device: device.clone(),
                        queue: queue.clone(),
                    });
                    return Some(Gpu {
                        instance: instance.clone(),
                        device: device.clone(),
                        queue: queue.clone(),
                    });
                }
            }
            slint::RenderingState::AfterRendering => {
                crate::trace::count("ui.after_rendering");
                let _s = crate::trace::span("ui.retire");
                self.retire();
            }
            slint::RenderingState::RenderingTeardown => {
                self.retire();
                self.consumer = None;
            }
            _ => {}
        }
        None
    }

    /// Hands back the frames taken off screen once the GPU work submitted so
    /// far has finished.
    ///
    /// This runs at the end of a draw, so it covers every draw before this one
    /// at least, whether or not the renderer has submitted this one yet. Only
    /// those can have sampled a frame that left the screen before this one
    /// began.
    fn retire(&mut self) {
        if self.retiring.is_empty() {
            return;
        }
        let frames = std::mem::take(&mut self.retiring);
        crate::trace::count_by("ui.retire.frames", frames.len() as u64);
        match &self.consumer {
            Some(consumer) => {
                consumer.queue.on_submitted_work_done(move || drop(frames));
                let _s = crate::trace::span("ui.retire.device_poll");
                let _ = consumer.device.poll(wgpu::PollType::Poll);
            }
            // No device, so nothing can be sampling them.
            None => drop(frames),
        }
    }

    /// Hands back every frame, for when the map is shutting down.
    pub fn let_go_of_all(&mut self) {
        self.shown = None;
        self.retiring.clear();
    }

    /// Puts a frame on screen, returning the image to show.
    pub fn show(&mut self, frame: SharedFrame) -> Option<slint::Image> {
        let _s = crate::trace::span("ui.show_shared");
        self.consumer.as_ref()?;
        let image = match slint::Image::try_from(frame.texture.clone()) {
            Ok(image) => image,
            Err(error) => {
                eprintln!("wrapping a map frame failed: {error:?}");
                return None;
            }
        };
        if let Some(previous) = self.shown.replace(frame) {
            self.retiring.push(previous);
        }
        Some(image)
    }
}
