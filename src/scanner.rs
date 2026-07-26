//! Background demo scanning / parsing loop.

use crate::config::Config;
use crate::parse::parse_demo_stats;
use crate::s3;
use bzip2::read::MultiBzDecoder;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing::{error, info, warn};

const MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Default)]
pub struct ScannerStatus {
    /// Stats files present on disk (updated each scan).
    pub parsed: usize,
    /// Demos awaiting parsing (updated each scan).
    pub pending: usize,
    /// Parse attempts per demo file name (in-memory; failures are not
    /// retried more than MAX_ATTEMPTS times per process lifetime).
    pub attempts: HashMap<String, u32>,
}

impl ScannerStatus {
    pub fn failed(&self) -> usize {
        self.attempts
            .values()
            .filter(|&&a| a >= MAX_ATTEMPTS)
            .count()
    }
}

pub struct SharedStatus(pub Mutex<ScannerStatus>);

/// Name of the stats file for a demo file name:
/// `X.dem.bz2` -> `X.dem.stats.json`, `X.dem` -> `X.dem.stats.json`.
pub fn stats_file_name(demo_file_name: &str) -> String {
    let base = demo_file_name.trim_end_matches(".bz2");
    format!("{base}.stats.json")
}

fn is_demo_file(name: &str) -> bool {
    name.ends_with(".dem") || name.ends_with(".dem.bz2")
}

/// Runs forever: poll S3 (when configured), scan the demos dir, parse
/// anything without stats, one demo at a time.
pub async fn run(config: Config, status: std::sync::Arc<SharedStatus>) {
    let demos_dir = config.demos_dir();
    let stats_dir = config.stats_dir();
    for d in [&demos_dir, &stats_dir] {
        if let Err(e) = tokio::fs::create_dir_all(d).await {
            error!("failed to create {}: {e}", d.display());
        }
    }

    let s3_client = match &config.s3 {
        Some(s3cfg) => match s3::client(s3cfg).await {
            Ok(c) => Some(c),
            Err(e) => {
                error!("failed to build S3 client, S3 source disabled: {e}");
                None
            }
        },
        None => None,
    };

    // Demos land in one directory whether S3-synced or dropped by hand, so
    // the per-job `source` label reflects how this instance is fed.
    let source = if s3_client.is_some() { "s3" } else { "local" };

    let mut interval =
        tokio::time::interval(std::time::Duration::from_secs(config.scan_interval_secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if let (Some(client), Some(s3cfg)) = (&s3_client, &config.s3) {
            if let Err(e) = s3::sync_new_demos(client, s3cfg, &demos_dir).await {
                warn!("S3 sync failed: {e}");
            }
        }
        scan_once(&demos_dir, &stats_dir, &status, source).await;
        metrics::gauge!("portal_demo_stats_last_success_timestamp_seconds")
            .set(crate::telemetry::unix_now());
    }
}

/// One scan pass over the demos directory.
pub async fn scan_once(demos_dir: &Path, stats_dir: &Path, status: &SharedStatus, source: &str) {
    let mut entries = match tokio::fs::read_dir(demos_dir).await {
        Ok(e) => e,
        Err(e) => {
            warn!("cannot read demos dir {}: {e}", demos_dir.display());
            return;
        }
    };
    let mut todo: Vec<(PathBuf, String)> = Vec::new();
    while let Ok(Some(entry)) = entries
        .next_entry()
        .await
        .map_err(|e| warn!("readdir: {e}"))
    {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_demo_file(&name) {
            continue;
        }
        let stats_path = stats_dir.join(stats_file_name(&name));
        if tokio::fs::try_exists(&stats_path).await.unwrap_or(false) {
            metrics::counter!("portal_demo_stats_cache_hits_total").increment(1);
            continue;
        }
        metrics::counter!("portal_demo_stats_cache_misses_total").increment(1);
        let attempts = {
            let st = status.0.lock().unwrap();
            st.attempts.get(&name).copied().unwrap_or(0)
        };
        if attempts >= MAX_ATTEMPTS {
            continue;
        }
        todo.push((entry.path(), name));
    }
    todo.sort();
    update_counts(demos_dir, stats_dir, status, todo.len()).await;

    for (path, name) in todo {
        info!("parsing {name}");
        {
            let mut st = status.0.lock().unwrap();
            *st.attempts.entry(name.clone()).or_insert(0) += 1;
        }
        let stats_path = stats_dir.join(stats_file_name(&name));
        let size = tokio::fs::metadata(&path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);

        // In-flight should be ≤1 by construction (sequential loop); the
        // gauge exists to ALERT if that assumption ever breaks on the 4 GB
        // box, so track it around the await rather than assuming.
        metrics::gauge!("portal_demo_stats_jobs_in_flight").increment(1.0);
        let start = std::time::Instant::now();
        let result = process_demo(&path, &name, &stats_path).await;
        metrics::gauge!("portal_demo_stats_jobs_in_flight").decrement(1.0);

        metrics::histogram!("portal_demo_stats_parse_duration_seconds")
            .record(start.elapsed().as_secs_f64());
        metrics::histogram!("portal_demo_stats_parse_bytes").record(size as f64);
        let outcome = if result.is_ok() { "ok" } else { "error" };
        metrics::counter!(
            "portal_demo_stats_parse_jobs_total",
            "outcome" => outcome,
            "source" => source.to_owned(),
        )
        .increment(1);

        match result {
            Ok(()) => {
                info!("wrote {}", stats_path.display());
                let mut st = status.0.lock().unwrap();
                st.attempts.remove(&name);
            }
            Err(e) => {
                error!("failed to parse {name}: {e}");
            }
        }
    }
    update_counts(demos_dir, stats_dir, status, 0).await;
}

async fn update_counts(demos_dir: &Path, stats_dir: &Path, status: &SharedStatus, _hint: usize) {
    let parsed = count_files(stats_dir, |n| n.ends_with(".stats.json")).await;
    let mut pending = 0usize;
    if let Ok(mut entries) = tokio::fs::read_dir(demos_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if !is_demo_file(&name) {
                continue;
            }
            let stats_path = stats_dir.join(stats_file_name(&name));
            if !tokio::fs::try_exists(&stats_path).await.unwrap_or(false) {
                pending += 1;
            }
        }
    }
    let mut st = status.0.lock().unwrap();
    st.parsed = parsed;
    // Don't count permanently-failed demos as pending.
    st.pending = pending.saturating_sub(st.failed());
}

async fn count_files(dir: &Path, pred: impl Fn(&str) -> bool) -> usize {
    let mut n = 0;
    if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if pred(&entry.file_name().to_string_lossy()) {
                n += 1;
            }
        }
    }
    n
}

/// Parse one demo (decompressing if needed) and atomically write its stats
/// JSON. CPU-heavy work runs on the blocking pool.
pub async fn process_demo(
    demo_path: &Path,
    original_name: &str,
    stats_path: &Path,
) -> Result<(), String> {
    let mtime: DateTime<Utc> = tokio::fs::metadata(demo_path)
        .await
        .and_then(|m| m.modified())
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| Utc::now());

    let demo_path = demo_path.to_path_buf();
    let name = original_name.to_string();
    let stats = tokio::task::spawn_blocking(move || -> Result<crate::schema::DemoStats, String> {
        let file = std::fs::File::open(&demo_path).map_err(|e| format!("open: {e}"))?;
        if demo_path.extension().is_some_and(|e| e == "bz2") {
            let mut bytes = Vec::new();
            MultiBzDecoder::new(file)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("bunzip2: {e}"))?;
            parse_demo_stats(&bytes, &name, mtime)
        } else {
            // SAFETY: standard read-only mmap of a regular file; the file is
            // not expected to be mutated while parsing.
            let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }
                .map_err(|e| format!("mmap: {e}"))?;
            parse_demo_stats(&mmap, &name, mtime)
        }
    })
    .await
    .map_err(|e| format!("parse task panicked: {e}"))??;

    let json = serde_json::to_vec_pretty(&stats).map_err(|e| format!("serialize: {e}"))?;
    let tmp = stats_path.with_extension("json.tmp");
    tokio::fs::write(&tmp, &json)
        .await
        .map_err(|e| format!("write tmp: {e}"))?;
    tokio::fs::rename(&tmp, stats_path)
        .await
        .map_err(|e| format!("rename: {e}"))?;
    Ok(())
}
