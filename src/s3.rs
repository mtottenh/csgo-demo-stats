//! Optional S3-compatible demo source.
//!
//! When `DEMO_STATS_S3_BUCKET` is set, each scan cycle lists the bucket
//! (under the optional prefix) and downloads any `.dem` / `.dem.bz2` objects
//! that don't yet exist locally. Credentials come from the standard AWS env
//! vars (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, ...).

use crate::config::S3Config;
use std::path::Path;
use tracing::info;

pub async fn client(cfg: &S3Config) -> Result<aws_sdk_s3::Client, String> {
    let mut loader =
        aws_config::from_env().region(aws_sdk_s3::config::Region::new(cfg.region.clone()));
    if let Some(endpoint) = &cfg.endpoint {
        loader = loader.endpoint_url(endpoint.clone());
    }
    let aws_config = loader.load().await;
    let s3_config = aws_sdk_s3::config::Builder::from(&aws_config)
        .force_path_style(cfg.endpoint.is_some())
        .build();
    Ok(aws_sdk_s3::Client::from_conf(s3_config))
}

/// Download new demo objects into `demos_dir`. Objects are keyed by file
/// name (the part after the last `/`).
pub async fn sync_new_demos(
    client: &aws_sdk_s3::Client,
    cfg: &S3Config,
    demos_dir: &Path,
) -> Result<(), String> {
    let mut continuation: Option<String> = None;
    loop {
        let mut req = client.list_objects_v2().bucket(&cfg.bucket).max_keys(1000);
        if !cfg.prefix.is_empty() {
            req = req.prefix(&cfg.prefix);
        }
        if let Some(token) = &continuation {
            req = req.continuation_token(token);
        }
        let resp = req.send().await.map_err(|e| format!("list objects: {e}"))?;

        for obj in resp.contents() {
            let Some(key) = obj.key() else { continue };
            let name = key.rsplit('/').next().unwrap_or(key);
            if !(name.ends_with(".dem") || name.ends_with(".dem.bz2")) {
                continue;
            }
            let local = demos_dir.join(name);
            if tokio::fs::try_exists(&local).await.unwrap_or(false) {
                continue;
            }
            info!("downloading s3://{}/{key}", cfg.bucket);
            let result = download(client, &cfg.bucket, key, &local).await;
            let outcome = if result.is_ok() { "ok" } else { "error" };
            metrics::counter!("portal_demo_stats_s3_fetches_total", "outcome" => outcome)
                .increment(1);
            result?;
        }

        if resp.is_truncated() == Some(true) {
            continuation = resp.next_continuation_token().map(str::to_string);
        } else {
            return Ok(());
        }
    }
}

async fn download(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    dest: &Path,
) -> Result<(), String> {
    let resp = client
        .get_object()
        .bucket(bucket)
        .key(key)
        .send()
        .await
        .map_err(|e| format!("get {key}: {e}"))?;
    let tmp = dest.with_file_name(format!(
        "{}.part",
        dest.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .map_err(|e| format!("create {}: {e}", tmp.display()))?;
    let mut body = resp.body.into_async_read();
    tokio::io::copy(&mut body, &mut file)
        .await
        .map_err(|e| format!("download {key}: {e}"))?;
    drop(file);
    tokio::fs::rename(&tmp, dest)
        .await
        .map_err(|e| format!("rename {}: {e}", dest.display()))?;
    Ok(())
}
