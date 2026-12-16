fn main() {
    slint_build::compile("main.slint").expect("Slint build failed");

    // `shared_frames` is set where the map's frames can reach the window as
    // textures rather than being read back: where Slint draws the window with
    // wgpu, which `Cargo.toml` turns on for these platforms. See
    // `src/maplibre/shared.rs`.
    println!("cargo::rustc-check-cfg=cfg(shared_frames)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "linux" || os == "macos" {
        println!("cargo::rustc-cfg=shared_frames");
    }
}
