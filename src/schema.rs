//! Output JSON schema.
//!
//! This mirrors the portal's deserializer contract in
//! `api/crates/portal-plugins/src/games/cs2/demo_stats.rs` (Cs2DemoStats et al).
//! Field names and types must not drift from that file.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 4: `PlayerSummary.rounds_played` (per player, tick-sampled), `adr` is
/// computed over it, and players with no rounds played are omitted.
pub const SCHEMA_VERSION: i32 = 4;

/// `DemoStats::rounds_played_source` values.
pub const ROUNDS_SOURCE_SAMPLED: &str = "sampled";
pub const ROUNDS_SOURCE_PARTIAL: &str = "partial_fallback";
pub const ROUNDS_SOURCE_FALLBACK: &str = "fallback_map_total";

/// Top-level stats document served as `{demo}.dem.stats.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DemoStats {
    pub schema_version: i32,
    /// Map name, e.g. "de_inferno".
    pub map: String,
    /// RFC-3339 match date.
    pub match_date: String,
    /// Original demo file name (including `.bz2` when applicable).
    pub demo_file: String,
    /// `match_YYYYMMDD-HHMMSS_<8hexhash>` — hash is the first 8 hex chars of
    /// sha256 of the demo file name.
    pub match_id: String,
    /// Keyed by team name.
    pub teams: BTreeMap<String, TeamInfo>,
    /// Keyed by team name.
    pub final_score: BTreeMap<String, i32>,
    /// How `PlayerSummary::rounds_played` was derived: `"sampled"` (every
    /// round tick-sampled), `"partial_fallback"` (some rounds had no sample
    /// and credited every player) or `"fallback_map_total"` (no round was
    /// sampled: every player got every round, the pre-v4 behaviour).
    pub rounds_played_source: String,
    /// Number of rounds that fell back to crediting every player.
    pub rounds_played_fallback_rounds: i32,
    /// Keyed by SteamID64 (as string).
    pub player_summaries: BTreeMap<String, PlayerSummary>,
    pub rounds: Vec<RoundData>,
    /// Plausibility checks run on this parse (see `quality.rs`). Additive:
    /// schema_version 4 consumers ignore it. Absent in files written before
    /// 0.4.0. A parse with `status: "failed"` is not published as a stats
    /// file at all (it goes to `stats/rejected/`), so a served file is
    /// always `ok` or `suspect`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<QualityReport>,
}

/// Result of the parse quality checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityReport {
    /// Version of the check set / thresholds (`quality::QUALITY_VERSION`).
    pub version: i32,
    /// Worst check status: `"ok"`, `"suspect"` or `"failed"`.
    pub status: String,
    pub checks: Vec<QualityCheck>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityCheck {
    pub name: String,
    /// `status == "ok"`.
    pub passed: bool,
    /// `"ok"`, `"suspect"` or `"failed"`.
    pub status: String,
    /// Human-readable numbers behind the verdict.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamInfo {
    pub team_id: i32,
    pub team_name: String,
    /// "T" or "CT".
    pub team_side: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundData {
    /// 1-based.
    pub round_number: i32,
    pub winner_team: String,
    pub winner_side: String,
    /// Cumulative score after this round, keyed by team name.
    pub round_score: BTreeMap<String, i32>,
    /// Keyed by SteamID64 (as string).
    pub player_states: BTreeMap<String, PlayerState>,
    pub events: Vec<RoundEvent>,
    /// Keyed by SteamID64 (as string).
    pub player_stats: BTreeMap<String, RoundPlayerStats>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerState {
    pub player_id: u64,
    pub player_name: String,
    pub team: TeamInfo,
    /// Money at round start. Not derivable cheaply from the event stream, so
    /// this service always emits 0 (the field is required by the consumer).
    pub starting_money: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoundPlayerStats {
    pub kills: i32,
    pub deaths: i32,
    pub assists: i32,
    pub damage: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundEvent {
    /// Only "kill" events are emitted (the consumer treats events as
    /// optional-rich data).
    pub event_type: String,
    /// Seconds since round start.
    pub event_time: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_player_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_player_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weapon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_headshot: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlayerSummary {
    pub player_id: u64,
    pub player_name: String,
    pub team: Option<TeamInfo>,
    pub kills: i32,
    pub deaths: i32,
    pub assists: i32,
    pub headshot_kills: i32,
    pub flash_assists: i32,
    pub damage_dealt: i32,
    pub utility_damage: i32,
    /// Live (non-warmup) rounds this player took part in: rounds where their
    /// pawn was on T or CT at the round's freeze-end tick (its `round_start`
    /// tick when the demo has no `round_freeze_end`). Players with 0 are
    /// omitted from the output. Consumers treat a missing field as "every
    /// round of the map" (schema_version <= 3 output).
    pub rounds_played: i32,
    /// `damage_dealt / rounds_played` (0 when no rounds played).
    pub adr: f64,
    pub hs_percentage: f64,
    pub wallbangs: i32,
    /// Kills shot through smoke (`thrusmoke` flag on `player_death`).
    pub smoke_kills: i32,
    /// Kills the ATTACKER scored while they themselves were flash-blinded
    /// ("Blind Monk").
    pub blind_kills: i32,
    /// Kills of victims who were flash-blinded at the moment of death.
    pub blinded_kills: i32,
    pub flash_duration: f64,
    pub enemies_flashed: i32,
    pub bomb_plants: i32,
    pub bomb_defuses: i32,
    /// Kills per weapon, keyed by normalized weapon name (lowercase,
    /// `weapon_` prefix stripped, all knife variants collapsed to "knife" —
    /// see `parse::normalize_weapon_name`). Counts exactly the kills that
    /// `kills` counts (enemy kills only; team-kills and suicides excluded),
    /// so the values sum to `kills`. The consumer treats this field as
    /// serde-default, so adding it is backwards-compatible.
    #[serde(default)]
    pub weapon_kills: BTreeMap<String, i32>,
    /// Outgoing interactions keyed by target SteamID64.
    pub outgoing_interactions: BTreeMap<String, PlayerInteraction>,
    /// Incoming interactions keyed by source SteamID64.
    pub incoming_interactions: BTreeMap<String, PlayerInteraction>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlayerInteraction {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub killed: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assisted: Option<i32>,
}
