use super::*;

fn controller_at(camera: MapCamera) -> CameraController {
    CameraController {
        camera,
        drag_from: None,
    }
}

#[test]
fn normalize_longitude_wraps_to_expected_range() {
    assert_eq!(normalize_lon(190.0), -170.0);
    assert_eq!(normalize_lon(-190.0), 170.0);
}

#[test]
fn normalize_bearing_wraps_positively() {
    assert_eq!(normalize_bearing(450.0), 90.0);
    assert_eq!(normalize_bearing(-90.0), 270.0);
}

#[test]
fn drag_changes_camera_state_in_expected_direction() {
    let mut controller = controller_at(MapCamera::default());
    controller.drag_from = Some((100.0, 100.0));
    assert!(controller.mouse_moved(110.0, 90.0));
    assert!(controller.camera.lon < 0.0);
    assert!(controller.camera.lat < 0.0);
}

#[test]
fn drag_follows_the_bearing() {
    // Facing east, dragging down brings the ground ahead closer: go east.
    let mut controller = controller_at(MapCamera {
        bearing: 90.0,
        ..MapCamera::default()
    });
    controller.drag_from = Some((100.0, 100.0));
    assert!(controller.mouse_moved(100.0, 110.0));
    assert!(controller.camera.lon > 0.0);
    assert!(controller.camera.lat.abs() < 1e-9);
}

#[test]
fn moving_without_a_press_is_ignored() {
    let mut controller = controller_at(MapCamera::default());
    assert!(!controller.mouse_moved(10.0, 10.0));
    assert!(!controller.mouse_moved(20.0, 20.0));
    assert_eq!(controller.camera, MapCamera::default());
}

#[test]
fn wheel_zoom_is_clamped() {
    let mut controller = controller_at(MapCamera {
        zoom: MAX_ZOOM,
        ..MapCamera::default()
    });
    controller.wheel_zoomed(-120.0);
    assert_eq!(controller.camera.zoom, MAX_ZOOM);
    controller.camera.zoom = MIN_ZOOM;
    controller.wheel_zoomed(120.0);
    assert_eq!(controller.camera.zoom, MIN_ZOOM);
}

/// The tests below drive the real engine, so they need a graphics device. They
/// read their style from disk and need no network.
fn renderer_tests_enabled() -> bool {
    let enabled = std::env::var_os("MAPLIBRE_NATIVE_SLINT_RUN_RENDERER_TESTS")
        .is_some_and(|value| value == "1");
    if !enabled {
        eprintln!("skipping renderer test: opt-in env not set");
    }
    enabled
}

/// Writes a style that is one flat colour, and returns its URL.
fn flat_style(name: &str, color: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "maplibre-native-slint-{}-{name}.json",
        std::process::id()
    ));
    let style = format!(
        r#"{{"version":8,"sources":{{}},"layers":[{{"id":"background","type":"background","paint":{{"background-color":"{color}"}}}}]}}"#
    );
    std::fs::write(&path, style).expect("writing the test style");
    format!("file://{}", path.display())
}

fn start(size: (u32, u32), style_url: String) -> MapLibre {
    let size = Size {
        width: size.0 as f32,
        height: size.1 as f32,
    };
    MapLibre::new(size, style_url, MapCamera::default(), false, || {})
}

/// Plays the UI's timer until `done` says so, and returns the last frame seen.
fn run_until(
    map: &mut MapLibre,
    what: &str,
    mut done: impl FnMut(&MapLibre, Option<&Pixels>) -> bool,
) -> Pixels {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = None;
    while Instant::now() < deadline {
        if let Some(Frame::Pixels(pixels)) = map.take_frame() {
            last = Some(pixels);
        }
        if done(map, last.as_ref()) {
            return last.expect("a frame was drawn");
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    panic!("timed out waiting for {what}");
}

fn is_flat(pixels: &Pixels, rgb: [u8; 3]) -> bool {
    let bytes = pixels.as_bytes();
    bytes.len() == (pixels.width() * pixels.height() * 4) as usize
        && bytes.chunks_exact(4).all(|px| px[..3] == rgb)
}

#[test]
fn styles_are_drawn_and_switched_and_the_map_settles() {
    if !renderer_tests_enabled() {
        return;
    }
    let mut map = start((64, 48), flat_style("red", "#ff0000"));
    run_until(&mut map, "the red style to settle", |map, frame| {
        map.style_loaded()
            && map.map_idle()
            && frame.is_some_and(|frame| is_flat(frame, [255, 0, 0]))
    });

    map.load_style(&flat_style("blue", "#0000ff"));
    run_until(&mut map, "the blue style to settle", |map, frame| {
        map.map_idle() && frame.is_some_and(|frame| is_flat(frame, [0, 0, 255]))
    });
}

#[test]
fn a_resize_reaches_the_frames() {
    if !renderer_tests_enabled() {
        return;
    }
    let mut map = start((64, 48), flat_style("green", "#00ff00"));
    run_until(&mut map, "the first size", |_, frame| frame.is_some());
    map.resize(Size {
        width: 120.0,
        height: 80.0,
    });
    run_until(&mut map, "the new size", |_, frame| {
        frame.is_some_and(|frame| {
            (frame.width(), frame.height()) == (120, 80) && is_flat(frame, [0, 255, 0])
        })
    });
}

#[test]
fn a_fly_to_passes_through_and_lands() {
    if !renderer_tests_enabled() {
        return;
    }
    let mut map = start((64, 48), flat_style("fly", "#ffffff"));
    run_until(&mut map, "the map to settle", |map, _| map.map_idle());

    let mut midway = false;
    map.fly_to(35.0, 139.0, 5.0);
    run_until(&mut map, "the flight to land", |map, _| {
        let camera = map.camera();
        midway |= camera.lon > 1.0 && camera.lon < 138.0;
        (camera.lon - 139.0).abs() < 1e-6
            && (camera.lat - 35.0).abs() < 1e-6
            && (camera.zoom - 5.0).abs() < 1e-6
    });
    assert!(midway, "the camera jumped rather than flying");
}

#[test]
fn moving_the_camera_cancels_a_fly_to() {
    if !renderer_tests_enabled() {
        return;
    }
    let mut map = start((64, 48), flat_style("cancel", "#ffffff"));
    run_until(&mut map, "the map to settle", |map, _| map.map_idle());

    map.fly_to(35.0, 139.0, 5.0);
    run_until(&mut map, "the flight to take off", |map, _| {
        map.camera().lon > 1.0
    });
    map.set_bearing(90.0);
    let taken_back = map.camera();
    run_until(&mut map, "the map to settle again", |map, _| map.map_idle());
    assert_eq!(map.camera(), taken_back);
}

#[test]
fn a_retry_waits_longer_after_each_failure_and_starts_over_on_success() {
    let start = Instant::now();
    let mut retry = Retry::default();
    assert!(retry.due(start));

    let mut waits = Vec::new();
    let mut now = start;
    for _ in 0..6 {
        retry.failed(now);
        assert!(!retry.due(now));
        let next = retry.at.expect("a failure sets the next try");
        waits.push((next - now).as_secs());
        now = next;
        assert!(retry.due(now));
    }
    assert_eq!(waits, [1, 2, 4, 8, 10, 10]);

    retry.succeeded();
    assert!(retry.due(start));
    retry.failed(start);
    assert_eq!(retry.at, Some(start + Retry::FIRST));
}

#[test]
fn pending_frame_and_pacing_hold_back_extra_renders() {
    let mut engine = engine((64, 48), "file:///unused.json".to_owned());
    assert!(engine.wants_frame());

    // A frame sitting in the channel stops the render thread from drawing
    // another until the UI takes it.
    engine.inbox.mark_frame_sent();
    assert!(!engine.wants_frame());
    engine.inbox.frame_taken();
    assert!(engine.wants_frame());

    // Immediately after sending a frame, pacing holds back the next frame
    // until `FRAME_INTERVAL` has elapsed.
    let now = Instant::now();
    engine.last_sent = Some(now);
    assert!(engine.paced_until(now).is_some());
    assert!(engine.paced_until(now + FRAME_INTERVAL).is_none());
}

#[cfg(shared_frames)]
#[test]
fn resume_wakes_only_when_render_hit_pause() {
    let inbox = Inbox::default();
    // Pausing and resuming while the render thread never checked `paused`
    // does not set `woken`.
    inbox.pause();
    inbox.resume();
    assert!(!lock(&inbox.state).woken);

    // Once the render thread checks `is_paused_for_render`, `resume` wakes it.
    inbox.pause();
    assert!(inbox.is_paused_for_render());
    inbox.resume();
    assert!(lock(&inbox.state).woken);
}

/// Runs the engine as the render thread does, with no command arriving, until
/// it draws a frame that `wanted` accepts.
fn run_engine_until(engine: &mut Engine, what: &str, wanted: impl Fn(&Frame) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        engine.pump();
        if engine.wants_frame()
            && let Some(delivery) = engine.render()
            && wanted(&delivery.frame)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    panic!("timed out waiting for {what}");
}

fn engine(size: (u32, u32), style_url: String) -> Engine {
    Engine::new(
        size,
        style_url,
        MapCamera::default(),
        Arc::default(),
        Arc::default(),
    )
}

#[test]
fn a_map_that_cannot_be_made_is_tried_again_after_a_pause() {
    if !renderer_tests_enabled() {
        return;
    }
    let mut engine = engine((64, 48), flat_style("lost", "#ffffff"));
    engine.apply(Command::FlyTo {
        camera: MapCamera {
            lat: 35.0,
            lon: 139.0,
            zoom: 5.0,
            ..MapCamera::default()
        },
        duration: Some(Duration::from_secs(60)),
        id: 1,
    });
    run_engine_until(&mut engine, "the flight to take off", |_| true);
    while !engine.animating {
        run_engine_until(&mut engine, "the flight to take off", |_| true);
    }

    // No target can have this size: resizing to it loses the map, and making
    // another fails too.
    engine.apply(Command::Resize((0, 48)));
    assert!(engine.render().is_none());
    assert!(engine.map.is_none());
    assert!(engine.wants_frame());
    assert!(engine.render().is_none());
    assert!(engine.map.is_none());
    assert!(!engine.wants_frame(), "it would try again without a pause");

    // What stood in the way goes, without a command to say so.
    engine.size = (64, 48);
    run_engine_until(&mut engine, "the map to come back", |_| true);
}

/// A device whose textures are at most `max_size` pixels a side.
#[cfg(shared_frames)]
fn gpu_limited_to(max_size: u32) -> Gpu {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    // As `window::select_renderer` asks for.
    descriptor.backends = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    };
    let instance = wgpu::Instance::new(descriptor);
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("finding an adapter");
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_limits: wgpu::Limits {
            max_texture_dimension_2d: max_size,
            ..wgpu::Limits::default()
        },
        ..Default::default()
    }))
    .expect("creating a device");
    Gpu {
        instance,
        device,
        queue,
    }
}

#[cfg(shared_frames)]
#[test]
fn a_map_that_cannot_share_is_read_back_until_it_can() {
    if !renderer_tests_enabled() {
        return;
    }
    // Too wide for the shared device, but not for the map's own.
    let mut engine = engine((4096, 16), flat_style("unshared", "#ff0000"));
    engine.share = true;
    engine.apply(Command::Gpu(gpu_limited_to(2048)));
    run_engine_until(
        &mut engine,
        "a frame read back",
        |frame| matches!(frame, Frame::Pixels(pixels) if (pixels.width(), pixels.height()) == (4096, 16)),
    );

    // The map is kept meanwhile, so its style does not load again.
    assert!(engine.map.is_some());

    engine.apply(Command::Resize((64, 48)));
    run_engine_until(&mut engine, "a shared frame", |frame| {
        matches!(frame, Frame::Shared(_))
    });
}

#[cfg(shared_frames)]
#[test]
fn a_ring_that_cannot_be_resized_is_read_back_until_it_can() {
    if !renderer_tests_enabled() {
        return;
    }
    let mut engine = engine((64, 48), flat_style("outgrown", "#ff0000"));
    engine.share = true;
    engine.apply(Command::Gpu(gpu_limited_to(2048)));
    run_engine_until(&mut engine, "a shared frame", |frame| {
        matches!(frame, Frame::Shared(_))
    });

    engine.apply(Command::Resize((4096, 16)));
    run_engine_until(&mut engine, "a frame read back", |frame| {
        matches!(frame, Frame::Pixels(_))
    });

    engine.apply(Command::Resize((64, 48)));
    run_engine_until(&mut engine, "sharing to come back", |frame| {
        matches!(frame, Frame::Shared(_))
    });
}
