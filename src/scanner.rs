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

/// File the attempt counters are persisted to, under the data dir.
const ATTEMPTS_FILE: &str = "parse-attempts.json";

#[derive(Debug, Default)]
pub struct ScannerStatus {
    /// Stats files present on disk (updated each scan).
    pub parsed: usize,
    /// Demos awaiting parsing (updated each scan).
    pub pending: usize,
    /// Parse attempts per demo file name.
    ///
    /// Persisted to [`ATTEMPTS_FILE`] and reloaded at startup. It used to live
    /// only in this map, which meant every restart handed each permanently
    /// broken demo a fresh three attempts — and since a demo bad enough to kill
    /// the parser is also a good way to get the service restarted, the retry
    /// ceiling was effectively no ceiling at all.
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

/// Path the attempt counters live at.
pub fn attempts_path(data_dir: &Path) -> PathBuf {
    data_dir.join(ATTEMPTS_FILE)
}

/// Load persisted attempt counters, if any.
///
/// A missing or unreadable file is not an error: the counters are a guard
/// against wasted work, not a source of truth, so starting from empty is a
/// safe degradation.
pub async fn load_attempts(path: &Path) -> HashMap<String, u32> {
    let Ok(bytes) = tokio::fs::read(path).await else {
        return HashMap::new();
    };
    match serde_json::from_slice::<HashMap<String, u32>>(&bytes) {
        Ok(map) => {
            let exhausted = map.values().filter(|&&a| a >= MAX_ATTEMPTS).count();
            info!(
                tracked = map.len(),
                exhausted, "restored demo parse attempt counters"
            );
            map
        }
        Err(e) => {
            warn!("ignoring unreadable {}: {e}", path.display());
            HashMap::new()
        }
    }
}

/// Persist the attempt counters, atomically.
///
/// Written after every change rather than on shutdown: a parser that hard-kills
/// the process is exactly the case this needs to survive, and it never gets to
/// run a shutdown hook.
async fn save_attempts(path: &Path, attempts: &HashMap<String, u32>) {
    let Ok(json) = serde_json::to_vec(attempts) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = tokio::fs::write(&tmp, &json).await {
        warn!("could not write {}: {e}", tmp.display());
        return;
    }
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        warn!("could not replace {}: {e}", path.display());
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

    // Restore attempt counters before the first scan, so a demo that has
    // already exhausted its budget is not re-attempted just because we
    // restarted.
    let attempts_file = attempts_path(&config.data_dir);
    {
        let restored = load_attempts(&attempts_file).await;
        let mut st = status.0.lock().unwrap();
        st.attempts = restored;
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
        scan_once(
            &demos_dir,
            &stats_dir,
            &status,
            source,
            Some(&attempts_file),
        )
        .await;
        metrics::gauge!("portal_demo_stats_last_success_timestamp_seconds")
            .set(crate::telemetry::unix_now());
    }
}

/// One scan pass over the demos directory.
///
/// `attempts_file` is where the per-demo attempt counters are persisted after
/// each change; `None` keeps them in memory only (tests).
pub async fn scan_once(
    demos_dir: &Path,
    stats_dir: &Path,
    status: &SharedStatus,
    source: &str,
    attempts_file: Option<&Path>,
) {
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
        // Bank the attempt BEFORE parsing, and flush it to disk. A demo that
        // hard-kills this process must come back with its attempt already
        // spent, or it is retried forever across restarts.
        let snapshot = {
            let mut st = status.0.lock().unwrap();
            *st.attempts.entry(name.clone()).or_insert(0) += 1;
            st.attempts.clone()
        };
        if let Some(file) = attempts_file {
            save_attempts(file, &snapshot).await;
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
                let snapshot = {
                    let mut st = status.0.lock().unwrap();
                    st.attempts.remove(&name);
                    st.attempts.clone()
                };
                if let Some(file) = attempts_file {
                    save_attempts(file, &snapshot).await;
                }
            }
            Err(e) => {
                let attempts = status
                    .0
                    .lock()
                    .unwrap()
                    .attempts
                    .get(&name)
                    .copied()
                    .unwrap_or(0);
                if attempts >= MAX_ATTEMPTS {
                    error!(
                        "failed to parse {name} after {attempts} attempts, giving up \
                         permanently (delete its entry from {ATTEMPTS_FILE} to retry): {e}"
                    );
                } else {
                    error!("failed to parse {name} (attempt {attempts}/{MAX_ATTEMPTS}): {e}");
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A demo that has exhausted its budget must stay exhausted across a
    /// restart. Before the counters were persisted, restarting handed every
    /// permanently-broken demo three fresh attempts — and a demo bad enough to
    /// take the parser down is also a good way to cause the restart.
    #[tokio::test]
    async fn attempt_counters_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("demo-stats-attempts-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = attempts_path(&dir);

        let mut attempts = HashMap::new();
        attempts.insert("broken.dem".to_string(), MAX_ATTEMPTS);
        attempts.insert("flaky.dem".to_string(), 1);
        save_attempts(&path, &attempts).await;

        let restored = load_attempts(&path).await;
        assert_eq!(restored.get("broken.dem"), Some(&MAX_ATTEMPTS));
        assert_eq!(restored.get("flaky.dem"), Some(&1));

        let status = ScannerStatus {
            attempts: restored,
            ..Default::default()
        };
        assert_eq!(
            status.failed(),
            1,
            "only the exhausted demo counts as permanently failed"
        );

        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    /// Losing or corrupting the file degrades to "start counting again", never
    /// to a crash: the counters guard against wasted work, they are not a
    /// source of truth.
    #[tokio::test]
    async fn missing_or_corrupt_attempts_file_is_not_fatal() {
        let dir = std::env::temp_dir().join(format!("demo-stats-corrupt-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = attempts_path(&dir);

        assert!(load_attempts(&path).await.is_empty(), "missing file");

        tokio::fs::write(&path, b"{not json").await.unwrap();
        assert!(load_attempts(&path).await.is_empty(), "corrupt file");

        tokio::fs::remove_dir_all(&dir).await.ok();
    }
}
