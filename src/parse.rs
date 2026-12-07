//! Demo parsing and stat aggregation.
//!
//! Wraps the LaihoE demoparser core (`parser` crate) and aggregates its game
//! event stream into the portal's `DemoStats` JSON schema.

use crate::schema::*;
use ahash::{AHashMap, AHashSet};
use chrono::{DateTime, NaiveDateTime, Utc};
use demoparser::first_pass::parser_settings::{rm_user_friendly_names, ParserInputs};
use demoparser::first_pass::prop_controller::{STEAMID_ID, TICK_ID};
use demoparser::parse_demo::{DemoOutput, Parser, ParsingMode};
use demoparser::second_pass::game_events::GameEvent;
use demoparser::second_pass::parser_settings::create_huffman_lookup_table;
use demoparser::second_pass::parser_settings::PlayerEndMetaData;
use demoparser::second_pass::variants::{VarVec, Variant};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Smallest valid individual SteamID64 — anything below this is a bot/invalid.
const STEAMID64_MIN: u64 = 76561197960265728;
const TICKRATE: f64 = 64.0;

const UTILITY_WEAPONS: &[&str] = &[
    "hegrenade",
    "molotov",
    "inferno",
    "incgrenade",
    "firebomb",
    "flashbang",
    "smokegrenade",
    "decoy",
];

// ---------------------------------------------------------------------------
// Variant helpers — tolerant of the exact numeric type the parser used.
// ---------------------------------------------------------------------------

fn field<'a>(ev: &'a GameEvent, name: &str) -> Option<&'a Variant> {
    ev.fields
        .iter()
        .find(|f| f.name == name)
        .and_then(|f| f.data.as_ref())
}

fn field_u64(ev: &GameEvent, name: &str) -> Option<u64> {
    match field(ev, name)? {
        Variant::U64(v) => Some(*v),
        Variant::U32(v) => Some(u64::from(*v)),
        Variant::I32(v) if *v >= 0 => Some(*v as u64),
        Variant::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn field_i32(ev: &GameEvent, name: &str) -> Option<i32> {
    match field(ev, name)? {
        Variant::I32(v) => Some(*v),
        Variant::U32(v) => i32::try_from(*v).ok(),
        Variant::U64(v) => i32::try_from(*v).ok(),
        Variant::Bool(b) => Some(i32::from(*b)),
        Variant::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn field_f64(ev: &GameEvent, name: &str) -> Option<f64> {
    match field(ev, name)? {
        Variant::F32(v) => Some(f64::from(*v)),
        Variant::I32(v) => Some(f64::from(*v)),
        Variant::U32(v) => Some(f64::from(*v)),
        Variant::U64(v) => Some(*v as f64),
        _ => None,
    }
}

fn field_bool(ev: &GameEvent, name: &str) -> Option<bool> {
    match field(ev, name)? {
        Variant::Bool(b) => Some(*b),
        Variant::I32(v) => Some(*v != 0),
        Variant::U32(v) => Some(*v != 0),
        _ => None,
    }
}

fn field_str(ev: &GameEvent, name: &str) -> Option<String> {
    match field(ev, name)? {
        Variant::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn is_warmup(ev: &GameEvent) -> bool {
    field_bool(ev, "is_warmup_period").unwrap_or(false)
}

/// Steam ID of the player behind an event prefix ("user", "attacker", ...),
/// filtered to real (non-bot) accounts we know about.
fn prefixed_steamid(ev: &GameEvent, prefix: &str) -> Option<u64> {
    let sid = field_u64(ev, &format!("{prefix}_steamid"))?;
    (sid >= STEAMID64_MIN).then_some(sid)
}

/// Engine team number (2 = T, 3 = CT) for an event prefix.
fn prefixed_team_num(ev: &GameEvent, prefix: &str) -> Option<i32> {
    let n = field_i32(ev, &format!("{prefix}_team_num"))?;
    (n == 2 || n == 3).then_some(n)
}

// ---------------------------------------------------------------------------
// Filename helpers
// ---------------------------------------------------------------------------

/// Extract `(team_A, team_B)` names from filenames containing
/// `team_A_vs_team_B` (e.g. `..._team_Zan_vs_team_Maxymimi.dem.bz2`).
pub fn team_names_from_filename(file_name: &str) -> Option<(String, String)> {
    let base = file_name.trim_end_matches(".bz2").trim_end_matches(".dem");
    let vs_pos = base.rfind("_vs_team_")?;
    let (left, right) = base.split_at(vs_pos);
    let second = format!("team_{}", &right["_vs_team_".len()..]);
    let first_start = left.rfind("team_")?;
    let first = left[first_start..].to_string();
    if first == "team_" || second == "team_" {
        return None;
    }
    Some((first, second))
}

/// Extract a match datetime from a `YYYY-MM-DD_HH-MM-SS...` filename prefix.
pub fn date_from_filename(file_name: &str) -> Option<DateTime<Utc>> {
    if file_name.len() < 19 {
        return None;
    }
    NaiveDateTime::parse_from_str(&file_name[..19], "%Y-%m-%d_%H-%M-%S")
        .ok()
        .map(|dt| dt.and_utc())
}

pub fn match_id_for(file_name: &str, match_date: &DateTime<Utc>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(file_name.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("match_{}_{}", match_date.format("%Y%m%d-%H%M%S"), hex)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

// ---------------------------------------------------------------------------
// Weapon-name normalization
// ---------------------------------------------------------------------------

/// Normalize a raw `player_death` weapon string into an award-friendly key:
/// lowercase, `weapon_` prefix stripped, and every knife variant collapsed to
/// `"knife"` (stock knives `knife`/`knife_t`/`knife_ct` as well as cosmetic
/// ones like `knife_karambit` or `knife_butterfly`; `bayonet` is the one
/// cosmetic knife whose name carries no `knife` prefix).
pub fn normalize_weapon_name(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let name = lower.strip_prefix("weapon_").unwrap_or(&lower);
    if name == "bayonet" || name.starts_with("knife") {
        return "knife".to_string();
    }
    name.to_string()
}

// ---------------------------------------------------------------------------
// Flash-blind tracking
// ---------------------------------------------------------------------------

/// Per-player flash-blind windows, built from `player_blind` events.
///
/// A `player_blind` event says its `user` is blinded for `blind_duration`
/// seconds starting at the event tick. Overlapping flashes keep whichever
/// window ends latest, so a short pop-flash never truncates an earlier full
/// blind. A player counts as blind strictly before the window's end tick.
///
/// Only the expiry tick is stored: events are consumed in tick order, so
/// `is_blind` is never queried for ticks before the recording flash.
#[derive(Default)]
struct BlindTracker {
    until_tick: AHashMap<u64, f64>,
}

impl BlindTracker {
    fn record(&mut self, sid: u64, tick: i32, duration_secs: f64) {
        let until = f64::from(tick) + duration_secs * TICKRATE;
        let slot = self.until_tick.entry(sid).or_insert(0.0);
        if until > *slot {
            *slot = until;
        }
    }

    fn is_blind(&self, sid: u64, tick: i32) -> bool {
        self.until_tick
            .get(&sid)
            .is_some_and(|&t| t > f64::from(tick))
    }
}

/// Record a `player_blind` event's window for its (real-player) victim.
fn record_blind_event(blind: &mut BlindTracker, ev: &GameEvent) {
    if let Some(v) = prefixed_steamid(ev, "user") {
        let duration = field_f64(ev, "blind_duration").unwrap_or(0.0);
        blind.record(v, ev.tick, duration);
    }
}

/// Whether the ATTACKER of a `player_death` was flash-blinded at the kill.
///
/// Prefers the engine's own `attackerblind` flag on the event (authoritative);
/// falls back to the attacker's tracked blind window for demos whose event
/// descriptor lacks that field.
fn attacker_was_blind(ev: &GameEvent, blind: &BlindTracker, attacker: u64) -> bool {
    field_bool(ev, "attackerblind").unwrap_or_else(|| blind.is_blind(attacker, ev.tick))
}

// ---------------------------------------------------------------------------
// Aggregation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    T,
    Ct,
}

impl Side {
    fn as_str(self) -> &'static str {
        match self {
            Side::T => "T",
            Side::Ct => "CT",
        }
    }
    fn from_team_num(n: i32) -> Option<Side> {
        match n {
            2 => Some(Side::T),
            3 => Some(Side::Ct),
            _ => None,
        }
    }
    fn from_str(s: &str) -> Option<Side> {
        match s {
            "T" => Some(Side::T),
            "CT" => Some(Side::Ct),
            _ => None,
        }
    }
    fn flip(self) -> Side {
        match self {
            Side::T => Side::Ct,
            Side::Ct => Side::T,
        }
    }
}

struct RegisteredPlayer {
    name: String,
    /// 0 or 1 — index into the two team groups.
    group: usize,
}

/// Parse a (decompressed) demo and aggregate stats.
///
/// * `demo_bytes` — raw `.dem` contents.
/// * `original_file_name` — the demo's original file name including `.bz2`
///   when applicable (used for team names, match date and match id).
/// * `fallback_date` — used when the filename carries no timestamp
///   (typically the file's mtime).
///
/// Two parser passes: the first collects the game-event stream; the second
/// samples every player's `team_num` at one tick per live round (see
/// [`LiveRound::sample_tick`]) so `rounds_played` counts the rounds each player
/// was actually on a team for. The parser cannot collect tick data and game
/// events in one pass, and the sample ticks are only known from the events.
pub fn parse_demo_stats(
    demo_bytes: &[u8],
    original_file_name: &str,
    fallback_date: DateTime<Utc>,
) -> Result<DemoStats, String> {
    let huf = create_huffman_lookup_table();
    let output = parse_events(demo_bytes, &huf)?;

    let map_name = output
        .header
        .as_ref()
        .and_then(|h| h.get("map_name").cloned())
        .unwrap_or_else(|| "unknown".to_string());

    let mut events: Vec<&GameEvent> = output.game_events.iter().collect();
    events.sort_by_key(|e| e.tick);
    let rounds = live_rounds(&events)?;

    let mut sample_ticks: Vec<i32> = rounds.iter().filter_map(|r| r.sample_tick).collect();
    sample_ticks.sort_unstable();
    sample_ticks.dedup();
    let on_team = if sample_ticks.is_empty() {
        OnTeamSamples::default()
    } else {
        match sample_on_team(demo_bytes, &huf, &sample_ticks) {
            Ok(samples) => samples,
            Err(e) => {
                // Degrade to the pre-0.3 behaviour (every registered player
                // credited with every round) rather than failing the demo.
                tracing::warn!(
                    "{original_file_name}: per-round team sampling failed, \
                     crediting every player with every round: {e}"
                );
                OnTeamSamples::default()
            }
        }
    };

    let (mut stats, engine) = aggregate(
        map_name,
        &output.player_md,
        &events,
        &rounds,
        &on_team,
        original_file_name,
        fallback_date,
    )?;
    stats.quality = Some(crate::quality::assess(&stats, engine.as_ref()));
    Ok(stats)
}

/// First pass: the game-event stream (with `team_num` attached to each
/// event's players) plus end-of-match player metadata.
fn parse_events(demo_bytes: &[u8], huf: &[(u8, u8)]) -> Result<DemoOutput, String> {
    // The parser core wants REAL prop names (e.g. "CCSPlayerPawn.m_iTeamNum");
    // rm_user_friendly_names translates the friendly names ("team_num"), and
    // real_name_to_og_name maps them back so event fields keep the friendly
    // names (mirrors what the demoparser2 language bindings do).
    let friendly_player_props = vec!["team_num".to_string()];
    let friendly_other_props = vec![
        "total_rounds_played".to_string(),
        "is_warmup_period".to_string(),
        "round_start_time".to_string(),
        "game_time".to_string(),
        // Team entity props: every event gets `t_<name>` / `ct_<name>`.
        "team_rounds_total".to_string(),
        "team_surrendered".to_string(),
    ];
    let real_player_props = rm_user_friendly_names(&friendly_player_props)
        .map_err(|e| format!("bad player prop name: {e:?}"))?;
    let real_other_props = rm_user_friendly_names(&friendly_other_props)
        .map_err(|e| format!("bad other prop name: {e:?}"))?;
    let mut real_name_to_og_name = AHashMap::default();
    for (real, friendly) in real_player_props.iter().zip(&friendly_player_props) {
        real_name_to_og_name.insert(real.clone(), friendly.clone());
    }
    for (real, friendly) in real_other_props.iter().zip(&friendly_other_props) {
        real_name_to_og_name.insert(real.clone(), friendly.clone());
    }

    let huf = huf.to_vec();
    let settings = ParserInputs {
        wanted_player_props: real_player_props,
        wanted_events: vec![
            "player_death".to_string(),
            "player_hurt".to_string(),
            "player_blind".to_string(),
            "bomb_planted".to_string(),
            "bomb_defused".to_string(),
            "round_start".to_string(),
            "round_freeze_end".to_string(),
            "round_end".to_string(),
        ],
        wanted_other_props: real_other_props,
        wanted_players: vec![],
        wanted_ticks: vec![],
        wanted_prop_states: AHashMap::default(),
        real_name_to_og_name,
        parse_ents: true,
        parse_projectiles: false,
        parse_grenades: false,
        only_header: false,
        list_props: false,
        only_convars: false,
        order_by_steamid: false,
        fallback_bytes: None,
        huffman_lookup_table: &huf,
    };
    let mut parser = Parser::new(settings, ParsingMode::Normal);
    parser
        .parse_demo(demo_bytes)
        .map_err(|e| format!("demo parse failed: {e:?}"))
}

/// Steam IDs (real players only) whose pawn was on T or CT, per sampled tick.
type OnTeamSamples = AHashMap<i32, AHashSet<u64>>;

/// Second pass: every player's `team_num` at exactly `ticks`, reduced to the
/// set of real players on T (2) or CT (3) at each tick.
///
/// `team_num` is the PAWN's `m_iTeamNum`; a player who has disconnected has
/// no pawn, so reads as absent rather than as their last team.
fn sample_on_team(
    demo_bytes: &[u8],
    huf: &[(u8, u8)],
    ticks: &[i32],
) -> Result<OnTeamSamples, String> {
    let friendly = vec!["team_num".to_string()];
    let real =
        rm_user_friendly_names(&friendly).map_err(|e| format!("bad player prop name: {e:?}"))?;
    let team_prop_name = real
        .first()
        .cloned()
        .ok_or_else(|| "team_num did not resolve to a prop".to_string())?;
    let mut real_name_to_og_name = AHashMap::default();
    real_name_to_og_name.insert(team_prop_name.clone(), "team_num".to_string());

    let huf = huf.to_vec();
    let settings = ParserInputs {
        wanted_player_props: real,
        // No events: the parser only collects tick rows when none are wanted.
        wanted_events: vec![],
        wanted_other_props: vec![],
        wanted_players: vec![],
        wanted_ticks: ticks.to_vec(),
        wanted_prop_states: AHashMap::default(),
        real_name_to_og_name,
        parse_ents: true,
        parse_projectiles: false,
        parse_grenades: false,
        only_header: false,
        list_props: false,
        only_convars: false,
        order_by_steamid: false,
        fallback_bytes: None,
        huffman_lookup_table: &huf,
    };
    let mut parser = Parser::new(settings, ParsingMode::Normal);
    let output = parser
        .parse_demo(demo_bytes)
        .map_err(|e| format!("tick sample parse failed: {e:?}"))?;

    let team_id = output
        .prop_controller
        .prop_infos
        .iter()
        .find(|p| p.prop_name == team_prop_name || p.prop_friendly_name == "team_num")
        .map(|p| p.id)
        .ok_or_else(|| "team_num column missing from tick output".to_string())?;
    let column = |id: u32| -> Result<&VarVec, String> {
        output
            .df
            .get(&id)
            .and_then(|c| c.data.as_ref())
            .ok_or_else(|| format!("prop column {id} missing from tick output"))
    };
    let (ticks_col, sids_col, teams_col) =
        match (column(TICK_ID)?, column(STEAMID_ID)?, column(team_id)?) {
            (VarVec::I32(t), VarVec::U64(s), team) => (t, s, team),
            _ => return Err("unexpected tick/steamid column types".to_string()),
        };
    let team_at = |i: usize| -> Option<i64> {
        match teams_col {
            VarVec::I32(v) => v.get(i).copied().flatten().map(i64::from),
            VarVec::U32(v) => v.get(i).copied().flatten().map(i64::from),
            VarVec::U64(v) => v
                .get(i)
                .copied()
                .flatten()
                .and_then(|x| i64::try_from(x).ok()),
            _ => None,
        }
    };

    let mut samples = OnTeamSamples::default();
    for (i, (tick, sid)) in ticks_col.iter().zip(sids_col).enumerate() {
        let (Some(tick), Some(sid)) = (*tick, *sid) else {
            continue;
        };
        // Every wanted tick gets an entry, so a tick with players but none on
        // a team is distinguishable from a tick the parser never produced.
        let on_team = samples.entry(tick).or_default();
        if sid >= STEAMID64_MIN && matches!(team_at(i), Some(2 | 3)) {
            on_team.insert(sid);
        }
    }
    Ok(samples)
}

/// The engine's view of the result at the end of the last live round, for
/// the quality checks.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineFinal {
    /// Team score (CCSTeam.m_iScore) keyed by our team name.
    pub score: BTreeMap<String, i32>,
    /// Either team's m_bSurrendered.
    pub surrendered: bool,
}

/// One live (non-warmup) round, in order.
#[derive(Debug, Clone, PartialEq)]
struct LiveRound {
    /// Tick of the round's (non-warmup) `round_end`.
    end_tick: i32,
    winner: Side,
    /// Tick of the round's `round_start` (event_time fallback); falls back to
    /// the previous round's end tick (0 for the first round).
    start_tick: i32,
    /// Tick of the FIRST non-warmup `round_start` in the round's window,
    /// else the previous round's end tick. Events before it (after the
    /// previous `round_end`) still carry the previous round's teams: a
    /// halftime / overtime side swap happens at the first restart. A
    /// mid-round backup restore or `mp_restartgame` adds further
    /// `round_start`s to the same window (the parser emits `round_end` only
    /// when the round counter advances); those come after the swap, so the
    /// boundary must be the first one, not `start_tick`.
    teams_from_tick: i32,
    /// Tick at which the players taking part in the round are sampled: the
    /// round's last non-warmup `round_freeze_end`, else its `round_start`.
    /// `None` when the round has neither event (then everyone is credited).
    sample_tick: Option<i32>,
}

/// Live rounds from the (tick-sorted) event stream.
///
/// The parser synthesizes `round_end` events (winner = "T"/"CT"); warmup
/// restarts either carry no winner or are flagged as warmup. A round's window
/// is `(previous round end, this round end]`.
fn live_rounds(events: &[&GameEvent]) -> Result<Vec<LiveRound>, String> {
    let round_ends: Vec<(i32, Side)> = events
        .iter()
        .filter(|e| e.name == "round_end" && !is_warmup(e))
        .filter_map(|e| {
            let side = Side::from_str(&field_str(e, "winner")?)?;
            Some((e.tick, side))
        })
        .collect();
    if round_ends.is_empty() {
        return Err("no completed rounds found in demo".to_string());
    }
    let ticks_of = |name: &str| -> Vec<i32> {
        events
            .iter()
            .filter(|e| e.name == name && !is_warmup(e))
            .map(|e| e.tick)
            .collect()
    };
    let round_start_ticks = ticks_of("round_start");
    let freeze_end_ticks = ticks_of("round_freeze_end");

    let mut prev_end: Option<i32> = None;
    let mut rounds = Vec::with_capacity(round_ends.len());
    for (end_tick, winner) in round_ends {
        let lo = prev_end.unwrap_or(i32::MIN);
        let in_window = |t: &i32| *t > lo && *t <= end_tick;
        let start = round_start_ticks.iter().copied().rfind(in_window);
        let first_start = round_start_ticks.iter().copied().find(in_window);
        let freeze_end = freeze_end_ticks.iter().copied().rfind(in_window);
        rounds.push(LiveRound {
            end_tick,
            winner,
            start_tick: start.unwrap_or(prev_end.unwrap_or(0)),
            teams_from_tick: first_start.unwrap_or(prev_end.unwrap_or(0)),
            sample_tick: freeze_end.or(start),
        });
        prev_end = Some(end_tick);
    }
    Ok(rounds)
}

/// Rounds each registered player took part in, plus how many rounds fell
/// back to crediting everyone.
///
/// A round counts for a player when they were on T or CT at the round's
/// sample tick, OR when they appear on T/CT in a live hurt / death / blind
/// event inside the round (`active`, as `(round index, steamid)`): someone who
/// joined just after freeze end (within `mp_join_grace_time`) and played is
/// never dropped. A round with no usable sample (no sample tick, or the tick
/// missing / empty in `on_team`) credits every registered player — the
/// pre-0.3 behaviour — so a sampling gap never drops a real player; such
/// rounds are counted in the second return value.
fn rounds_played_per_player(
    rounds: &[LiveRound],
    on_team: &OnTeamSamples,
    active: &AHashSet<(usize, u64)>,
    registered: impl IntoIterator<Item = u64>,
) -> (AHashMap<u64, i32>, usize) {
    let mut played: AHashMap<u64, i32> = registered.into_iter().map(|sid| (sid, 0)).collect();
    let mut fallback_rounds = 0;
    for (idx, round) in rounds.iter().enumerate() {
        let present = round
            .sample_tick
            .and_then(|t| on_team.get(&t))
            .filter(|set| !set.is_empty());
        if present.is_none() {
            fallback_rounds += 1;
        }
        for (sid, n) in played.iter_mut() {
            if present.is_none_or(|set| set.contains(sid)) || active.contains(&(idx, *sid)) {
                *n += 1;
            }
        }
    }
    (played, fallback_rounds)
}

/// `DemoStats::rounds_played_source` for a demo of `n_rounds` rounds of which
/// `fallback_rounds` credited every player.
fn rounds_played_source(n_rounds: usize, fallback_rounds: usize) -> &'static str {
    if fallback_rounds == 0 {
        ROUNDS_SOURCE_SAMPLED
    } else if fallback_rounds >= n_rounds {
        ROUNDS_SOURCE_FALLBACK
    } else {
        ROUNDS_SOURCE_PARTIAL
    }
}

/// Partition the players mentioned in live events into two teams (groups 0
/// and 1) from `(round, steamid, side)` mentions.
///
/// Two players on the same side of a round are evidence for "same team"
/// (+1 per round), on opposite sides for "opponents" (-1 per round). Players
/// are placed greedily, most-evidenced first, starting from the most
/// mentioned player, then each player is re-checked against everyone else
/// until stable. For consistent mentions this is exactly the split into the
/// two connected sets of teammates; unlike a plain union of same-side
/// buckets, a stray inconsistent mention (a player read on the wrong side of
/// a round) is outvoted instead of merging both teams into one.
///
/// Players with no evidence relative to anyone else are left out (the caller
/// attaches them by end-of-match team). Deterministic: ties break on the
/// smallest SteamID.
fn split_teams(mentions: &[(usize, u64, Side)]) -> AHashMap<u64, usize> {
    let mut buckets: BTreeMap<(usize, bool), Vec<u64>> = BTreeMap::new();
    for &(round, sid, side) in mentions {
        buckets
            .entry((round, side == Side::Ct))
            .or_default()
            .push(sid);
    }
    for b in buckets.values_mut() {
        b.sort_unstable();
        b.dedup();
    }
    let mut sids: Vec<u64> = mentions.iter().map(|m| m.1).collect();
    sids.sort_unstable();
    sids.dedup();
    let n = sids.len();
    let idx: AHashMap<u64, usize> = sids.iter().enumerate().map(|(i, &s)| (s, i)).collect();

    // Pairwise affinity and per-player number of mentioned rounds.
    let mut w = vec![0i32; n * n];
    let mut rounds_seen: AHashSet<(usize, usize)> = AHashSet::default();
    for (&(round, ct), members) in &buckets {
        for (k, &a) in members.iter().enumerate() {
            let ia = idx[&a];
            rounds_seen.insert((round, ia));
            for &b in &members[k + 1..] {
                let ib = idx[&b];
                w[ia * n + ib] += 1;
                w[ib * n + ia] += 1;
            }
            // Opponents: the other side of the same round (count each pair
            // once, from the CT bucket).
            if ct {
                if let Some(other) = buckets.get(&(round, false)) {
                    for &b in other {
                        let ib = idx[&b];
                        if ib != ia {
                            w[ia * n + ib] -= 1;
                            w[ib * n + ia] -= 1;
                        }
                    }
                }
            }
        }
    }
    let mut weight = vec![0usize; n];
    for &(_, i) in &rounds_seen {
        weight[i] += 1;
    }

    // +1 = group 0, -1 = group 1, 0 = unplaced.
    let mut sign = vec![0i32; n];
    let pull = |sign: &[i32], u: usize| -> i32 {
        (0..n)
            .filter(|&a| a != u)
            .map(|a| w[u * n + a] * sign[a])
            .sum()
    };
    let Some(seed) = (0..n).max_by_key(|&i| (weight[i], std::cmp::Reverse(i))) else {
        return AHashMap::default();
    };
    sign[seed] = 1;
    loop {
        let best = (0..n)
            .filter(|&u| sign[u] == 0)
            .map(|u| (u, pull(&sign, u)))
            .filter(|&(_, p)| p != 0)
            .max_by_key(|&(u, p)| (p.abs(), std::cmp::Reverse(u)));
        let Some((u, p)) = best else { break };
        sign[u] = p.signum();
    }
    // Local refinement: move any player whose evidence now points the other
    // way. Bounded; consistent input never moves anyone.
    for _ in 0..n.max(1) {
        let mut changed = false;
        for u in 0..n {
            if sign[u] == 0 {
                continue;
            }
            let p = pull(&sign, u);
            if p != 0 && p.signum() != sign[u] {
                sign[u] = p.signum();
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    sids.iter()
        .enumerate()
        .filter(|&(i, _)| sign[i] != 0)
        .map(|(i, &sid)| (sid, if sign[i] > 0 { 0 } else { 1 }))
        .collect()
}

fn aggregate(
    map_name: String,
    player_md: &[PlayerEndMetaData],
    events: &[&GameEvent],
    live: &[LiveRound],
    on_team: &OnTeamSamples,
    original_file_name: &str,
    fallback_date: DateTime<Utc>,
) -> Result<(DemoStats, Option<EngineFinal>), String> {
    // ---- Player registry (from end-of-match metadata) --------------------
    // group 0 = CT at match end (engine team 3), group 1 = T at match end.
    let mut end_team: AHashMap<u64, i32> = AHashMap::default();
    let mut names: AHashMap<u64, String> = AHashMap::default();
    for md in player_md {
        let Some(sid) = md.steamid else { continue };
        if sid < STEAMID64_MIN {
            continue;
        }
        if let Some(n) = &md.name {
            names.entry(sid).or_insert_with(|| n.clone());
        }
        if let Some(t) = md.team_number {
            if t == 2 || t == 3 {
                end_team.insert(sid, t);
            }
        }
    }

    // Recover names for players that miss end-of-match metadata.
    for ev in events {
        for prefix in ["user", "attacker", "assister"] {
            if let Some(sid) = prefixed_steamid(ev, prefix) {
                if let Some(n) = field_str(ev, &format!("{prefix}_name")) {
                    names.entry(sid).or_insert(n);
                }
            }
        }
    }

    // ---- Round boundaries -------------------------------------------------
    if live.is_empty() {
        return Err("no completed rounds found in demo".to_string());
    }
    let end_ticks: Vec<i32> = live.iter().map(|r| r.end_tick).collect();
    let n_rounds = live.len();

    // Round index for an event tick: first round whose end tick >= tick.
    let round_of = |tick: i32| -> Option<usize> {
        let idx = end_ticks.partition_point(|&t| t < tick);
        (idx < n_rounds).then_some(idx)
    };
    // Tick the round started at (for event_time fallback).
    let start_tick_of = |round_idx: usize| -> i32 { live[round_idx].start_tick };

    // Round whose team assignment an event's `team_num` reflects. An event
    // between a round's `round_end` and the next `round_start` (exit frags,
    // a flash popping after the round was decided, bomb-explosion deaths)
    // falls in the NEXT round's window, but the teams are still the ones of
    // the round that just ended: the side swap at halftime / in overtime
    // happens at the restart, i.e. at the next `round_start`. Attributing
    // such an event's team_num to the next round put one player on both
    // sides of a post-swap round and merged both teams into one.
    let team_round_of = |tick: i32| -> Option<usize> {
        let idx = round_of(tick)?;
        Some(if idx > 0 && tick < live[idx].teams_from_tick {
            idx - 1
        } else {
            idx
        })
    };

    // ---- Team grouping ----------------------------------------------------
    // Sides swap at halftime (and in OT), so a player's absolute team number
    // is only meaningful within a round. Players sharing a (round, side)
    // bucket are teammates and players on opposite sides of a round are
    // opponents; `split_teams` partitions on that evidence by weight, so one
    // inconsistent mention cannot merge the teams. Teammates stay teammates
    // across side swaps, and players who left mid-match still group
    // correctly. The mentions also feed the per-round side vote below.
    let mut mentions: Vec<(usize, u64, Side)> = Vec::new(); // (round, steamid, side)
    for ev in events {
        if is_warmup(ev)
            || !matches!(
                ev.name.as_str(),
                "player_death" | "player_hurt" | "player_blind"
            )
        {
            continue;
        }
        let Some(round_idx) = team_round_of(ev.tick) else {
            continue;
        };
        for prefix in ["user", "attacker", "assister"] {
            let (Some(sid), Some(team_num)) =
                (prefixed_steamid(ev, prefix), prefixed_team_num(ev, prefix))
            else {
                continue;
            };
            if let Some(side) = Side::from_team_num(team_num) {
                mentions.push((round_idx, sid, side));
            }
        }
    }

    let split = split_teams(&mentions);
    let group_of: AHashMap<u64, usize> = if split.is_empty() {
        // No usable events (degenerate demo): group by end-of-match team.
        end_team
            .iter()
            .map(|(&sid, &t)| (sid, if t == 3 { 0 } else { 1 }))
            .collect()
    } else {
        let sids: Vec<u64> = {
            let mut s: Vec<u64> = end_team
                .keys()
                .copied()
                .chain(mentions.iter().map(|m| m.1))
                .collect();
            s.sort_unstable();
            s.dedup();
            s
        };
        // Majority end-of-match team number of a group (for attaching
        // players the events could not place).
        let majority_end_team = |group: usize| -> Option<i32> {
            let (mut two, mut three) = (0, 0);
            for (sid, _) in split.iter().filter(|(_, &g)| g == group) {
                match end_team.get(sid) {
                    Some(2) => two += 1,
                    Some(3) => three += 1,
                    _ => {}
                }
            }
            match two.cmp(&three) {
                std::cmp::Ordering::Greater => Some(2),
                std::cmp::Ordering::Less => Some(3),
                std::cmp::Ordering::Equal => None,
            }
        };
        let maj = [majority_end_team(0), majority_end_team(1)];

        let mut group_of = AHashMap::default();
        let mut group_sizes = [0usize, 0usize];
        for (_, &g) in split.iter() {
            group_sizes[g] += 1;
        }
        for &sid in &sids {
            if let Some(&g) = split.get(&sid) {
                group_of.insert(sid, g);
                continue;
            }
            // Event-less player: attach via end-of-match team majority,
            // falling back to the smaller group.
            let et = end_team.get(&sid).copied();
            let group = if et.is_some() && et == maj[0] {
                0
            } else if et.is_some() && et == maj[1] {
                1
            } else if group_sizes[0] <= group_sizes[1] {
                0
            } else {
                1
            };
            group_sizes[group] += 1;
            group_of.insert(sid, group);
        }
        group_of
    };

    let players: AHashMap<u64, RegisteredPlayer> = group_of
        .iter()
        .map(|(&sid, &group)| {
            (
                sid,
                RegisteredPlayer {
                    name: names.get(&sid).cloned().unwrap_or_else(|| sid.to_string()),
                    group,
                },
            )
        })
        .collect();
    if players.is_empty() {
        return Err("no players found in demo".to_string());
    }

    // ---- Per-round side of group 0 (majority vote from event team_nums) ---
    let mut side_votes: Vec<[i32; 2]> = vec![[0, 0]; n_rounds]; // [ct, t] votes for group 0
    for &(round_idx, sid, side) in &mentions {
        let Some(p) = players.get(&sid) else { continue };
        // Record what side group 0 is implied to be on.
        let group0_side = if p.group == 0 { side } else { side.flip() };
        match group0_side {
            Side::Ct => side_votes[round_idx][0] += 1,
            Side::T => side_votes[round_idx][1] += 1,
        }
    }
    let mut group0_side: Vec<Option<Side>> = side_votes
        .iter()
        .map(|[ct, t]| {
            if ct + t == 0 {
                None
            } else if ct >= t {
                Some(Side::Ct)
            } else {
                Some(Side::T)
            }
        })
        .collect();
    // Fill event-less rounds (extremely rare) from the nearest known round.
    let mut last: Option<Side> = None;
    for slot in group0_side.iter_mut() {
        match slot {
            Some(s) => last = Some(*s),
            None => *slot = last,
        }
    }
    let mut next: Option<Side> = None;
    for slot in group0_side.iter_mut().rev() {
        match slot {
            Some(s) => next = Some(*s),
            None => *slot = next,
        }
    }
    let group0_side: Vec<Side> = group0_side
        .into_iter()
        .map(|s| s.unwrap_or(Side::Ct))
        .collect();
    let side_of_group = |group: usize, round_idx: usize| -> Side {
        if group == 0 {
            group0_side[round_idx]
        } else {
            group0_side[round_idx].flip()
        }
    };

    // ---- Team identities --------------------------------------------------
    // team_id 1 = the group that started the match on CT (matches the output
    // of the legacy service this replaces); with a `team_X_vs_team_Y`
    // filename, team_id 1 additionally takes the first name.
    let group_of_team1: usize = if group0_side[0] == Side::Ct { 0 } else { 1 };
    // Identical names (`team_X_vs_team_X`) would collapse both teams into
    // one key of `teams` / `final_score`: use the generic names instead.
    let (team1_name, team2_name) = match team_names_from_filename(original_file_name) {
        Some((a, b)) if a != b => (a, b),
        _ => ("team_1".to_string(), "team_2".to_string()),
    };
    // team_by_group[group] -> (team_id, name)
    let team_of_group = |group: usize| -> (i32, &str) {
        if group == group_of_team1 {
            (1, team1_name.as_str())
        } else {
            (2, team2_name.as_str())
        }
    };
    let team_info_of_group = |group: usize| -> TeamInfo {
        let (team_id, name) = team_of_group(group);
        TeamInfo {
            team_id,
            team_name: name.to_string(),
            // Side the team started the match on (round 1).
            team_side: side_of_group(group, 0).as_str().to_string(),
        }
    };
    let mut teams = BTreeMap::new();
    for group in [0, 1] {
        let info = team_info_of_group(group);
        teams.insert(info.team_name.clone(), info);
    }

    // ---- Aggregation state ------------------------------------------------
    let mut summaries: AHashMap<u64, PlayerSummary> = players
        .iter()
        .map(|(&sid, p)| {
            (
                sid,
                PlayerSummary {
                    player_id: sid,
                    player_name: p.name.clone(),
                    team: Some(team_info_of_group(p.group)),
                    ..Default::default()
                },
            )
        })
        .collect();
    let mut round_stats: Vec<AHashMap<u64, RoundPlayerStats>> = vec![AHashMap::default(); n_rounds];
    let mut round_events: Vec<Vec<RoundEvent>> = vec![Vec::new(); n_rounds];
    // Flash-blind windows per player, for blind_kills / blinded_kills.
    let mut blind = BlindTracker::default();
    // Remaining health per player within the current round; used to cap
    // player_hurt's raw dmg_health (which is uncapped — an AWP kill can
    // report 400+) at the victim's actual remaining health.
    let mut health_left: AHashMap<u64, i32> = AHashMap::default();
    let mut health_round: Option<usize> = None;

    let enemies = |a: u64, b: u64| -> bool {
        match (players.get(&a), players.get(&b)) {
            (Some(pa), Some(pb)) => pa.group != pb.group,
            _ => false,
        }
    };

    for ev in events {
        if is_warmup(ev) {
            continue;
        }
        // Same rule as the team grouping: an event between a round_end and
        // the next round's first round_start (exit frag, late flash, bomb
        // death) belongs to the round that just ended. Crediting it to the
        // next round gave that round an extra kill/death and started its
        // health tracking from the gap damage instead of 100.
        let Some(round_idx) = team_round_of(ev.tick) else {
            continue;
        };
        if health_round != Some(round_idx) {
            health_left.clear();
            health_round = Some(round_idx);
        }
        match ev.name.as_str() {
            "player_death" => {
                let victim = prefixed_steamid(ev, "user");
                let attacker = prefixed_steamid(ev, "attacker");
                let assister = prefixed_steamid(ev, "assister");
                let weapon = field_str(ev, "weapon");
                let headshot = field_bool(ev, "headshot").unwrap_or(false);

                if let Some(v) = victim {
                    if let Some(s) = summaries.get_mut(&v) {
                        s.deaths += 1;
                        round_stats[round_idx].entry(v).or_default().deaths += 1;
                    }
                }
                if let (Some(a), Some(v)) = (attacker, victim) {
                    // This branch counts a "kill": suicides (a == v) and
                    // team-kills (!enemies) are excluded from `kills`, and
                    // weapon_kills / smoke / blind stats below mirror exactly
                    // that treatment.
                    if a != v && enemies(a, v) {
                        // blinded_kills: the VICTIM was flash-blinded at the
                        // moment of death. player_death carries no victim-blind
                        // flag, so this is always derived from the tracked
                        // player_blind windows.
                        let victim_blind = blind.is_blind(v, ev.tick);
                        if let Some(s) = summaries.get_mut(&a) {
                            s.kills += 1;
                            // Per-weapon kill counts, normalized ("weapon_"
                            // prefix stripped, knives unified). A missing
                            // weapon name (not observed in practice) counts as
                            // "unknown" so the values always sum to `kills`.
                            *s.weapon_kills
                                .entry(normalize_weapon_name(
                                    weapon.as_deref().unwrap_or("unknown"),
                                ))
                                .or_insert(0) += 1;
                            if headshot {
                                s.headshot_kills += 1;
                            }
                            if field_i32(ev, "penetrated").unwrap_or(0) > 0 {
                                s.wallbangs += 1;
                            }
                            // smoke_kills: the engine sets `thrusmoke` on
                            // player_death (event fields are decoded from the
                            // demo's own event descriptor — see demoparser
                            // second_pass/game_events.rs — and this field is
                            // confirmed populated in real CS2 demos).
                            if field_bool(ev, "thrusmoke").unwrap_or(false) {
                                s.smoke_kills += 1;
                            }
                            // blind_kills: the ATTACKER was flash-blinded when
                            // they scored the kill ("Blind Monk"). Uses the
                            // engine's `attackerblind` flag, falling back to
                            // the attacker's tracked blind window.
                            if attacker_was_blind(ev, &blind, a) {
                                s.blind_kills += 1;
                            }
                            if victim_blind {
                                s.blinded_kills += 1;
                            }
                            *s.outgoing_interactions
                                .entry(v.to_string())
                                .or_default()
                                .killed
                                .get_or_insert(0) += 1;
                        }
                        if let Some(s) = summaries.get_mut(&v) {
                            *s.incoming_interactions
                                .entry(a.to_string())
                                .or_default()
                                .killed
                                .get_or_insert(0) += 1;
                        }
                        round_stats[round_idx].entry(a).or_default().kills += 1;

                        // Round event (kills only, per contract).
                        let event_time = match (
                            field_f64(ev, "game_time"),
                            field_f64(ev, "round_start_time"),
                        ) {
                            (Some(gt), Some(rst)) => (gt - rst).max(0.0),
                            _ => {
                                (f64::from(ev.tick) - f64::from(start_tick_of(round_idx))).max(0.0)
                                    / TICKRATE
                            }
                        };
                        round_events[round_idx].push(RoundEvent {
                            event_type: "kill".to_string(),
                            event_time: round2(event_time),
                            source_player_id: Some(a),
                            target_player_id: Some(v),
                            weapon: weapon.clone(),
                            is_headshot: Some(headshot),
                        });
                    }
                }
                if let (Some(a), Some(v)) = (assister, victim) {
                    if a != v && enemies(a, v) {
                        let flash = field_bool(ev, "assistedflash").unwrap_or(false);
                        if let Some(s) = summaries.get_mut(&a) {
                            if flash {
                                s.flash_assists += 1;
                            } else {
                                s.assists += 1;
                                round_stats[round_idx].entry(a).or_default().assists += 1;
                                *s.outgoing_interactions
                                    .entry(v.to_string())
                                    .or_default()
                                    .assisted
                                    .get_or_insert(0) += 1;
                                if let Some(vs) = summaries.get_mut(&v) {
                                    *vs.incoming_interactions
                                        .entry(a.to_string())
                                        .or_default()
                                        .assisted
                                        .get_or_insert(0) += 1;
                                }
                            }
                        }
                    }
                }
            }
            "player_hurt" => {
                let victim = prefixed_steamid(ev, "user");
                let attacker = prefixed_steamid(ev, "attacker");
                let raw_dmg = field_i32(ev, "dmg_health").unwrap_or(0).max(0);
                // Cap at the victim's remaining health (dmg_health is raw and
                // can far exceed it on lethal hits).
                let dmg = if let Some(v) = victim {
                    let prev = health_left.get(&v).copied().unwrap_or(100);
                    let after = field_i32(ev, "health").unwrap_or((prev - raw_dmg).max(0));
                    health_left.insert(v, after.max(0));
                    raw_dmg
                        .min(prev.saturating_sub(after.max(0)).max(0))
                        .min(prev)
                } else {
                    raw_dmg.min(100)
                };
                if let (Some(a), Some(v)) = (attacker, victim) {
                    if a != v && enemies(a, v) && dmg > 0 {
                        if let Some(s) = summaries.get_mut(&a) {
                            s.damage_dealt += dmg;
                            let weapon = field_str(ev, "weapon").unwrap_or_default();
                            if UTILITY_WEAPONS.contains(&weapon.as_str()) {
                                s.utility_damage += dmg;
                            }
                        }
                        round_stats[round_idx].entry(a).or_default().damage += dmg;
                    }
                }
            }
            "player_blind" => {
                let victim = prefixed_steamid(ev, "user");
                let attacker = prefixed_steamid(ev, "attacker");
                let duration = field_f64(ev, "blind_duration").unwrap_or(0.0);
                record_blind_event(&mut blind, ev);
                if let (Some(a), Some(v)) = (attacker, victim) {
                    if a != v && enemies(a, v) {
                        if let Some(s) = summaries.get_mut(&a) {
                            s.enemies_flashed += 1;
                            s.flash_duration += duration;
                        }
                    }
                }
            }
            "bomb_planted" => {
                if let Some(u) = prefixed_steamid(ev, "user") {
                    if let Some(s) = summaries.get_mut(&u) {
                        s.bomb_plants += 1;
                    }
                }
            }
            "bomb_defused" => {
                if let Some(u) = prefixed_steamid(ev, "user") {
                    if let Some(s) = summaries.get_mut(&u) {
                        s.bomb_defuses += 1;
                    }
                }
            }
            _ => {}
        }
    }

    // ---- Rounds played ----------------------------------------------------
    // Per player, the live rounds they were on T/CT for at the round's sample
    // tick (see `rounds_played_per_player`). A player with ZERO rounds played
    // (warmup-only, or joined and left between rounds) is omitted from the
    // output entirely — summaries and per-round maps — rather than emitted
    // with a marker: consumers then never credit them with a map or a lineup
    // slot, and older consumers that ignore `rounds_played` get it right too.
    let active: AHashSet<(usize, u64)> = mentions.iter().map(|&(r, sid, _)| (r, sid)).collect();
    let (rounds_played, fallback_rounds) =
        rounds_played_per_player(live, on_team, &active, players.keys().copied());
    if fallback_rounds > 0 {
        tracing::warn!(
            "{original_file_name}: {fallback_rounds}/{n_rounds} round(s) had no team sample; \
             every player was credited with them"
        );
    }
    let in_output = |sid: &u64| rounds_played.get(sid).copied().unwrap_or(0) > 0;
    summaries.retain(|sid, _| in_output(sid));

    // ---- Derived summary fields ------------------------------------------
    for (sid, s) in summaries.iter_mut() {
        s.rounds_played = rounds_played.get(sid).copied().unwrap_or(0);
        s.adr = if s.rounds_played > 0 {
            round2(f64::from(s.damage_dealt) / f64::from(s.rounds_played))
        } else {
            0.0
        };
        s.hs_percentage = if s.kills > 0 {
            round2(f64::from(s.headshot_kills) / f64::from(s.kills) * 100.0)
        } else {
            0.0
        };
        s.flash_duration = round2(s.flash_duration);
    }

    // ---- Rounds -----------------------------------------------------------
    let player_states: BTreeMap<String, PlayerState> = players
        .iter()
        .filter(|(sid, _)| in_output(sid))
        .map(|(&sid, p)| {
            (
                sid.to_string(),
                PlayerState {
                    player_id: sid,
                    player_name: p.name.clone(),
                    team: team_info_of_group(p.group),
                    starting_money: 0,
                },
            )
        })
        .collect();

    let mut score = [0i32, 0i32]; // by group
    let mut rounds = Vec::with_capacity(n_rounds);
    for (idx, round) in live.iter().enumerate() {
        let winner_side = &round.winner;
        let winner_group = if side_of_group(0, idx) == *winner_side {
            0
        } else {
            1
        };
        score[winner_group] += 1;
        let mut round_score = BTreeMap::new();
        for group in [0, 1] {
            let (_, name) = team_of_group(group);
            round_score.insert(name.to_string(), score[group]);
        }
        let stats = &round_stats[idx];
        let player_stats: BTreeMap<String, RoundPlayerStats> = players
            .keys()
            .filter(|sid| in_output(sid))
            .map(|&sid| {
                (
                    sid.to_string(),
                    stats.get(&sid).cloned().unwrap_or_default(),
                )
            })
            .collect();
        rounds.push(RoundData {
            round_number: (idx + 1) as i32,
            winner_team: team_of_group(winner_group).1.to_string(),
            winner_side: winner_side.as_str().to_string(),
            round_score,
            player_states: player_states.clone(),
            events: std::mem::take(&mut round_events[idx]),
            player_stats,
        });
    }

    let final_score: BTreeMap<String, i32> = [0usize, 1]
        .iter()
        .map(|&g| (team_of_group(g).1.to_string(), score[g]))
        .collect();

    // ---- Engine's own final score -----------------------------------------
    // The team entities' m_iScore (`t_/ct_team_rounds_total`) on the last
    // live round_end, which already includes that round. The team on T at
    // the end is the group on T in the last round.
    let engine = events
        .iter()
        .rfind(|e| e.name == "round_end" && !is_warmup(e) && e.tick == live[n_rounds - 1].end_tick)
        .and_then(|e| {
            let t = field_i32(e, "t_team_rounds_total")?;
            let ct = field_i32(e, "ct_team_rounds_total")?;
            let surrendered = field_bool(e, "t_team_surrendered").unwrap_or(false)
                || field_bool(e, "ct_team_surrendered").unwrap_or(false);
            let score = [0usize, 1]
                .iter()
                .map(|&g| {
                    let side = side_of_group(g, n_rounds - 1);
                    (
                        team_of_group(g).1.to_string(),
                        if side == Side::T { t } else { ct },
                    )
                })
                .collect();
            Some(EngineFinal { score, surrendered })
        });

    // ---- Top level --------------------------------------------------------
    let match_date = date_from_filename(original_file_name).unwrap_or(fallback_date);
    let match_id = match_id_for(original_file_name, &match_date);

    Ok((
        DemoStats {
            schema_version: SCHEMA_VERSION,
            map: map_name,
            match_date: match_date.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            demo_file: original_file_name.to_string(),
            match_id,
            teams,
            final_score,
            rounds_played_source: rounds_played_source(n_rounds, fallback_rounds).to_string(),
            rounds_played_fallback_rounds: fallback_rounds as i32,
            player_summaries: summaries
                .into_iter()
                .map(|(sid, s)| (sid.to_string(), s))
                .collect(),
            rounds,
            quality: None,
        },
        engine,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use demoparser::second_pass::game_events::EventField;

    /// Build a synthetic game event with the given fields.
    fn ev(name: &str, tick: i32, fields: Vec<(&str, Variant)>) -> GameEvent {
        GameEvent {
            name: name.to_string(),
            tick,
            fields: fields
                .into_iter()
                .map(|(n, d)| EventField {
                    name: n.to_string(),
                    data: Some(d),
                })
                .collect(),
        }
    }

    const SID_A: u64 = STEAMID64_MIN + 1;
    const SID_B: u64 = STEAMID64_MIN + 2;

    const SID_C: u64 = STEAMID64_MIN + 3;
    const SID_D: u64 = STEAMID64_MIN + 4;

    fn warmup(flag: bool) -> (&'static str, Variant) {
        ("is_warmup_period", Variant::Bool(flag))
    }

    fn round_end(tick: i32, winner: &str, is_warmup: bool) -> GameEvent {
        ev(
            "round_end",
            tick,
            vec![
                ("winner", Variant::String(winner.to_string())),
                warmup(is_warmup),
            ],
        )
    }

    fn hurt(
        tick: i32,
        attacker: (u64, i32),
        victim: (u64, i32),
        dmg: i32,
        health: i32,
    ) -> GameEvent {
        hurt_w(tick, attacker, victim, dmg, health, false)
    }

    fn hurt_w(
        tick: i32,
        attacker: (u64, i32),
        victim: (u64, i32),
        dmg: i32,
        health: i32,
        is_warmup: bool,
    ) -> GameEvent {
        ev(
            "player_hurt",
            tick,
            vec![
                ("attacker_steamid", Variant::U64(attacker.0)),
                ("attacker_team_num", Variant::I32(attacker.1)),
                ("user_steamid", Variant::U64(victim.0)),
                ("user_team_num", Variant::I32(victim.1)),
                ("dmg_health", Variant::I32(dmg)),
                ("health", Variant::I32(health)),
                ("weapon", Variant::String("ak47".to_string())),
                warmup(is_warmup),
            ],
        )
    }

    fn md(sid: u64, name: &str, team: i32) -> PlayerEndMetaData {
        PlayerEndMetaData {
            steamid: Some(sid),
            name: Some(name.to_string()),
            team_number: Some(team),
        }
    }

    fn samples(entries: &[(i32, &[u64])]) -> OnTeamSamples {
        entries
            .iter()
            .map(|(t, sids)| (*t, sids.iter().copied().collect()))
            .collect()
    }

    /// Warmup (C hurts A, then leaves), then two live rounds. A (CT) and B (T)
    /// play both; D (T) joins for round 2 only. C — like the 2026-11-28
    /// de_anubis demo's warmup-only player — is still in the end-of-match
    /// metadata on CT.
    fn jiffz_fixture() -> (Vec<PlayerEndMetaData>, Vec<GameEvent>) {
        let md = vec![
            md(SID_A, "A", 3),
            md(SID_B, "B", 2),
            md(SID_C, "Jiffz", 3),
            md(SID_D, "D", 2),
        ];
        let events = vec![
            // Warmup.
            ev("round_freeze_end", 20, vec![warmup(true)]),
            hurt_w(40, (SID_C, 3), (SID_A, 2), 80, 20, true),
            round_end(50, "CT", true),
            // Round 1.
            ev("round_start", 100, vec![warmup(false)]),
            ev("round_freeze_end", 200, vec![warmup(false)]),
            hurt(300, (SID_A, 3), (SID_B, 2), 50, 50),
            round_end(400, "CT", false),
            // Round 2.
            ev("round_start", 500, vec![warmup(false)]),
            ev("round_freeze_end", 600, vec![warmup(false)]),
            hurt(700, (SID_D, 2), (SID_A, 3), 30, 70),
            hurt(710, (SID_A, 3), (SID_B, 2), 50, 50),
            round_end(800, "T", false),
        ];
        (md, events)
    }

    fn run_aggregate(
        md: &[PlayerEndMetaData],
        events: &[GameEvent],
        on_team: &OnTeamSamples,
    ) -> DemoStats {
        let refs: Vec<&GameEvent> = events.iter().collect();
        let live = live_rounds(&refs).unwrap();
        aggregate(
            "de_anubis".to_string(),
            md,
            &refs,
            &live,
            on_team,
            "2026-11-28_22-22-54_3_de_anubis_team_A_vs_team_B.dem",
            Utc::now(),
        )
        .unwrap()
        .0
    }

    fn blind(tick: i32, attacker: (u64, i32), victim: (u64, i32)) -> GameEvent {
        ev(
            "player_blind",
            tick,
            vec![
                ("attacker_steamid", Variant::U64(attacker.0)),
                ("attacker_team_num", Variant::I32(attacker.1)),
                ("user_steamid", Variant::U64(victim.0)),
                ("user_team_num", Variant::I32(victim.1)),
                ("blind_duration", Variant::F32(2.0)),
                warmup(false),
            ],
        )
    }

    /// Two-round "half" with a side swap in between, mirroring the
    /// 2026-12-06 de_ancient demo (match 5 map 2): team {A, C} is CT in
    /// round 1 and T in round 2, team {B, D} the reverse. A flash thrown at
    /// the end of round 1 pops AFTER its `round_end` but before the swap at
    /// the next `round_start`, so its `player_blind` carries the round-1
    /// teams while falling in round 2's event window.
    fn halftime_gap_fixture() -> (Vec<PlayerEndMetaData>, Vec<GameEvent>) {
        let md = vec![
            md(SID_A, "A", 2),
            md(SID_B, "B", 3),
            md(SID_C, "C", 2),
            md(SID_D, "D", 3),
        ];
        let events = vec![
            // Round 1: A, C = CT (3); B, D = T (2).
            ev("round_start", 100, vec![warmup(false)]),
            ev("round_freeze_end", 200, vec![warmup(false)]),
            hurt(300, (SID_A, 3), (SID_B, 2), 50, 50),
            hurt(310, (SID_D, 2), (SID_C, 3), 40, 60),
            round_end(400, "CT", false),
            // Halftime gap: B's flash pops with pre-swap teams.
            blind(420, (SID_B, 2), (SID_A, 3)),
            blind(420, (SID_B, 2), (SID_D, 2)),
            // Round 2: swapped, A, C = T (2); B, D = CT (3).
            ev("round_start", 500, vec![warmup(false)]),
            ev("round_freeze_end", 600, vec![warmup(false)]),
            hurt(700, (SID_B, 3), (SID_A, 2), 60, 40),
            hurt(710, (SID_C, 2), (SID_D, 3), 70, 30),
            round_end(800, "T", false),
        ];
        (md, events)
    }

    #[test]
    fn event_between_round_end_and_side_swap_keeps_teams_apart() {
        let (md, events) = halftime_gap_fixture();
        let on_team = samples(&[
            (200, &[SID_A, SID_B, SID_C, SID_D]),
            (600, &[SID_A, SID_B, SID_C, SID_D]),
        ]);
        let stats = run_aggregate(&md, &events, &on_team);
        let team = |sid: u64| {
            stats.player_summaries[&sid.to_string()]
                .team
                .clone()
                .unwrap()
                .team_id
        };
        assert_eq!(team(SID_A), team(SID_C));
        assert_eq!(team(SID_B), team(SID_D));
        assert_ne!(team(SID_A), team(SID_B));
        // Every round has both teams, and damage between them counts.
        for r in &stats.rounds {
            let ids: AHashSet<i32> = r.player_states.values().map(|p| p.team.team_id).collect();
            assert_eq!(ids.len(), 2, "round {} has one team", r.round_number);
        }
        let dmg = |sid: u64| stats.player_summaries[&sid.to_string()].damage_dealt;
        assert_eq!(
            (dmg(SID_A), dmg(SID_B), dmg(SID_C), dmg(SID_D)),
            (50, 60, 70, 40)
        );
        // Round 1 won by CT = team {A, C}; round 2 by T = also team {A, C}.
        assert_eq!(stats.final_score.values().copied().max(), Some(2));
        assert_eq!(stats.teams["team_A"].team_side, "CT");
    }

    /// As `halftime_gap_fixture`, but round 2 is restarted mid-round (MatchZy
    /// backup restore / `mp_restartgame`): its window holds two
    /// `round_start`s. Events of the aborted attempt (between the two) are
    /// post-swap and belong to round 2, not to the gap.
    #[test]
    fn restart_after_the_swap_keeps_aborted_attempt_in_the_new_half() {
        let (md, mut events) = halftime_gap_fixture();
        // Aborted first attempt of round 2, post-swap teams, then a restart.
        events.extend([
            ev("round_start", 440, vec![warmup(false)]),
            ev("round_freeze_end", 450, vec![warmup(false)]),
            hurt(460, (SID_B, 3), (SID_A, 2), 10, 90),
            hurt(461, (SID_D, 3), (SID_C, 2), 10, 90),
            hurt(462, (SID_A, 2), (SID_D, 3), 10, 90),
            hurt(463, (SID_C, 2), (SID_B, 3), 10, 90),
            hurt(464, (SID_A, 2), (SID_B, 3), 10, 80),
            hurt(465, (SID_C, 2), (SID_D, 3), 10, 80),
        ]);
        events.sort_by_key(|e| e.tick);
        let refs: Vec<&GameEvent> = events.iter().collect();
        let live = live_rounds(&refs).unwrap();
        assert_eq!(live[1].teams_from_tick, 440, "first round_start");
        assert_eq!(live[1].start_tick, 500, "last round_start");
        let on_team = samples(&[
            (200, &[SID_A, SID_B, SID_C, SID_D]),
            (600, &[SID_A, SID_B, SID_C, SID_D]),
        ]);
        let stats = run_aggregate(&md, &events, &on_team);
        let team = |sid: u64| {
            stats.player_summaries[&sid.to_string()]
                .team
                .clone()
                .unwrap()
        };
        assert_eq!(team(SID_A), team(SID_C));
        assert_eq!(team(SID_B), team(SID_D));
        assert_ne!(team(SID_A).team_id, team(SID_B).team_id);
        // {A, C}: CT in round 1 (won by CT), T in round 2 (won by T).
        assert_eq!(team(SID_A).team_side, "CT");
        assert_eq!(stats.final_score[&team(SID_A).team_name], 2);
        assert_eq!(stats.rounds[1].winner_team, team(SID_A).team_name);
    }

    #[test]
    fn gap_kills_and_damage_count_for_the_round_that_just_ended() {
        let (md, mut events) = halftime_gap_fixture();
        // Exit frag after round 1's round_end: A (CT) finishes B (T, 50 hp).
        events.extend([
            hurt(410, (SID_A, 3), (SID_B, 2), 80, 0),
            ev(
                "player_death",
                410,
                vec![
                    ("attacker_steamid", Variant::U64(SID_A)),
                    ("attacker_team_num", Variant::I32(3)),
                    ("user_steamid", Variant::U64(SID_B)),
                    ("user_team_num", Variant::I32(2)),
                    ("weapon", Variant::String("ak47".to_string())),
                    warmup(false),
                ],
            ),
            // Round 2 proper: B (full health again) takes 100 from C.
            hurt(720, (SID_C, 2), (SID_B, 3), 100, 0),
        ]);
        events.sort_by_key(|e| e.tick);
        let on_team = samples(&[
            (200, &[SID_A, SID_B, SID_C, SID_D]),
            (600, &[SID_A, SID_B, SID_C, SID_D]),
        ]);
        let stats = run_aggregate(&md, &events, &on_team);
        let a = SID_A.to_string();
        let b = SID_B.to_string();
        assert_eq!(
            stats.rounds[0].player_stats[&a].kills, 1,
            "exit frag in round 1"
        );
        assert_eq!(stats.rounds[0].player_stats[&b].deaths, 1);
        assert_eq!(stats.rounds[1].player_stats[&a].kills, 0);
        assert_eq!(stats.rounds[1].player_stats[&b].deaths, 0);
        assert!(stats.rounds[1].events.is_empty());
        // A: 50 in round 1 + the remaining 50 of the exit frag.
        assert_eq!(stats.player_summaries[&a].damage_dealt, 100);
        // C: 70 on D, and the full 100 on B in round 2 (not capped by the
        // gap damage B took at the end of round 1).
        assert_eq!(stats.player_summaries[&SID_C.to_string()].damage_dealt, 170);
    }

    #[test]
    fn engine_final_score_is_mapped_to_teams_by_final_side() {
        let (md, mut events) = halftime_gap_fixture();
        // Last round_end: {A, C} are T at the end and have 2, {B, D} CT 0.
        let last = events.iter_mut().rfind(|e| e.name == "round_end").unwrap();
        for (n, v) in [
            ("t_team_rounds_total", Variant::I32(2)),
            ("ct_team_rounds_total", Variant::I32(0)),
            ("t_team_surrendered", Variant::Bool(false)),
            ("ct_team_surrendered", Variant::Bool(false)),
        ] {
            last.fields.push(EventField {
                name: n.to_string(),
                data: Some(v),
            });
        }
        let refs: Vec<&GameEvent> = events.iter().collect();
        let live = live_rounds(&refs).unwrap();
        let (stats, engine) = aggregate(
            "de_x".to_string(),
            &md,
            &refs,
            &live,
            &OnTeamSamples::default(),
            "2026-12-06_21-39-53_5_de_x_team_A_vs_team_B.dem",
            Utc::now(),
        )
        .unwrap();
        let engine = engine.expect("engine score");
        assert_eq!(engine.score, stats.final_score);
        assert_eq!(engine.score["team_A"], 2);
        assert!(!engine.surrendered);
    }

    #[test]
    fn identically_named_teams_fall_back_to_generic_names() {
        let (md, events) = halftime_gap_fixture();
        let refs: Vec<&GameEvent> = events.iter().collect();
        let live = live_rounds(&refs).unwrap();
        let (stats, _) = aggregate(
            "de_x".to_string(),
            &md,
            &refs,
            &live,
            &OnTeamSamples::default(),
            "2026-12-06_21-39-53_5_de_x_team_X_vs_team_X.dem",
            Utc::now(),
        )
        .unwrap();
        assert_eq!(stats.teams.keys().collect::<Vec<_>>(), ["team_1", "team_2"]);
        assert_eq!(stats.final_score.len(), 2);
    }

    #[test]
    fn split_teams_outvotes_a_stray_wrong_side_mention() {
        // Rounds 0..3: {A, C} on CT, {B, D} on T. One bad mention puts A on
        // T in round 1; a plain union of same-side buckets merged everyone.
        let mut m = Vec::new();
        for r in 0..3 {
            m.push((r, SID_A, Side::Ct));
            m.push((r, SID_C, Side::Ct));
            m.push((r, SID_B, Side::T));
            m.push((r, SID_D, Side::T));
        }
        m.push((1, SID_A, Side::T));
        let g = split_teams(&m);
        assert_eq!(g.len(), 4);
        assert_eq!(g[&SID_A], g[&SID_C]);
        assert_eq!(g[&SID_B], g[&SID_D]);
        assert_ne!(g[&SID_A], g[&SID_B]);
    }

    #[test]
    fn split_teams_follows_side_swaps_and_skips_isolated_players() {
        // Swap after round 0; E only ever appears alone (no evidence).
        let m = vec![
            (0, SID_A, Side::Ct),
            (0, SID_B, Side::T),
            (1, SID_A, Side::T),
            (1, SID_C, Side::T),
            (1, SID_B, Side::Ct),
            (2, SID_D, Side::Ct),
            (2, SID_C, Side::T),
            (3, STEAMID64_MIN + 5, Side::T),
        ];
        let g = split_teams(&m);
        assert_eq!(g[&SID_A], g[&SID_C]);
        assert_eq!(g[&SID_B], g[&SID_D]);
        assert_ne!(g[&SID_A], g[&SID_B]);
        assert!(!g.contains_key(&(STEAMID64_MIN + 5)));
    }

    #[test]
    fn live_rounds_sample_at_freeze_end_skipping_warmup() {
        let (_, events) = jiffz_fixture();
        let refs: Vec<&GameEvent> = events.iter().collect();
        let live = live_rounds(&refs).unwrap();
        assert_eq!(live.len(), 2, "the warmup round_end is not a live round");
        assert_eq!(live[0].sample_tick, Some(200), "warmup freeze_end ignored");
        assert_eq!(live[0].start_tick, 100);
        assert_eq!(live[0].winner, Side::Ct);
        assert_eq!(live[1].sample_tick, Some(600));
        assert_eq!(live[1].end_tick, 800);
    }

    #[test]
    fn live_rounds_fall_back_to_round_start_then_none() {
        let events = [
            // Round 1: no freeze_end -> sample at round_start.
            ev("round_start", 100, vec![]),
            round_end(400, "CT", false),
            // Round 2: neither event -> no sample.
            round_end(800, "T", false),
            // Round 3: two freeze_ends (e.g. a restart) -> the last one.
            ev("round_freeze_end", 850, vec![]),
            ev("round_freeze_end", 900, vec![]),
            round_end(1200, "T", false),
        ];
        let refs: Vec<&GameEvent> = events.iter().collect();
        let live = live_rounds(&refs).unwrap();
        let ticks: Vec<Option<i32>> = live.iter().map(|r| r.sample_tick).collect();
        assert_eq!(ticks, [Some(100), None, Some(900)]);
        assert_eq!(
            live[1].start_tick, 400,
            "no round_start: previous round end"
        );
    }

    #[test]
    fn rounds_played_counts_on_team_samples_with_fallback() {
        let rounds: Vec<LiveRound> = [Some(10), Some(20), None, Some(40), Some(50)]
            .into_iter()
            .enumerate()
            .map(|(i, sample_tick)| LiveRound {
                end_tick: (i as i32 + 1) * 100,
                winner: Side::Ct,
                start_tick: 0,
                teams_from_tick: 0,
                sample_tick,
            })
            .collect();
        // Tick 40: the parser produced rows but nobody was on a team;
        // tick 50: never produced at all. Both fall back to "everyone".
        let on_team = samples(&[(10, &[SID_A, SID_B]), (20, &[SID_A]), (40, &[])]);
        let (played, fallback) = rounds_played_per_player(
            &rounds,
            &on_team,
            &AHashSet::default(),
            [SID_A, SID_B, SID_C],
        );
        // A: 10, 20 + fallbacks (None, 40, 50).
        assert_eq!(played[&SID_A], 5);
        assert_eq!(played[&SID_B], 4);
        assert_eq!(played[&SID_C], 3, "C only gets the fallback rounds");
        assert_eq!(fallback, 3);
        assert_eq!(rounds_played_source(5, fallback), ROUNDS_SOURCE_PARTIAL);
        assert_eq!(rounds_played_source(5, 0), ROUNDS_SOURCE_SAMPLED);
        assert_eq!(rounds_played_source(5, 5), ROUNDS_SOURCE_FALLBACK);

        // A live event in a sampled round credits a player the sample missed
        // (joined just after freeze end), once per round.
        let active: AHashSet<(usize, u64)> = [(1, SID_C), (1, SID_A)].into_iter().collect();
        let (played, _) =
            rounds_played_per_player(&rounds, &on_team, &active, [SID_A, SID_B, SID_C]);
        assert_eq!(played[&SID_C], 4, "round 2 via its live event");
        assert_eq!(played[&SID_A], 5, "already sampled: not double-counted");
    }

    #[test]
    fn warmup_only_player_is_omitted_and_adr_uses_rounds_played() {
        let (md, events) = jiffz_fixture();
        let on_team = samples(&[(200, &[SID_A, SID_B]), (600, &[SID_A, SID_B, SID_D])]);
        let stats = run_aggregate(&md, &events, &on_team);

        assert_eq!(stats.schema_version, SCHEMA_VERSION);
        assert_eq!(stats.rounds_played_source, ROUNDS_SOURCE_SAMPLED);
        assert_eq!(stats.rounds_played_fallback_rounds, 0);
        assert_eq!(stats.rounds.len(), 2);
        let c = SID_C.to_string();
        assert!(
            !stats.player_summaries.contains_key(&c),
            "warmup-only player must be omitted"
        );
        for round in &stats.rounds {
            assert!(!round.player_states.contains_key(&c));
            assert!(!round.player_stats.contains_key(&c));
            assert_eq!(round.player_states.len(), 3);
        }

        let a = &stats.player_summaries[&SID_A.to_string()];
        assert_eq!(a.rounds_played, 2);
        assert_eq!(a.damage_dealt, 100, "warmup damage not counted");
        assert_eq!(a.adr, 50.0);

        let b = &stats.player_summaries[&SID_B.to_string()];
        assert_eq!(b.rounds_played, 2);
        assert_eq!(b.adr, 0.0);

        // Joined for round 2 only: ADR over the one round they played.
        let d = &stats.player_summaries[&SID_D.to_string()];
        assert_eq!(d.rounds_played, 1);
        assert_eq!(d.damage_dealt, 30);
        assert_eq!(d.adr, 30.0);
    }

    #[test]
    fn player_with_live_events_is_never_dropped_by_a_missed_sample() {
        // D joined round 2 just after freeze end: not in the tick-600 sample,
        // but deals damage in round 2, so the round still counts for D.
        let (md, events) = jiffz_fixture();
        let on_team = samples(&[(200, &[SID_A, SID_B]), (600, &[SID_A, SID_B])]);
        let stats = run_aggregate(&md, &events, &on_team);
        let d = &stats.player_summaries[&SID_D.to_string()];
        assert_eq!(d.rounds_played, 1);
        assert_eq!(d.adr, 30.0);
        // Warmup-only events still never count.
        assert!(!stats.player_summaries.contains_key(&SID_C.to_string()));
    }

    #[test]
    fn without_samples_every_registered_player_gets_every_round() {
        // Degraded mode (sampling failed): the pre-0.3 behaviour.
        let (md, events) = jiffz_fixture();
        let stats = run_aggregate(&md, &events, &OnTeamSamples::default());
        assert_eq!(stats.rounds_played_source, ROUNDS_SOURCE_FALLBACK);
        assert_eq!(stats.rounds_played_fallback_rounds, 2);
        assert_eq!(stats.player_summaries.len(), 4);
        for s in stats.player_summaries.values() {
            assert_eq!(s.rounds_played, 2);
        }
        assert_eq!(stats.player_summaries[&SID_D.to_string()].adr, 15.0);
    }

    #[test]
    fn weapon_name_normalization() {
        // Lowercasing and prefix stripping.
        assert_eq!(normalize_weapon_name("ak47"), "ak47");
        assert_eq!(normalize_weapon_name("AK47"), "ak47");
        assert_eq!(normalize_weapon_name("weapon_ak47"), "ak47");
        assert_eq!(normalize_weapon_name("weapon_mag7"), "mag7");
        assert_eq!(normalize_weapon_name("WEAPON_AWP"), "awp");
        // Non-knife names keep their suffixes.
        assert_eq!(normalize_weapon_name("m4a1_silencer"), "m4a1_silencer");
        assert_eq!(normalize_weapon_name("usp_silencer"), "usp_silencer");
        assert_eq!(normalize_weapon_name("hegrenade"), "hegrenade");
        // Knife unification: stock and cosmetic variants, incl. bayonet.
        for raw in [
            "knife",
            "knife_t",
            "knife_ct",
            "knife_karambit",
            "knife_m9_bayonet",
            "knife_butterfly",
            "knife_flip",
            "bayonet",
            "weapon_knife",
            "weapon_bayonet",
            "weapon_knife_karambit",
        ] {
            assert_eq!(normalize_weapon_name(raw), "knife", "raw: {raw}");
        }
    }

    #[test]
    fn blind_tracker_window_and_expiry() {
        let mut blind = BlindTracker::default();
        assert!(!blind.is_blind(SID_A, 100), "not blind before any flash");

        // 2.0s flash at tick 1000 => blind until tick 1000 + 2*64 = 1128.
        blind.record(SID_A, 1000, 2.0);
        assert!(blind.is_blind(SID_A, 1000));
        assert!(blind.is_blind(SID_A, 1127));
        assert!(!blind.is_blind(SID_A, 1128), "expiry is exclusive");
        assert!(!blind.is_blind(SID_B, 1050), "other players unaffected");
    }

    #[test]
    fn blind_tracker_keeps_latest_ending_window() {
        let mut blind = BlindTracker::default();
        // Long flash, then a short pop-flash inside it: the long window wins.
        blind.record(SID_A, 1000, 3.0); // until 1192
        blind.record(SID_A, 1050, 0.2); // until 1062.8 — must not truncate
        assert!(blind.is_blind(SID_A, 1150));
        // A later flash extending past the current window does extend it.
        blind.record(SID_A, 1180, 1.0); // until 1244
        assert!(blind.is_blind(SID_A, 1243));
        assert!(!blind.is_blind(SID_A, 1244));
    }

    #[test]
    fn blind_window_recorded_from_synthetic_player_blind_event() {
        let mut blind = BlindTracker::default();
        record_blind_event(
            &mut blind,
            &ev(
                "player_blind",
                1000,
                vec![
                    ("user_steamid", Variant::U64(SID_A)),
                    ("attacker_steamid", Variant::U64(SID_B)),
                    ("blind_duration", Variant::F32(1.5)), // until 1096
                ],
            ),
        );
        assert!(blind.is_blind(SID_A, 1095));
        assert!(!blind.is_blind(SID_A, 1096));
        assert!(!blind.is_blind(SID_B, 1050), "attacker is not blinded");

        // Bot / invalid steamids are ignored.
        record_blind_event(
            &mut blind,
            &ev(
                "player_blind",
                2000,
                vec![
                    ("user_steamid", Variant::U64(7)),
                    ("blind_duration", Variant::F32(9.0)),
                ],
            ),
        );
        assert!(!blind.is_blind(7, 2001));
    }

    #[test]
    fn attacker_blind_prefers_event_flag_then_falls_back_to_window() {
        let mut blind = BlindTracker::default();
        blind.record(SID_A, 1000, 2.0); // blind until 1128

        // Explicit engine flag wins in both directions.
        let death_flag_true = ev(
            "player_death",
            5000, // window long expired
            vec![("attackerblind", Variant::Bool(true))],
        );
        assert!(attacker_was_blind(&death_flag_true, &blind, SID_A));
        let death_flag_false = ev(
            "player_death",
            1050, // inside the window
            vec![("attackerblind", Variant::Bool(false))],
        );
        assert!(!attacker_was_blind(&death_flag_false, &blind, SID_A));

        // Without the field, fall back to the tracked window.
        let death_no_flag = ev("player_death", 1050, vec![]);
        assert!(attacker_was_blind(&death_no_flag, &blind, SID_A));
        let death_late = ev("player_death", 1200, vec![]);
        assert!(!attacker_was_blind(&death_late, &blind, SID_A));
        assert!(!attacker_was_blind(&death_no_flag, &blind, SID_B));
    }

    #[test]
    fn team_names_parsed_from_filename() {
        assert_eq!(
            team_names_from_filename(
                "2024-09-14_20-17-30_9_de_inferno_team_Zan_vs_team_Maxymimi.dem.bz2"
            ),
            Some(("team_Zan".to_string(), "team_Maxymimi".to_string()))
        );
        assert_eq!(
            team_names_from_filename("003802311790264582805_1309061287.dem.bz2"),
            None
        );
    }

    #[test]
    fn date_parsed_from_filename() {
        let dt = date_from_filename(
            "2024-09-14_20-17-30_9_de_inferno_team_Zan_vs_team_Maxymimi.dem.bz2",
        )
        .unwrap();
        assert_eq!(
            dt.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "2024-09-14T20:17:30Z"
        );
        assert!(date_from_filename("003802311790264582805_1309061287.dem.bz2").is_none());
    }

    #[test]
    fn match_id_format() {
        let dt = date_from_filename(
            "2024-09-14_20-17-30_9_de_inferno_team_Zan_vs_team_Maxymimi.dem.bz2",
        )
        .unwrap();
        let id = match_id_for(
            "2024-09-14_20-17-30_9_de_inferno_team_Zan_vs_team_Maxymimi.dem.bz2",
            &dt,
        );
        assert!(id.starts_with("match_20240914-201730_"));
        let suffix = id.rsplit('_').next().unwrap();
        assert_eq!(suffix.len(), 8);
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
