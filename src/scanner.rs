//! Background demo scanning / parsing loop.

use crate::config::Config;
use crate::parse::parse_demo_stats;
use crate::quality::{STATUS_FAILED, STATUS_OK, STATUS_SUSPECT};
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

/// Subdirectory of the stats dir that holds parses whose quality checks
/// `failed`. Not served over HTTP (the handler only serves plain file names
/// in the stats dir), so the portal never ingests them; kept for inspection.
pub const REJECTED_DIR: &str = "rejected";

/// Quality label for stats files written before quality checks existed.
pub const QUALITY_UNCHECKED: &str = "unchecked";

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
    /// Quality status of each published stats file (`ok`, `suspect`, or
    /// [`QUALITY_UNCHECKED`]), keyed by stats file name. Each file is read
    /// once, when first seen.
    pub quality: HashMap<String, String>,
    /// Parses rejected by the quality checks (files in [`REJECTED_DIR`]).
    pub rejected: usize,
}

impl ScannerStatus {
    pub fn failed(&self) -> usize {
        self.attempts
            .values()
            .filter(|&&a| a >= MAX_ATTEMPTS)
            .count()
    }

    /// Published stats files by quality status, plus `rejected`.
    pub fn quality_counts(&self) -> std::collections::BTreeMap<&'static str, usize> {
        let mut counts: std::collections::BTreeMap<&'static str, usize> = [
            (STATUS_OK, 0),
            (STATUS_SUSPECT, 0),
            (QUALITY_UNCHECKED, 0),
            ("rejected", self.rejected),
        ]
        .into_iter()
        .collect();
        for q in self.quality.values() {
            let key = match q.as_str() {
                STATUS_OK => STATUS_OK,
                STATUS_SUSPECT => STATUS_SUSPECT,
                _ => QUALITY_UNCHECKED,
            };
            *counts.entry(key).or_default() += 1;
        }
        counts
    }
}

/// Result of parsing one demo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    /// Stats file written; `quality` is `ok` or `suspect`.
    Published { quality: String },
    /// Quality checks failed: the output went to [`REJECTED_DIR`] and no
    /// stats file was published. Parsing is deterministic, so retrying the
    /// same build is pointless.
    Rejected { reason: String },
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

/// Index of rejected parses, in [`REJECTED_DIR`]: demo file name ->
/// [`Rejection`].
const REJECTED_INDEX: &str = "index.json";

/// Why and by which build a demo's parse was rejected.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rejection {
    /// `CARGO_PKG_VERSION` of the build that rejected it.
    pub service_version: String,
    /// `quality::QUALITY_VERSION` it was judged by.
    pub quality_version: i32,
    pub reason: String,
}

impl Rejection {
    fn current(reason: String) -> Self {
        Rejection {
            service_version: env!("CARGO_PKG_VERSION").to_string(),
            quality_version: crate::quality::QUALITY_VERSION,
            reason,
        }
    }

    fn is_stale(&self) -> bool {
        self.service_version != env!("CARGO_PKG_VERSION")
            || self.quality_version != crate::quality::QUALITY_VERSION
    }
}

fn rejected_index_path(stats_dir: &Path) -> PathBuf {
    stats_dir.join(REJECTED_DIR).join(REJECTED_INDEX)
}

async fn load_rejections(stats_dir: &Path) -> HashMap<String, Rejection> {
    match tokio::fs::read(rejected_index_path(stats_dir)).await {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
            warn!("ignoring unreadable rejected index: {e}");
            HashMap::new()
        }),
        Err(_) => HashMap::new(),
    }
}

async fn save_rejections(stats_dir: &Path, index: &HashMap<String, Rejection>) {
    let path = rejected_index_path(stats_dir);
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await.ok();
    }
    let Ok(json) = serde_json::to_vec_pretty(index) else {
        return;
    };
    if let Err(e) = write_atomic(&path, &json).await {
        warn!("could not write {}: {e}", path.display());
    }
}

/// Record (`Some(reason)`) or clear (`None`, after publishing) a demo's
/// rejection.
async fn record_rejection(stats_dir: &Path, demo: &str, reason: Option<String>) {
    let mut index = load_rejections(stats_dir).await;
    let changed = match reason {
        Some(r) => {
            index.insert(demo.to_string(), Rejection::current(r));
            true
        }
        None => index.remove(demo).is_some(),
    };
    if changed {
        save_rejections(stats_dir, &index).await;
    }
}

/// Give demos rejected by a different build (service or quality-check
/// version) a fresh parse budget: the release may have fixed the parse.
/// Their index entries are dropped; a parse rejected again is re-recorded
/// with the current versions, so each build tries once. Returns the demos
/// re-queued.
pub async fn requeue_stale_rejections(
    stats_dir: &Path,
    attempts: &mut HashMap<String, u32>,
) -> Vec<String> {
    let mut index = load_rejections(stats_dir).await;
    let stale: Vec<String> = index
        .iter()
        .filter(|(_, r)| r.is_stale())
        .map(|(d, _)| d.clone())
        .collect();
    if stale.is_empty() {
        return stale;
    }
    for demo in &stale {
        let r = index.remove(demo).expect("listed");
        attempts.remove(demo);
        info!(
            "re-queueing {demo}: rejected by {} (quality checks v{}), this is {} (v{})",
            r.service_version,
            r.quality_version,
            env!("CARGO_PKG_VERSION"),
            crate::quality::QUALITY_VERSION
        );
    }
    save_rejections(stats_dir, &index).await;
    stale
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
        let mut restored = load_attempts(&attempts_file).await;
        if !requeue_stale_rejections(&stats_dir, &mut restored)
            .await
            .is_empty()
        {
            save_attempts(&attempts_file, &restored).await;
        }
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
        let outcome = match &result {
            Ok(ParseOutcome::Published { .. }) => "ok",
            Ok(ParseOutcome::Rejected { .. }) => "rejected",
            Err(_) => "error",
        };
        if let Ok(o) = &result {
            let quality = match o {
                ParseOutcome::Published { quality } => quality.clone(),
                ParseOutcome::Rejected { .. } => STATUS_FAILED.to_string(),
            };
            metrics::counter!("portal_demo_stats_parse_quality_total", "status" => quality)
                .increment(1);
        }
        metrics::counter!(
            "portal_demo_stats_parse_jobs_total",
            "outcome" => outcome,
            "source" => source.to_owned(),
        )
        .increment(1);

        match result {
            Ok(ParseOutcome::Rejected { reason }) => {
                // Deterministic: spend the whole budget so the same build
                // does not re-parse it every scan. The rejection is recorded
                // with this build's versions; a different build re-queues it
                // at startup (`requeue_stale_rejections`).
                error!(
                    "REJECTED {name}: quality checks failed, not publishing stats \
                     (output kept in {REJECTED_DIR}/; re-parsed automatically \
                     by the next release): {reason}"
                );
                record_rejection(stats_dir, &name, Some(reason)).await;
                let snapshot = {
                    let mut st = status.0.lock().unwrap();
                    st.attempts.insert(name.clone(), MAX_ATTEMPTS);
                    st.attempts.clone()
                };
                if let Some(file) = attempts_file {
                    save_attempts(file, &snapshot).await;
                }
            }
            Ok(ParseOutcome::Published { quality }) => {
                record_rejection(stats_dir, &name, None).await;
                if quality == STATUS_OK {
                    info!("wrote {}", stats_path.display());
                } else {
                    warn!(
                        "wrote {} with quality {quality}: see its `quality` checks",
                        stats_path.display()
                    );
                }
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
    let rejected = count_files(&stats_dir.join(REJECTED_DIR), |n| {
        n.ends_with(".stats.json")
    })
    .await;
    let known: Vec<String> = status.0.lock().unwrap().quality.keys().cloned().collect();
    let quality = refresh_quality(stats_dir, known).await;
    let mut st = status.0.lock().unwrap();
    st.parsed = parsed;
    // Don't count permanently-failed demos as pending.
    st.pending = pending.saturating_sub(st.failed());
    st.rejected = rejected;
    st.quality.retain(|k, _| quality.present.contains(k));
    st.quality.extend(quality.new);
    for (status_name, n) in st.quality_counts() {
        metrics::gauge!("portal_demo_stats_stats_files", "quality" => status_name).set(n as f64);
    }
}

struct QualityRefresh {
    /// Every stats file currently published.
    present: std::collections::HashSet<String>,
    /// Quality of files not seen before.
    new: HashMap<String, String>,
}

/// List published stats files and read the quality status of those not in
/// `known` (each file is read once per process).
async fn refresh_quality(stats_dir: &Path, known: Vec<String>) -> QualityRefresh {
    let known: std::collections::HashSet<String> = known.into_iter().collect();
    let mut out = QualityRefresh {
        present: Default::default(),
        new: HashMap::new(),
    };
    let Ok(mut entries) = tokio::fs::read_dir(stats_dir).await else {
        return out;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".stats.json") {
            continue;
        }
        if !known.contains(&name) {
            let q = read_quality_status(&entry.path()).await;
            out.new.insert(name.clone(), q);
        }
        out.present.insert(name);
    }
    out
}

/// `quality.status` of a stats file, or [`QUALITY_UNCHECKED`].
async fn read_quality_status(path: &Path) -> String {
    #[derive(serde::Deserialize)]
    struct Status {
        status: String,
    }
    #[derive(serde::Deserialize)]
    struct OnlyQuality {
        #[serde(default)]
        quality: Option<Status>,
    }
    tokio::fs::read(path)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<OnlyQuality>(&b).ok())
        .and_then(|q| q.quality)
        .map(|q| q.status)
        .unwrap_or_else(|| QUALITY_UNCHECKED.to_string())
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
///
/// A parse whose quality checks `failed` (output that cannot describe a real
/// match, e.g. both teams merged into one) is written to
/// `{stats dir}/rejected/` instead of being published: the portal treats any
/// served stats file as authoritative and would ingest it. `suspect` parses
/// are published with their `quality` report.
pub async fn process_demo(
    demo_path: &Path,
    original_name: &str,
    stats_path: &Path,
) -> Result<ParseOutcome, String> {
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
    let quality = stats
        .quality
        .as_ref()
        .map(|q| q.status.clone())
        .unwrap_or_else(|| QUALITY_UNCHECKED.to_string());
    let rejected_path = rejected_path_for(stats_path);
    if quality == STATUS_FAILED {
        let reason = stats
            .quality
            .iter()
            .flat_map(|q| &q.checks)
            .filter(|c| c.status == STATUS_FAILED)
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect::<Vec<_>>()
            .join("; ");
        if let Some(dir) = rejected_path.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .map_err(|e| format!("create {}: {e}", dir.display()))?;
        }
        write_atomic(&rejected_path, &json).await?;
        return Ok(ParseOutcome::Rejected { reason });
    }
    write_atomic(stats_path, &json).await?;
    // A previous build's rejected output for this demo is now stale.
    tokio::fs::remove_file(&rejected_path).await.ok();
    Ok(ParseOutcome::Published { quality })
}

/// `{stats dir}/rejected/{stats file name}` for a stats path.
fn rejected_path_for(stats_path: &Path) -> PathBuf {
    let dir = stats_path.parent().unwrap_or_else(|| Path::new("."));
    dir.join(REJECTED_DIR)
        .join(stats_path.file_name().unwrap_or_default())
}

async fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, bytes)
        .await
        .map_err(|e| format!("write tmp: {e}"))?;
    tokio::fs::rename(&tmp, path)
        .await
        .map_err(|e| format!("rename: {e}"))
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

    #[tokio::test]
    async fn quality_counts_read_each_published_stats_file() {
        let dir = std::env::temp_dir().join(format!("demo-stats-quality-{}", std::process::id()));
        let stats = dir.join("stats");
        tokio::fs::create_dir_all(stats.join(REJECTED_DIR))
            .await
            .unwrap();
        let q = |s: &str| {
            format!(r#"{{"map":"x","quality":{{"version":1,"status":"{s}","checks":[]}}}}"#)
        };
        tokio::fs::write(stats.join("a.dem.stats.json"), q("ok"))
            .await
            .unwrap();
        tokio::fs::write(stats.join("b.dem.stats.json"), q("suspect"))
            .await
            .unwrap();
        tokio::fs::write(stats.join("c.dem.stats.json"), r#"{"map":"x"}"#)
            .await
            .unwrap();
        tokio::fs::write(
            stats.join(REJECTED_DIR).join("d.dem.stats.json"),
            q("failed"),
        )
        .await
        .unwrap();
        let status = SharedStatus(Mutex::new(ScannerStatus::default()));
        update_counts(&dir.join("demos"), &stats, &status, 0).await;
        let counts = status.0.lock().unwrap().quality_counts();
        assert_eq!(counts["ok"], 1);
        assert_eq!(counts["suspect"], 1);
        assert_eq!(counts[QUALITY_UNCHECKED], 1);
        assert_eq!(counts["rejected"], 1);
        assert_eq!(status.0.lock().unwrap().parsed, 3);

        // A removed file drops out of the counts.
        tokio::fs::remove_file(stats.join("b.dem.stats.json"))
            .await
            .unwrap();
        update_counts(&dir.join("demos"), &stats, &status, 0).await;
        assert_eq!(status.0.lock().unwrap().quality_counts()["suspect"], 0);

        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    #[tokio::test]
    async fn rejections_from_another_build_are_requeued_once() {
        let dir = std::env::temp_dir().join(format!("demo-stats-requeue-{}", std::process::id()));
        let stats = dir.join("stats");
        record_rejection(&stats, "new.dem", Some("two_teams: x".to_string())).await;
        record_rejection(&stats, "gone.dem", Some("y".to_string())).await;
        record_rejection(&stats, "gone.dem", None).await;
        let mut index = load_rejections(&stats).await;
        assert_eq!(index.len(), 1);
        index.insert(
            "old.dem".to_string(),
            Rejection {
                service_version: "0.0.1".to_string(),
                ..Rejection::current("z".to_string())
            },
        );
        save_rejections(&stats, &index).await;

        let mut attempts: HashMap<String, u32> =
            [("new.dem", MAX_ATTEMPTS), ("old.dem", MAX_ATTEMPTS)]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
        let requeued = requeue_stale_rejections(&stats, &mut attempts).await;
        assert_eq!(requeued, ["old.dem"]);
        assert!(!attempts.contains_key("old.dem"), "fresh budget");
        assert_eq!(
            attempts["new.dem"], MAX_ATTEMPTS,
            "same build: stays rejected"
        );
        // Only once per build.
        assert!(requeue_stale_rejections(&stats, &mut attempts)
            .await
            .is_empty());

        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    #[test]
    fn rejected_output_lives_beside_but_not_in_the_stats_dir() {
        assert_eq!(
            rejected_path_for(Path::new("/data/stats/x.dem.stats.json")),
            Path::new("/data/stats/rejected/x.dem.stats.json")
        );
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
