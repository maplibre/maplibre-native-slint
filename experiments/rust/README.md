# MapLibre Native Slint - Rust Implementation (experiment)

> This is an experiment. It is not the supported way to use this repository.
>
> - The supported path is the C++ one in [`cpp/`](../../cpp/). Start there.
> - It renders with [mln-rs](https://github.com/maplibre/mln-rs), which is
>   itself experimental. MapLibre Native is not involved.
> - It may be broken at any moment, and it will be deleted if it leads nowhere.

A Rust-based interactive map viewer using [mln-rs](https://github.com/maplibre/mln-rs) for rendering and [Slint](https://slint.dev/) for the user interface.

## Acknowledgments

This implementation is based on the excellent work from [slintmaplibretest](https://gitlab.com/Murmele/slintmaplibretest) by Murmele. Special thanks for providing the foundation and reference implementation.

The render thread and the shared frames come from
[osm-sound-demo-slint](https://github.com/smellman/osm-sound-demo-slint).

## Prerequisites

- Rust 1.98 or newer
- On Linux, the development packages for fontconfig and OpenSSL, and a Vulkan
  driver. mln-rs draws with nothing else there, so without one the window opens
  but the map stays blank. A software driver such as Mesa's lavapipe will do,
  but frames are then read back

## Building

To build the project:

```bash
cd experiments/rust
cargo build
```

For a release build with optimizations:

```bash
cargo build --release
```

## Running

After building, you can run the application:

### Development build

```bash
cargo run
```

Or directly:

```bash
./target/debug/maplibre_native_slint
```

### Release build

```bash
cargo run --release
```

Or directly:

```bash
./target/release/maplibre_native_slint
```

Debug builds draw the map slowly. Use a release build to judge how it runs.

### Environment variables

| Variable | Effect |
|---|---|
| `MAPLIBRE_STYLE_URL` | Initial style URL |
| `MAPLIBRE_LAT`, `MAPLIBRE_LON`, `MAPLIBRE_ZOOM` | Initial camera |
| `MAPLIBRE_FLY_MS` | Duration of a fly-to, in milliseconds. By default it depends on the distance |
| `MAPLIBRE_READBACK` | Set to read frames back instead of sharing them with the window |
| `MAPLIBRE_STRESS` | Seconds to resize the window during fly-tos for, then exit. See [Testing](#testing) |
| `MAPLIBRE_TRACE` | Set to `1` to print a performance trace summary on exit, or a `.json` path to also write a Chrome Trace file |
| `SLINT_BACKEND` | Slint's own override. Frames are read back when it is set |

## How a frame reaches the window

The map runs on a thread of its own. The UI thread posts commands to it and
picks up finished frames. There are two ways for a frame to get across:

- **Shared**, on macOS and Linux. Slint draws the window with FemtoVG through wgpu,
  and mln-rs renders through wgpu too. The map renders into a ring of textures
  on the window's own device, and Slint shows each one as it is. Nothing is
  copied through host memory.
- **Read back**, everywhere else, where no GPU is fit for sharing, and until the
  window's device is known. The map renders on a wgpu device of its own and the
  pixels are copied. On Linux that device needs a Vulkan driver too.

If sharing fails while the app runs, such as for want of GPU memory, frames are
read back and sharing is tried again after 1 second, then after longer waits of
up to 10 seconds. A map that cannot be made at all is tried again the same way.

Three things about sharing are easy to break:

- Slint asks wgpu for WebGL2's limits by default. The map's shaders need more,
  so `src/window.rs` asks for WebGPU's defaults.
- The map must not submit work while wgpu reconfigures the window's surface, or
  Slint panics. That happens on a resize, but also in any draw that finds the
  surface out of date, as on X11, and from a timer when Slint resizes the window
  itself, as on Wayland. So the map is paused while the event loop is awake. It
  goes on once Slint has drawn the window, or the loop is about to sleep.
  Anything that uses the device belongs in `Engine::render`, which respects the
  pause, and not in `Engine::apply`, which does not.
- A texture goes back to the map only once the GPU has finished the draws that
  sampled it.

## Project Structure

```
experiments/rust/
├── build.rs            # Compiles the UI, and decides where frames are shared
├── main.slint          # Slint UI definition
├── Cargo.toml          # Rust dependencies
└── src/
    ├── main.rs         # Application entry point
    ├── stress.rs       # Resizes the window by itself, as a check
    ├── window.rs       # What the window is drawn with, and its resize events
    ├── maplibre.rs     # Wiring between MMapAdapter and the map
    └── maplibre/
        ├── headless.rs # The map and its render thread
        └── shared.rs   # Frames shared with the window as textures
```

## Testing

Renderer integration tests are opt-in so headless CI can run `cargo test` safely. To exercise the real renderer locally, run:

```bash
MAPLIBRE_NATIVE_SLINT_RUN_RENDERER_TESTS=1 cargo test
```

They need a graphics device but no display and no network. They read frames
back, so they say nothing about sharing: run the app for that.

To have the app resize its own window during fly-tos for 30 seconds:

```bash
MAPLIBRE_STRESS=30 cargo run --release
MAPLIBRE_STRESS=30 MAPLIBRE_READBACK=1 cargo run --release
```

It exits with 0 if the map then settles at the size of the window, and with
another code if it does not or the app crashes. It loads tiles from the network.
It does not look at what the map shows, and dragging the window's edge can take
another path, on macOS above all, so try that by hand as well.

## Troubleshooting

### The window opens but the map is blank

If the log repeats `creating the map failed: No adapter found` on Linux, there
is no Vulkan driver. Install the one for your GPU, or Mesa's software driver.

### Display issues on headless environments

This application requires a graphical display. On headless systems or SSH sessions, you may encounter errors like:

```
qt.qpa.xcb: could not connect to display
```

Ensure you have:
- X11 forwarding enabled (for SSH: `ssh -X`)
- A running display server
- Proper `DISPLAY` environment variable set

## License

See the main project LICENSE file.
