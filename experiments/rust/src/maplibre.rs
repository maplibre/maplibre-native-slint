use std::cell::RefCell;
use std::rc::Rc;

use slint::ComponentHandle;

use crate::MMapAdapter;
use crate::MapWindow;

mod headless;
#[cfg(shared_frames)]
mod shared;
use headless::{Frame, MapCamera, MapLibre};

pub fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The style URL `MAPLIBRE_STYLE_URL` asks for.
pub fn style_url_override() -> Option<String> {
    env_value("MAPLIBRE_STYLE_URL")
}

/// The camera `MMapView` was declared with, overridable via `MAPLIBRE_LAT` /
/// `MAPLIBRE_LON` / `MAPLIBRE_ZOOM`.
fn initial_camera(adapter: &MMapAdapter) -> MapCamera {
    let number = |name, declared: f32| {
        env_value(name)
            .and_then(|value| value.parse().ok())
            .unwrap_or(f64::from(declared))
    };
    MapCamera {
        lat: number("MAPLIBRE_LAT", adapter.get_initial_lat()),
        lon: number("MAPLIBRE_LON", adapter.get_initial_lon()),
        zoom: number("MAPLIBRE_ZOOM", adapter.get_initial_zoom()),
        bearing: f64::from(adapter.get_initial_bearing()),
        pitch: f64::from(adapter.get_initial_pitch()),
    }
    .clamped()
}

/// Starts the map with what `MMapView` published in the adapter's `initial-*`
/// properties. `share` hands its frames to the window as textures rather than
/// reading them back; see `shared`.
pub fn create_map(ui: &MapWindow, share: bool) -> Rc<RefCell<MapLibre>> {
    let adapter = ui.global::<MMapAdapter>();
    let style_url = style_url_override().unwrap_or_else(|| adapter.get_initial_style_url().into());
    let map = MapLibre::new(
        ui.get_map_size(),
        style_url,
        initial_camera(&adapter),
        share,
        {
            // A finished frame runs the tick at once, so the frame rate is not
            // held to the 16 ms timer in `MMapView`.
            let ui = ui.as_weak();
            move || {
                let _ = ui.upgrade_in_event_loop(|ui| ui.global::<MMapAdapter>().invoke_tick());
            }
        },
    );
    #[cfg(shared_frames)]
    if share {
        map.attach_window(ui.window());
        crate::window::before_reconfigure(
            ui.window(),
            map.pause_for_window(),
            map.resume_after_window(),
        );
    }
    Rc::new(RefCell::new(map))
}

/// Publishes the newest frame, the camera and the map's state to the UI.
fn push_state(ui: &MapWindow, map: &mut MapLibre) {
    let _span = crate::trace::span("ui.push_state");
    crate::trace::count("ui.tick.total");
    let adapter = ui.global::<MMapAdapter>();
    let frame = {
        let _s = crate::trace::span("ui.take_frame");
        map.take_frame()
    };
    if let Some(frame) = frame {
        crate::trace::count("ui.tick.with_frame");
        let image = {
            let _s = crate::trace::span("ui.frame_image");
            frame_image(map, frame)
        };
        if let Some(image) = image {
            let _s = crate::trace::span("ui.set_frame");
            adapter.set_frame(image);
        }
    } else {
        crate::trace::count("ui.tick.empty");
    }

    let _s = crate::trace::span("ui.set_props");
    let camera = map.camera();
    adapter.set_current_lat(camera.lat as f32);
    adapter.set_current_lon(camera.lon as f32);
    adapter.set_current_zoom(camera.zoom as f32);
    adapter.set_current_bearing(camera.bearing as f32);
    adapter.set_current_pitch(camera.pitch as f32);
    adapter.set_style_loaded(map.style_loaded());
    adapter.set_map_idle(map.map_idle());
}

#[cfg_attr(not(shared_frames), allow(unused_variables))]
fn frame_image(map: &mut MapLibre, frame: Frame) -> Option<slint::Image> {
    match frame {
        Frame::Pixels(image) => {
            let _s = crate::trace::span("ui.pixel_buffer_clone");
            Some(slint::Image::from_rgba8_premultiplied(
                slint::SharedPixelBuffer::clone_from_slice(&image.rgba, image.width, image.height),
            ))
        }
        // Already on the GPU the window draws with.
        #[cfg(shared_frames)]
        Frame::Shared(shared) => map.show_shared(shared),
    }
}

/// Initialize UI callbacks and map interactions
pub fn init(ui: &MapWindow, map: &Rc<RefCell<MapLibre>>) {
    let ui_handle = ui.as_weak();

    ui.on_map_size_changed({
        let map = Rc::downgrade(map);
        let ui_handle = ui_handle.clone();
        move || {
            if let (Some(map), Some(ui)) = (map.upgrade(), ui_handle.upgrade()) {
                map.borrow_mut().resize(ui.get_map_size());
            }
        }
    });

    ui.global::<MMapAdapter>().on_tick({
        let map = Rc::downgrade(map);
        let ui_handle = ui_handle.clone();
        move || {
            if let (Some(map), Some(ui)) = (map.upgrade(), ui_handle.upgrade()) {
                push_state(&ui, &mut map.borrow_mut());
            }
        }
    });

    ui.global::<MMapAdapter>().on_mouse_pressed({
        let map = Rc::downgrade(map);
        move |x: f32, y: f32| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().mouse_pressed(x, y);
            }
        }
    });

    ui.global::<MMapAdapter>().on_mouse_released({
        let map = Rc::downgrade(map);
        move |_x: f32, _y: f32| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().mouse_released();
            }
        }
    });

    ui.global::<MMapAdapter>().on_mouse_moved({
        let map = Rc::downgrade(map);
        move |x: f32, y: f32| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().mouse_moved(x, y);
            }
        }
    });

    ui.global::<MMapAdapter>().on_double_clicked({
        let map = Rc::downgrade(map);
        move |_x: f32, _y: f32, shift: bool| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().double_clicked(shift);
            }
        }
    });

    ui.global::<MMapAdapter>().on_wheel_zoomed({
        let map = Rc::downgrade(map);
        move |_x: f32, _y: f32, delta: f32| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().wheel_zoomed(delta);
            }
        }
    });

    ui.global::<MMapAdapter>().on_request_style_change({
        let map = Rc::downgrade(map);
        move |style_url: slint::SharedString| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().load_style(&style_url);
            }
        }
    });

    ui.global::<MMapAdapter>().on_request_fly_to({
        let map = Rc::downgrade(map);
        move |lat: f32, lon: f32, zoom: f32| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut()
                    .fly_to(f64::from(lat), f64::from(lon), f64::from(zoom));
            }
        }
    });

    ui.global::<MMapAdapter>().on_request_zoom_change({
        let map = Rc::downgrade(map);
        move |zoom: f32| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().set_zoom(f64::from(zoom));
            }
        }
    });

    ui.global::<MMapAdapter>().on_request_pitch_change({
        let map = Rc::downgrade(map);
        move |pitch: f32| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().set_pitch(f64::from(pitch));
            }
        }
    });

    ui.global::<MMapAdapter>().on_request_bearing_change({
        let map = Rc::downgrade(map);
        move |bearing: f32| {
            if let Some(map) = map.upgrade() {
                map.borrow_mut().set_bearing(f64::from(bearing));
            }
        }
    });
}
