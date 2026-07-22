//! End-to-end parse benchmark against a real CS2 demo.
//!
//! Measures `parse_demo_stats` — the exact path the scanner runs — so the
//! numbers reflect what the service actually spends per demo (parse dominates;
//! aggregation is a rounding error on top).
//!
//! Demo input (first that exists wins):
//!   1. `BENCH_DEMO=/path/to/match.dem[.bz2]` — explicit override.
//!   2. `testdata/003802311790264582805_1309061287.dem.bz2` — the real
//!      cs210mans match the service's `real_demo` test uses (production-shaped;
//!      gitignored).
//!   3. `vendor/parser/test_demo.dem` — the upstream fixture (fallback).
//!
//! `.bz2` inputs are decompressed once (outside the timed loop), mirroring the
//! scanner's `MultiBzDecoder`.
//!
//! Threading: `parse_demo_stats` uses `ParsingMode::Normal` (rayon multi-thread
//! on large demos). To isolate the single-threaded decode path — where the
//! Tier-1 allocation/lookup optimizations land — run with `RAYON_NUM_THREADS=1`.
//!
//! Run:
//!   cargo bench --bench parse_demo
//!   RAYON_NUM_THREADS=1 cargo bench --bench parse_demo    # single-threaded
//!   BENCH_DEMO=/data/navi_nuke.dem cargo bench --bench parse_demo

use std::time::Duration;

use chrono::{TimeZone, Utc};
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use portal_demo_stats::parse::parse_demo_stats;

/// Load (and if needed decompress) the benchmark demo. Returns the decompressed
/// bytes plus the original file name (kept intact — `.bz2` and all — because the
/// parse path derives match metadata from it).
fn load_demo() -> Option<(Vec<u8>, String)> {
    const CANDIDATES: &[&str] = &[
        "testdata/003802311790264582805_1309061287.dem.bz2",
        "vendor/parser/test_demo.dem",
    ];
    let path = std::env::var("BENCH_DEMO").ok().or_else(|| {
        CANDIDATES
            .iter()
            .find(|p| std::path::Path::new(p).exists())
            .map(|p| p.to_string())
    })?;

    let raw = std::fs::read(&path).ok()?;
    let name = std::path::Path::new(&path)
        .file_name()?
        .to_string_lossy()
        .into_owned();

    let bytes = if name.ends_with(".bz2") {
        use std::io::Read;
        let mut out = Vec::new();
        // MultiBzDecoder: cs210mans demos are multi-stream bz2 (matches scanner + real_demo test).
        bzip2::read::MultiBzDecoder::new(&raw[..])
            .read_to_end(&mut out)
            .ok()?;
        out
    } else {
        raw
    };
    Some((bytes, name))
}

fn bench_parse(c: &mut Criterion) {
    let Some((bytes, name)) = load_demo() else {
        eprintln!(
            "parse_demo bench: demo not found. Place the fixture at \
             vendor/parser/test_demo.dem or set BENCH_DEMO=/path/to.dem — skipping."
        );
        return;
    };

    // Deterministic fallback date so runs are comparable (the value only feeds
    // match metadata, not the parse work).
    let fallback = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).single().unwrap();

    let mut group = c.benchmark_group("parse_demo_stats");
    group.throughput(Throughput::Bytes(bytes.len() as u64));
    // A single parse is ~sub-second to seconds; keep the run bounded.
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(60));
    group.bench_function("real_demo", |b| {
        b.iter(|| {
            let stats = parse_demo_stats(black_box(&bytes), black_box(&name), fallback)
                .expect("parse should succeed");
            black_box(stats);
        });
    });
    group.finish();
}

criterion_group!(benches, bench_parse);
criterion_main!(benches);
