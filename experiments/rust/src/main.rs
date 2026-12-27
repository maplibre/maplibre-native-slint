mod maplibre;
mod stress;
mod trace;
mod window;

use std::process::ExitCode;

slint::include_modules!();

/// Build the style dropdown list. When MAPLIBRE_STYLE_URL is set, prepend it so
/// it becomes the default-selected entry and the dropdown can still switch
/// between all styles.
fn setup_styles(ui: &MapWindow) {
    use slint::{ModelRc, SharedString, VecModel};
    let mut urls: Vec<SharedString> = vec![
        "https://demotiles.maplibre.org/style.json".into(),
        "https://tile.openstreetmap.jp/styles/osm-bright/style.json".into(),
    ];
    if let Some(env) = maplibre::style_url_override()
        && !urls.iter().any(|u| u.as_str() == env)
    {
        urls.insert(0, env.into());
    }
    ui.set_style_urls(ModelRc::new(VecModel::from(urls)));
}

fn main() -> Result<ExitCode, slint::PlatformError> {
    trace::init();
    let stress = match stress::requested() {
        Ok(stress) => stress,
        Err(error) => {
            eprintln!("{error}");
            return Ok(ExitCode::FAILURE);
        }
    };
    // Before any window exists: it decides what the window is drawn with.
    let share = window::select_renderer()?;
    let ui = MapWindow::new()?;
    let map = maplibre::create_map(&ui, share);

    maplibre::init(&ui, &map);
    setup_styles(&ui);

    let stress = stress.map(|duration| stress::Stress::start(&ui, duration));

    let run_result = ui.run();
    let code = stress.map_or(ExitCode::SUCCESS, |stress| stress.exit_code());
    // Dropping the map waits for its render thread, which is what lets the
    // tile cache close properly and flushes render-thread trace spans before
    // printing the summary.
    drop(map);
    drop(ui);
    trace::finish();
    run_result?;
    Ok(code)
}
