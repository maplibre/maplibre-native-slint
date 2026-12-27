// Tests of how `MMapView` shows a frame, drawn by Slint's software renderer.
// They need no GPU, no display and no map.

use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, PhysicalSize, PlatformError, Rgb8Pixel, Rgba8Pixel};

slint::include_modules!();

const WINDOW: (u32, u32) = (800, 600);
/// The side of the square in the middle of the test frame.
const MARK: u32 = 40;

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// A black frame with a magenta square in the middle, which nothing else in the
/// window has the colour of.
fn frame(width: u32, height: u32) -> slint::Image {
    let mut buffer = slint::SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    for (index, pixel) in buffer.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (index as u32 % width, index as u32 / width);
        let marked = x.abs_diff(width / 2) <= MARK / 2 && y.abs_diff(height / 2) <= MARK / 2;
        *pixel = if marked {
            Rgba8Pixel::new(255, 0, 255, 255)
        } else {
            Rgba8Pixel::new(0, 0, 0, 255)
        };
    }
    slint::Image::from_rgba8(buffer)
}

/// Where the square is in the window: its left, top, width and height.
fn mark_on_screen(window: &MinimalSoftwareWindow) -> (u32, u32, u32, u32) {
    let mut pixels = vec![Rgb8Pixel::default(); (WINDOW.0 * WINDOW.1) as usize];
    window.request_redraw();
    assert!(window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, WINDOW.0 as usize);
    }));
    let marked: Vec<_> = pixels
        .iter()
        .enumerate()
        .filter(|(_, pixel)| pixel.r > 200 && pixel.g < 50 && pixel.b > 200)
        .map(|(index, _)| (index as u32 % WINDOW.0, index as u32 / WINDOW.0))
        .collect();
    let left = marked.iter().map(|at| at.0).min().expect("a square");
    let right = marked.iter().map(|at| at.0).max().expect("a square");
    let top = marked.iter().map(|at| at.1).min().expect("a square");
    let bottom = marked.iter().map(|at| at.1).max().expect("a square");
    (left, top, right - left + 1, bottom - top + 1)
}

fn view_size(ui: &MapWindow) -> (u32, u32) {
    let size = ui.get_map_size();
    (size.width as u32, size.height as u32)
}

/// While the window is resized, the frame on screen is still of the size
/// before. It must not be stretched, nor change the size of the view, which is
/// the size the next frame is drawn at.
///
/// One test, as Slint takes a single platform per process.
#[test]
fn a_frame_of_another_size_changes_neither_its_scale_nor_the_view() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();
    let ui = MapWindow::new().unwrap();
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(WINDOW.0, WINDOW.1));

    let view = view_size(&ui);
    // What the window has left below the row of controls.
    assert!(view.0 > 700 && view.1 > 500, "the view is only {view:?}");
    ui.global::<MMapAdapter>().set_frame(frame(view.0, view.1));
    let expected = mark_on_screen(&window);
    assert_eq!((expected.2, expected.3), (MARK + 1, MARK + 1));

    for (width, height) in [
        (view.0 / 2, view.1),
        (view.0, view.1 / 2),
        (view.0 * 2, view.1 + 100),
        (view.0 / 2, view.1 / 2),
    ] {
        ui.global::<MMapAdapter>().set_frame(frame(width, height));
        let seen = mark_on_screen(&window);
        assert_eq!(view_size(&ui), view, "a {width}x{height} frame resized it");
        let near = |a: u32, b: u32| a.abs_diff(b) <= 1;
        assert!(
            near(seen.0, expected.0)
                && near(seen.1, expected.1)
                && near(seen.2, expected.2)
                && near(seen.3, expected.3),
            "a {width}x{height} frame in a {view:?} view: square at {seen:?}, not {expected:?}"
        );
    }
}
