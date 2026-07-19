//! Demo parsing and stat aggregation.
//!
//! Wraps the LaihoE demoparser core (`parser` crate) and aggregates its game
//! event stream into the portal's `DemoStats` JSON schema.

use crate::schema::*;
use ahash::AHashMap;
use chrono::{DateTime, NaiveDateTime, Utc};
use demoparser::first_pass::parser_settings::{rm_user_friendly_names, ParserInputs};
use demoparser::parse_demo::{DemoOutput, Parser, ParsingMode};
use demoparser::second_pass::game_events::GameEvent;
use demoparser::second_pass::parser_settings::create_huffman_lookup_table;
use demoparser::second_pass::variants::Variant;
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

#[derive(Clone, Copy, PartialEq, Eq)]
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
pub fn parse_demo_stats(
    demo_bytes: &[u8],
    original_file_name: &str,
    fallback_date: DateTime<Utc>,
) -> Result<DemoStats, String> {
    let huf = create_huffman_lookup_table();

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

    let settings = ParserInputs {
        wanted_player_props: real_player_props,
        wanted_events: vec![
            "player_death".to_string(),
            "player_hurt".to_string(),
            "player_blind".to_string(),
            "bomb_planted".to_string(),
            "bomb_defused".to_string(),
            "round_start".to_string(),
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
    let output: DemoOutput = parser
        .parse_demo(demo_bytes)
        .map_err(|e| format!("demo parse failed: {e:?}"))?;

    aggregate(&output, original_file_name, fallback_date)
}

fn aggregate(
    output: &DemoOutput,
    original_file_name: &str,
    fallback_date: DateTime<Utc>,
) -> Result<DemoStats, String> {
    let map_name = output
        .header
        .as_ref()
        .and_then(|h| h.get("map_name").cloned())
        .unwrap_or_else(|| "unknown".to_string());

    // ---- Player registry (from end-of-match metadata) --------------------
    // group 0 = CT at match end (engine team 3), group 1 = T at match end.
    let mut end_team: AHashMap<u64, i32> = AHashMap::default();
    let mut names: AHashMap<u64, String> = AHashMap::default();
    for md in &output.player_md {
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

    // ---- Sort events by tick ---------------------------------------------
    let mut events: Vec<&GameEvent> = output.game_events.iter().collect();
    events.sort_by_key(|e| e.tick);

    // Recover names for players that miss end-of-match metadata.
    for ev in &events {
        for prefix in ["user", "attacker", "assister"] {
            if let Some(sid) = prefixed_steamid(ev, prefix) {
                if let Some(n) = field_str(ev, &format!("{prefix}_name")) {
                    names.entry(sid).or_insert(n);
                }
            }
        }
    }

    // ---- Round boundaries -------------------------------------------------
    // The parser synthesizes `round_end` events (winner = "T"/"CT"); warmup
    // restarts either carry no winner or are flagged as warmup.
    let round_ends: Vec<(&GameEvent, Side)> = events
        .iter()
        .filter(|e| e.name == "round_end" && !is_warmup(e))
        .filter_map(|e| {
            let side = Side::from_str(&field_str(e, "winner")?)?;
            Some((*e, side))
        })
        .collect();
    if round_ends.is_empty() {
        return Err("no completed rounds found in demo".to_string());
    }
    let end_ticks: Vec<i32> = round_ends.iter().map(|(e, _)| e.tick).collect();
    let n_rounds = round_ends.len();

    let round_start_ticks: Vec<i32> = events
        .iter()
        .filter(|e| e.name == "round_start" && !is_warmup(e))
        .map(|e| e.tick)
        .collect();

    // Round index for an event tick: first round whose end tick >= tick.
    let round_of = |tick: i32| -> Option<usize> {
        let idx = end_ticks.partition_point(|&t| t < tick);
        (idx < n_rounds).then_some(idx)
    };
    // Tick the round started at (for event_time fallback).
    let start_tick_of = |round_idx: usize| -> i32 {
        let lo = if round_idx == 0 {
            i32::MIN
        } else {
            end_ticks[round_idx - 1]
        };
        let hi = end_ticks[round_idx];
        round_start_ticks
            .iter()
            .copied()
            .filter(|&t| t > lo && t <= hi)
            .next_back()
            .unwrap_or(if round_idx == 0 { 0 } else { lo })
    };

    // ---- Team grouping ----------------------------------------------------
    // Sides swap at halftime (and in OT), so a player's absolute team number
    // is only meaningful within a round. Union-find players sharing a
    // (round, side) bucket: teammates stay teammates across side swaps, and
    // players who left mid-match still group correctly. The mentions also
    // feed the per-round side vote below.
    let mut mentions: Vec<(usize, u64, Side)> = Vec::new(); // (round, steamid, side)
    for ev in &events {
        if is_warmup(ev)
            || !matches!(
                ev.name.as_str(),
                "player_death" | "player_hurt" | "player_blind"
            )
        {
            continue;
        }
        let Some(round_idx) = round_of(ev.tick) else {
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

    fn find(uf: &mut [usize], mut x: usize) -> usize {
        while uf[x] != x {
            uf[x] = uf[uf[x]];
            x = uf[x];
        }
        x
    }

    let group_of: AHashMap<u64, usize> = if mentions.is_empty() {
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
        let index: AHashMap<u64, usize> = sids.iter().enumerate().map(|(i, &s)| (s, i)).collect();
        let mut uf: Vec<usize> = (0..sids.len()).collect();
        let mut buckets: AHashMap<(usize, bool), usize> = AHashMap::default();
        for &(round_idx, sid, side) in &mentions {
            let i = index[&sid];
            match buckets.get(&(round_idx, side == Side::Ct)) {
                Some(&rep) => {
                    let (a, b) = (find(&mut uf, rep), find(&mut uf, i));
                    uf[a] = b;
                }
                None => {
                    buckets.insert((round_idx, side == Side::Ct), i);
                }
            }
        }
        let mut comp_members: AHashMap<usize, Vec<usize>> = AHashMap::default();
        for i in 0..sids.len() {
            let r = find(&mut uf, i);
            comp_members.entry(r).or_default().push(i);
        }
        let mut comps: Vec<(usize, Vec<usize>)> = comp_members.into_iter().collect();
        comps.sort_by_key(|(_, m)| std::cmp::Reverse(m.len()));
        let root_a = comps.first().map(|c| c.0);
        let root_b = comps.get(1).map(|c| c.0);
        // Majority end-of-match team number of a component (for attaching
        // event-less players).
        let majority_end_team = |members: Option<&Vec<usize>>| -> Option<i32> {
            let members = members?;
            let (mut two, mut three) = (0, 0);
            for &i in members {
                match end_team.get(&sids[i]) {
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
        let maj_a = majority_end_team(comps.first().map(|c| &c.1));
        let maj_b = majority_end_team(comps.get(1).map(|c| &c.1));

        let mut group_of = AHashMap::default();
        let mut group_sizes = [0usize, 0usize];
        for (i, &sid) in sids.iter().enumerate() {
            let root = find(&mut uf, i);
            let group = if Some(root) == root_a {
                0
            } else if Some(root) == root_b {
                1
            } else {
                // Event-less player: attach via end-of-match team majority,
                // falling back to the smaller group.
                let et = end_team.get(&sid).copied();
                if et.is_some() && et == maj_a {
                    0
                } else if et.is_some() && et == maj_b {
                    1
                } else if group_sizes[0] <= group_sizes[1] {
                    0
                } else {
                    1
                }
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
    let (team1_name, team2_name) = match team_names_from_filename(original_file_name) {
        Some((a, b)) => (a, b),
        None => ("team_1".to_string(), "team_2".to_string()),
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

    for ev in &events {
        if is_warmup(ev) {
            continue;
        }
        let Some(round_idx) = round_of(ev.tick) else {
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

    // ---- Derived summary fields ------------------------------------------
    for s in summaries.values_mut() {
        s.adr = round2(f64::from(s.damage_dealt) / n_rounds as f64);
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
    for (idx, (_, winner_side)) in round_ends.iter().enumerate() {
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

    // ---- Top level --------------------------------------------------------
    let match_date = date_from_filename(original_file_name).unwrap_or(fallback_date);
    let match_id = match_id_for(original_file_name, &match_date);

    Ok(DemoStats {
        schema_version: SCHEMA_VERSION,
        map: map_name,
        match_date: match_date.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        demo_file: original_file_name.to_string(),
        match_id,
        teams,
        final_score,
        player_summaries: summaries
            .into_iter()
            .map(|(sid, s)| (sid.to_string(), s))
            .collect(),
        rounds,
    })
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
