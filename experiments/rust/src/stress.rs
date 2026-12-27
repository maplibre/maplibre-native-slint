//! Resizes the window during fly-tos, to check by itself what is tedious to
//! check by hand: that neither crashes the app, and that the map is drawn at
//! the right size afterwards. `MAPLIBRE_STRESS=30` does so for 30 seconds and
//! exits, with a failure if the map did not settle.
//!
//! The window is resized by the app itself. Dragging its edge can take another
//! path, on macOS above all, and still has to be tried by hand.

use std::cell::Cell;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, LogicalSize, Timer, TimerMode};

use crate::{MMapAdapter, MapWindow};

const STEP: Duration = Duration::from_millis(150);
/// How many steps apart fly-tos are, so that each is resized several times.
const STEPS_PER_FLIGHT: usize = 8;
/// Large and small in turn, some below the window's minimum.
const SIZES: [(f32, f32); 6] = [
    (800.0, 600.0),
    (260.0, 180.0),
    (1600.0, 1000.0),
    (500.0, 380.0),
    (1200.0, 700.0),
    (200.0, 150.0),
];
const PLACES: [(f32, f32); 3] = [(48.8566, 2.3522), (40.7128, -74.0060), (35.6895, 139.6917)];
const ZOOM: f32 = 10.0;
/// The least and the most time the map gets to settle at the end.
const SETTLE: Duration = Duration::from_secs(1);
const SETTLE_LIMIT: Duration = Duration::from_secs(30);

/// How long `MAPLIBRE_STRESS` asks for, if it is set.
pub fn requested() -> Result<Option<Duration>, String> {
    crate::maplibre::env_value("MAPLIBRE_STRESS")
        .map(|value| parse_seconds(&value))
        .transpose()
}

fn parse_seconds(value: &str) -> Result<Duration, String> {
    match value.parse() {
        Ok(seconds) if seconds > 0 => Ok(Duration::from_secs(seconds)),
        _ => Err(format!(
            "MAPLIBRE_STRESS takes a number of seconds, not {value:?}"
        )),
    }
}

/// The size to give the window at a step, and the place to fly to, if any.
fn step(index: usize) -> ((f32, f32), Option<(f32, f32)>) {
    let place = index
        .is_multiple_of(STEPS_PER_FLIGHT)
        .then(|| PLACES[index / STEPS_PER_FLIGHT % PLACES.len()]);
    (SIZES[index % SIZES.len()], place)
}

/// A run under way. It stops when dropped.
pub struct Stress {
    _timer: Timer,
    passed: Rc<Cell<bool>>,
}

impl Stress {
    /// Starts once the event loop runs, and quits it when done.
    pub fn start(ui: &MapWindow, duration: Duration) -> Self {
        let passed = Rc::new(Cell::new(false));
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, STEP, {
            let ui = ui.as_weak();
            let passed = Rc::clone(&passed);
            let mut started = None;
            let mut settling: Option<Instant> = None;
            let mut index = 0;
            move || {
                let Some(ui) = ui.upgrade() else { return };
                if let Some(since) = settling {
                    if since.elapsed() >= SETTLE && settled(&ui) {
                        eprintln!("stress: passed after {index} resizes");
                        passed.set(true);
                    } else if since.elapsed() >= SETTLE_LIMIT {
                        eprintln!("stress: failed: {}", state(&ui));
                    } else {
                        return;
                    }
                    let _ = slint::quit_event_loop();
                } else if started.get_or_insert_with(Instant::now).elapsed() < duration {
                    let ((width, height), place) = step(index);
                    ui.window().set_size(LogicalSize::new(width, height));
                    if let Some((lat, lon)) = place {
                        ui.global::<MMapAdapter>()
                            .invoke_request_fly_to(lat, lon, ZOOM);
                    }
                    index += 1;
                } else {
                    let (width, height) = SIZES[0];
                    ui.window().set_size(LogicalSize::new(width, height));
                    settling = Some(Instant::now());
                }
            }
        });
        Self {
            _timer: timer,
            passed,
        }
    }

    /// The app's exit code. Closing the window before the end is a failure.
    pub fn exit_code(&self) -> ExitCode {
        if self.passed.get() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

/// Whether the map has drawn everything, at the size it is shown at.
fn settled(ui: &MapWindow) -> bool {
    let adapter = ui.global::<MMapAdapter>();
    adapter.get_style_loaded() && adapter.get_map_idle() && frame_size(ui) == map_size(ui)
}

fn map_size(ui: &MapWindow) -> (u32, u32) {
    let size = ui.get_map_size();
    (size.width as u32, size.height as u32)
}

fn frame_size(ui: &MapWindow) -> (u32, u32) {
    let size = ui.global::<MMapAdapter>().get_frame().size();
    (size.width, size.height)
}

fn state(ui: &MapWindow) -> String {
    let adapter = ui.global::<MMapAdapter>();
    format!(
        "style loaded: {}, idle: {}, map {:?}, frame {:?}",
        adapter.get_style_loaded(),
        adapter.get_map_idle(),
        map_size(ui),
        frame_size(ui),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_positive_number_of_seconds_is_taken() {
        assert_eq!(parse_seconds("30"), Ok(Duration::from_secs(30)));
        for value in ["0", "-1", "yes", "1.5"] {
            assert!(parse_seconds(value).is_err(), "{value}");
        }
    }

    #[test]
    fn every_flight_is_resized_and_every_place_is_flown_to() {
        let steps: Vec<_> = (0..STEPS_PER_FLIGHT * PLACES.len()).map(step).collect();
        let flights: Vec<_> = steps.iter().filter_map(|(_, place)| *place).collect();
        assert_eq!(flights, PLACES);
        assert!(steps.windows(2).all(|pair| pair[0].0 != pair[1].0));
    }
}
