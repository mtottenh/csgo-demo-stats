//! Environment-based configuration.

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct S3Config {
    pub bucket: String,
    pub endpoint: Option<String>,
    pub region: String,
    pub prefix: String,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    pub data_dir: PathBuf,
    pub scan_interval_secs: u64,
    pub s3: Option<S3Config>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

impl Config {
    pub fn from_env() -> Self {
        let s3 = env("DEMO_STATS_S3_BUCKET").map(|bucket| S3Config {
            bucket,
            endpoint: env("DEMO_STATS_S3_ENDPOINT"),
            region: env("DEMO_STATS_S3_REGION").unwrap_or_else(|| "us-east-1".to_string()),
            prefix: env("DEMO_STATS_S3_PREFIX").unwrap_or_default(),
        });
        Config {
            port: env("DEMO_STATS_PORT")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3100),
            data_dir: PathBuf::from(
                env("DEMO_STATS_DATA_DIR").unwrap_or_else(|| "./data".to_string()),
            ),
            scan_interval_secs: env("DEMO_STATS_SCAN_INTERVAL_SECS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(60)
                .max(1),
            s3,
        }
    }

    pub fn demos_dir(&self) -> PathBuf {
        self.data_dir.join("demos")
    }

    pub fn stats_dir(&self) -> PathBuf {
        self.data_dir.join("stats")
    }
}
