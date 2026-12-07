//! Self-hosted CS2 demo stats service.
//!
//! Parses CS2 GOTV demos (`.dem` / `.dem.bz2`) with the LaihoE demoparser
//! core and serves pre-aggregated match stats JSON in the schema the gaming
//! portal consumes (see `api/crates/portal-plugins/src/games/cs2/demo_stats.rs`).

pub mod config;
pub mod http;
pub mod parse;
pub mod quality;
pub mod s3;
pub mod scanner;
pub mod schema;
pub mod telemetry;
