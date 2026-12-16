// Integration tests for mln-rs as this crate builds it: its wgpu backend, with
// no window and no Slint involved. The tests of the map's own thread are next
// to the code, in `src/maplibre/headless/tests.rs`.

use mln_rs::mln_engine::camera::{CameraOptions, CameraUpdate};
use mln_rs::mln_style::geo::LatLng;
use mln_rs::mln_style::size::Size;
use mln_rs::{ContextOptions, DemandMode, FrameDisposition, LogicalExtent, MapOptions, MapTarget};

const STYLE: &str = r##"{
    "version": 8,
    "sources": {},
    "layers": [
        {"id": "background", "type": "background", "paint": {"background-color": "#ff0000"}}
    ]
}"##;

fn skip_renderer_tests() -> bool {
    let enabled = std::env::var_os("MAPLIBRE_NATIVE_SLINT_RUN_RENDERER_TESTS")
        .is_some_and(|value| value == "1");
    if !enabled {
        eprintln!("skipping renderer integration test: opt-in env not set");
    }
    !enabled
}

fn assert_red(map: &mut mln_rs::Map, size: Size) {
    let result = map.render(DemandMode::Force).expect("rendering");
    assert_eq!(result.disposition, FrameDisposition::Rendered);
    let image = map.read_pixels().expect("reading the frame back");
    assert_eq!(
        (image.size.width, image.size.height),
        (size.width, size.height)
    );
    assert!(
        image
            .data
            .chunks_exact(4)
            .all(|px| px == [255, 0, 0, 255].as_slice()),
        "the background is not the style's colour"
    );
}

#[test]
fn test_offscreen_map_draws_its_style_at_every_size() {
    if skip_renderer_tests() {
        return;
    }
    let context = mln_rs::context(&ContextOptions::default()).expect("creating a context");
    let size = Size::new(256, 256);
    let mut map = context
        .create_map(MapOptions {
            size,
            pixel_ratio: 1.0,
            ..Default::default()
        })
        .expect("creating a map");
    map.load_style_json(STYLE);
    map.set_target(MapTarget::Offscreen { size, device: None })
        .expect("attaching the render target");
    map.update_camera(&CameraUpdate {
        camera: CameraOptions {
            center: LatLng::new(35.0, 139.0).ok(),
            zoom: Some(4.0),
            ..Default::default()
        },
        ..Default::default()
    });
    map.process_events();
    assert_red(&mut map, size);

    for (width, height) in [(512, 512), (1024, 768)] {
        let size = Size::new(width, height);
        map.resize(LogicalExtent::new(size, 1.0)).expect("resizing");
        assert_red(&mut map, size);
    }
}
