//! Opt-in performance tracing for `experiments/rust`.
//!
//! Enable with `MAPLIBRE_TRACE=1` to print a per-span summary table to stderr
//! on exit, or `MAPLIBRE_TRACE=/path/to/trace.json` to also write Chrome Trace
//! Event Format JSON (readable in `ui.perfetto.dev` or `chrome://tracing`).
//!
//! When `MAPLIBRE_TRACE` is unset, empty, or `0`, all tracing calls are
//! no-ops without syscalls or allocations.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

struct SpanEvent {
    name: &'static str,
    tid: u64,
    start_us: f64,
    dur_us: f64,
}

struct TraceState {
    spans: Vec<SpanEvent>,
    counters: BTreeMap<&'static str, u64>,
    thread_names: BTreeMap<u64, String>,
}

struct Tracer {
    origin: Instant,
    json_path: Option<PathBuf>,
    state: Mutex<TraceState>,
}

static TRACER: OnceLock<Option<Tracer>> = OnceLock::new();

fn tracer() -> Option<&'static Tracer> {
    TRACER
        .get_or_init(|| {
            let value = crate::maplibre::env_value("MAPLIBRE_TRACE")?;
            if value == "0" || value.eq_ignore_ascii_case("false") {
                return None;
            }
            let json_path = if value == "1"
                || value.eq_ignore_ascii_case("true")
                || value.eq_ignore_ascii_case("stderr")
                || value.eq_ignore_ascii_case("summary")
            {
                None
            } else {
                Some(PathBuf::from(value))
            };
            Some(Tracer {
                origin: Instant::now(),
                json_path,
                state: Mutex::new(TraceState {
                    spans: Vec::with_capacity(16_384),
                    counters: BTreeMap::new(),
                    thread_names: BTreeMap::new(),
                }),
            })
        })
        .as_ref()
}

/// Initializes the tracer origin early in `main` if `MAPLIBRE_TRACE` is set.
pub fn init() {
    if tracer().is_some() {
        register_thread("ui");
    }
}

pub fn enabled() -> bool {
    tracer().is_some()
}

pub fn now() -> Option<Instant> {
    enabled().then(Instant::now)
}

fn current_tid() -> u64 {
    thread_local! {
        static TID: u64 = {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        };
    }
    TID.with(|id| *id)
}

pub fn register_thread(name: &str) {
    let Some(t) = tracer() else { return };
    let tid = current_tid();
    if let Ok(mut state) = t.state.lock() {
        state.thread_names.insert(tid, name.to_owned());
    }
}

pub struct SpanGuard {
    name: &'static str,
    start: Option<Instant>,
}

/// Starts a timed span that records itself when dropped.
pub fn span(name: &'static str) -> SpanGuard {
    SpanGuard {
        name,
        start: now(),
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            record_span(self.name, start, Instant::now());
        }
    }
}

/// Records a span between `start` and `end`.
pub fn record_span(name: &'static str, start: Instant, end: Instant) {
    let Some(t) = tracer() else { return };
    let start_us = start.saturating_duration_since(t.origin).as_secs_f64() * 1_000_000.0;
    let dur_us = end.saturating_duration_since(start).as_secs_f64() * 1_000_000.0;
    let tid = current_tid();
    if let Ok(mut state) = t.state.lock() {
        state.spans.push(SpanEvent {
            name,
            tid,
            start_us,
            dur_us,
        });
    }
}

/// Records a duration ending now (useful for cross-thread latencies).
pub fn record_since(name: &'static str, start: Option<Instant>) {
    if let Some(start) = start {
        record_span(name, start, Instant::now());
    }
}

/// Increments a named counter by 1.
pub fn count(name: &'static str) {
    count_by(name, 1);
}

/// Increments a named counter by `delta`.
pub fn count_by(name: &'static str, delta: u64) {
    let Some(t) = tracer() else { return };
    if let Ok(mut state) = t.state.lock() {
        *state.counters.entry(name).or_insert(0) += delta;
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Prints the summary report to stderr and writes Chrome Trace JSON if requested.
pub fn finish() {
    let Some(t) = tracer() else { return };
    let wall = t.origin.elapsed();
    let wall_ms = wall.as_secs_f64() * 1_000.0;
    let wall_s = wall.as_secs_f64().max(1e-6);

    let state = match t.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };

    eprintln!();
    eprintln!("==================== MAPLIBRE PERF TRACE ====================");
    eprintln!(
        "wall_time: {:.2} s ({:.1} ms) | total_spans: {}",
        wall_s,
        wall_ms,
        state.spans.len()
    );

    if !state.counters.is_empty() {
        eprintln!();
        eprintln!("--- Counters ---");
        for (name, val) in &state.counters {
            let rate = *val as f64 / wall_s;
            eprintln!("  {name:<36} {val:>8}  ({rate:>6.1}/s)");
        }
    }

    // Group durations by span name.
    let mut by_name: BTreeMap<&'static str, Vec<f64>> = BTreeMap::new();
    for ev in &state.spans {
        by_name.entry(ev.name).or_default().push(ev.dur_us / 1_000.0);
    }

    struct Row {
        name: &'static str,
        count: usize,
        total_ms: f64,
        mean_ms: f64,
        p50_ms: f64,
        p95_ms: f64,
        p99_ms: f64,
        max_ms: f64,
        pct_wall: f64,
    }

    let mut rows: Vec<Row> = by_name
        .into_iter()
        .map(|(name, mut durs)| {
            durs.sort_by(|a, b| a.total_cmp(b));
            let count = durs.len();
            let total_ms: f64 = durs.iter().sum();
            let mean_ms = total_ms / count as f64;
            let p50_ms = percentile(&durs, 0.50);
            let p95_ms = percentile(&durs, 0.95);
            let p99_ms = percentile(&durs, 0.99);
            let max_ms = *durs.last().unwrap_or(&0.0);
            let pct_wall = if wall_ms > 0.0 {
                total_ms / wall_ms * 100.0
            } else {
                0.0
            };
            Row {
                name,
                count,
                total_ms,
                mean_ms,
                p50_ms,
                p95_ms,
                p99_ms,
                max_ms,
                pct_wall,
            }
        })
        .collect();

    rows.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms));

    eprintln!();
    eprintln!("--- Spans (sorted by total_ms) ---");
    eprintln!(
        "  {:<32} {:>7} {:>9} {:>8} {:>8} {:>8} {:>8} {:>8} {:>7}",
        "span", "count", "total_ms", "mean_ms", "p50_ms", "p95_ms", "p99_ms", "max_ms", "%wall"
    );
    for r in &rows {
        eprintln!(
            "  {:<32} {:>7} {:>9.1} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>8.2} {:>6.1}%",
            r.name,
            r.count,
            r.total_ms,
            r.mean_ms,
            r.p50_ms,
            r.p95_ms,
            r.p99_ms,
            r.max_ms,
            r.pct_wall
        );
    }

    if let Some(path) = &t.json_path {
        match write_chrome_trace(path, &state) {
            Ok(()) => eprintln!("\nchrome trace written to {}", path.display()),
            Err(error) => eprintln!("\nfailed to write chrome trace to {}: {error}", path.display()),
        }
    }
    eprintln!("=============================================================");
}

fn write_chrome_trace(path: &PathBuf, state: &TraceState) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut out = BufWriter::new(file);
    writeln!(out, "{{\"traceEvents\":[")?;
    let mut first = true;
    for (tid, name) in &state.thread_names {
        if !first {
            writeln!(out, ",")?;
        }
        first = false;
        write!(
            out,
            "{{\"name\":\"thread_name\",\"ph\":\"M\",\"pid\":1,\"tid\":{tid},\"args\":{{\"name\":\"{name}\"}}}}"
        )?;
    }
    for ev in &state.spans {
        if !first {
            writeln!(out, ",")?;
        }
        first = false;
        write!(
            out,
            "{{\"name\":\"{}\",\"cat\":\"perf\",\"ph\":\"X\",\"pid\":1,\"tid\":{},\"ts\":{:.1},\"dur\":{:.1}}}",
            ev.name, ev.tid, ev.start_us, ev.dur_us
        )?;
    }
    writeln!(out, "\n]}}")?;
    out.flush()
}

/// Helper to format a Duration if needed by callers.
#[allow(dead_code)]
pub fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}
