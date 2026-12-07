//! Demo quality checks: plausibility invariants run on every parse before
//! its stats file is written.
//!
//! A parse can succeed and still be wrong. The 2026-12-06 de_ancient demo
//! (match 5 map 2) parsed with both teams merged into one: all ten players on
//! one team, every kill and every point of damage treated as friendly fire,
//! so 0 kills and 0 damage for everyone. These checks catch that class of
//! output before the portal ingests it.
//!
//! Each check yields `ok`, `suspect` (implausible, but a real match could do
//! it) or `failed` (the output cannot describe a real match). The overall
//! status is the worst check. The scanner does not publish a `failed` parse:
//! see `scanner::process_demo`.

use crate::parse::EngineFinal;
use crate::schema::{DemoStats, QualityCheck, QualityReport};
use std::collections::BTreeMap;

/// Bump when checks or thresholds change, so a consumer can tell which rules
/// a stats file was judged by.
pub const QUALITY_VERSION: i32 = 2;

pub const STATUS_OK: &str = "ok";
pub const STATUS_SUSPECT: &str = "suspect";
pub const STATUS_FAILED: &str = "failed";

/// Below this many deaths the kill/death ratio says little.
const MIN_DEATHS_FOR_RATIO: i32 = 10;
/// Kills / deaths below this is suspect. Deaths minus kills are suicides,
/// team-kills and world deaths (bomb, fall); real CS2 matches run 0.96-0.99.
const MIN_KILL_DEATH_RATIO: f64 = 0.85;
/// Minimum kills before damage per kill is judged.
const MIN_KILLS_FOR_DAMAGE_RATIO: i32 = 10;
/// Plausible damage dealt per kill (real matches: 103-111).
const DAMAGE_PER_KILL: (f64, f64) = (60.0, 250.0);
/// A team with fewer players than this, or more than `MAX_TEAM_SIZE`
/// (substitutes included), is suspect.
const MIN_TEAM_SIZE: usize = 3;
const MAX_TEAM_SIZE: usize = 8;
/// This many players with deaths but no kills and no damage is suspect.
const SUSPECT_ZERO_IMPACT_PLAYERS: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Level {
    Ok,
    Suspect,
    Failed,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Ok => STATUS_OK,
            Level::Suspect => STATUS_SUSPECT,
            Level::Failed => STATUS_FAILED,
        }
    }
}

fn check(name: &str, level: Level, detail: String) -> (Level, QualityCheck) {
    (
        level,
        QualityCheck {
            name: name.to_string(),
            passed: level == Level::Ok,
            status: level.as_str().to_string(),
            detail,
        },
    )
}

/// Run every check on a finished parse. `engine` is the engine's own final
/// score read from the demo (`None` when re-checking a stats file).
pub fn assess(stats: &DemoStats, engine: Option<&EngineFinal>) -> QualityReport {
    let results = [
        two_teams(stats),
        kills_match_deaths(stats),
        damage_when_kills(stats),
        score_matches_engine(stats, engine),
        plausible_final_score(stats, engine),
        zero_impact_players(stats),
    ];
    let worst = results.iter().map(|(l, _)| *l).max().unwrap_or(Level::Ok);
    QualityReport {
        version: QUALITY_VERSION,
        status: worst.as_str().to_string(),
        checks: results.into_iter().map(|(_, c)| c).collect(),
    }
}

/// Players split into two teams: both `team_id` 1 and 2 have players
/// (failed if one has none) and each roster, substitutes included, has a
/// plausible size (suspect otherwise).
///
/// This is per map, not per round: the output has no per-round presence
/// (`player_states` lists the same players every round). Counted by
/// `team_id`, so identically named teams cannot trip it.
fn two_teams(stats: &DemoStats) -> (Level, QualityCheck) {
    const NAME: &str = "two_teams";
    let mut roster: BTreeMap<i32, usize> = BTreeMap::from([(1, 0), (2, 0)]);
    for p in stats.player_summaries.values() {
        if let Some(t) = &p.team {
            *roster.entry(t.team_id).or_default() += 1;
        }
    }
    let detail = format!(
        "players per team_id {}",
        roster
            .iter()
            .map(|(t, n)| format!("{t}={n}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if roster.len() != 2 || roster.values().any(|&n| n == 0) {
        return check(
            NAME,
            Level::Failed,
            format!("{detail}: one team has no players"),
        );
    }
    if roster
        .values()
        .any(|n| !(MIN_TEAM_SIZE..=MAX_TEAM_SIZE).contains(n))
    {
        return check(
            NAME,
            Level::Suspect,
            format!("{detail}: outside {MIN_TEAM_SIZE}..={MAX_TEAM_SIZE}"),
        );
    }
    check(NAME, Level::Ok, detail)
}

/// Enemy kills can never exceed deaths; deaths minus kills (suicides,
/// team-kills, world deaths) should be a small fraction.
fn kills_match_deaths(stats: &DemoStats) -> (Level, QualityCheck) {
    const NAME: &str = "kills_match_deaths";
    let kills: i32 = stats.player_summaries.values().map(|p| p.kills).sum();
    let deaths: i32 = stats.player_summaries.values().map(|p| p.deaths).sum();
    let detail = format!(
        "kills {kills}, deaths {deaths} ({} suicides/team-kills/world deaths)",
        deaths - kills
    );
    if kills > deaths || (deaths >= MIN_DEATHS_FOR_RATIO && kills == 0) {
        return check(NAME, Level::Failed, detail);
    }
    if deaths >= MIN_DEATHS_FOR_RATIO && f64::from(kills) < MIN_KILL_DEATH_RATIO * f64::from(deaths)
    {
        return check(
            NAME,
            Level::Suspect,
            format!("{detail}: kills below {MIN_KILL_DEATH_RATIO} x deaths"),
        );
    }
    check(NAME, Level::Ok, detail)
}

/// Kills imply damage: none at all is impossible; damage per kill far from
/// ~100 is suspect.
fn damage_when_kills(stats: &DemoStats) -> (Level, QualityCheck) {
    const NAME: &str = "damage_when_kills";
    let kills: i32 = stats.player_summaries.values().map(|p| p.kills).sum();
    let deaths: i32 = stats.player_summaries.values().map(|p| p.deaths).sum();
    let damage: i64 = stats
        .player_summaries
        .values()
        .map(|p| i64::from(p.damage_dealt))
        .sum();
    let detail = format!("damage {damage}, kills {kills}, deaths {deaths}");
    if damage == 0 && (kills > 0 || deaths >= MIN_DEATHS_FOR_RATIO) {
        return check(NAME, Level::Failed, detail);
    }
    if kills >= MIN_KILLS_FOR_DAMAGE_RATIO {
        let per_kill = damage as f64 / f64::from(kills);
        let (lo, hi) = DAMAGE_PER_KILL;
        if !(lo..=hi).contains(&per_kill) {
            return check(
                NAME,
                Level::Suspect,
                format!("{detail}: {per_kill:.1} damage per kill outside {lo}..={hi}"),
            );
        }
    }
    check(NAME, Level::Ok, detail)
}

/// Our `final_score` (round winners attributed to teams) against the
/// engine's own team scores at the end of the last round. Same total but a
/// different split means rounds were credited to the wrong team (a broken
/// team split or side vote): failed. A different total (a backup restore
/// replaying rounds, a truncated demo) is suspect. Unknown engine score:
/// passes, saying so.
fn score_matches_engine(stats: &DemoStats, engine: Option<&EngineFinal>) -> (Level, QualityCheck) {
    const NAME: &str = "score_matches_engine";
    let Some(engine) = engine else {
        return check(
            NAME,
            Level::Ok,
            format!(
                "engine score unavailable; final_score {:?}",
                stats.final_score
            ),
        );
    };
    let detail = format!(
        "final_score {:?}, engine {:?}",
        stats.final_score, engine.score
    );
    if stats.final_score == engine.score {
        return check(NAME, Level::Ok, detail);
    }
    let ours: i32 = stats.final_score.values().sum();
    let theirs: i32 = engine.score.values().sum();
    if ours == theirs {
        check(
            NAME,
            Level::Failed,
            format!("{detail}: rounds credited to the wrong team"),
        )
    } else {
        check(
            NAME,
            Level::Suspect,
            format!("{detail}: different round totals"),
        )
    }
}

/// Whether `(winner, loser)` can end a map: regulation in MR12 or MR15
/// (13-x / 16-x), overtime in MR3 halves (winner half+4+3k, loser
/// half+3k..=half+2+3k), or a draw at half+3k (overtime disabled or the
/// overtime limit reached).
fn plausible_finish(winner: i32, loser: i32) -> bool {
    [12, 15].iter().any(|&half| {
        (winner == half + 1 && loser < half)
            || (winner == loser && winner >= half && (winner - half) % 3 == 0)
            || (winner >= half + 4
                && (winner - half - 4) % 3 == 0
                && (winner - 4..=winner - 2).contains(&loser))
    })
}

/// The final score is one a map can end on (see `plausible_finish`), unless
/// a team surrendered. Otherwise suspect: a forfeit, a demo that stops early,
/// or rounds lost or duplicated by the parse.
fn plausible_final_score(stats: &DemoStats, engine: Option<&EngineFinal>) -> (Level, QualityCheck) {
    const NAME: &str = "plausible_final_score";
    let mut s: Vec<i32> = stats.final_score.values().copied().collect();
    s.sort_unstable_by(|a, b| b.cmp(a));
    let (w, l) = (
        s.first().copied().unwrap_or(0),
        s.get(1).copied().unwrap_or(0),
    );
    let detail = format!("{w}-{l}");
    if engine.is_some_and(|e| e.surrendered) {
        return check(NAME, Level::Ok, format!("{detail} (surrender)"));
    }
    if s.len() == 2 && plausible_finish(w, l) {
        check(NAME, Level::Ok, detail)
    } else {
        check(
            NAME,
            Level::Suspect,
            format!("{detail} is not a regulation, overtime or draw finish"),
        )
    }
}

/// Players who died but never dealt damage or got a kill. One is a quiet
/// substitute; every player at once means kills and damage were dropped.
fn zero_impact_players(stats: &DemoStats) -> (Level, QualityCheck) {
    const NAME: &str = "zero_impact_players";
    let total = stats.player_summaries.len();
    let zero: Vec<&str> = stats
        .player_summaries
        .values()
        .filter(|p| p.deaths > 0 && p.kills == 0 && p.damage_dealt == 0)
        .map(|p| p.player_name.as_str())
        .collect();
    let detail = format!(
        "{}/{total} player(s) with deaths but no kills and no damage{}",
        zero.len(),
        if zero.is_empty() {
            String::new()
        } else {
            format!(": {}", zero.join(", "))
        }
    );
    if total >= 2 && zero.len() == total {
        check(NAME, Level::Failed, detail)
    } else if zero.len() >= SUSPECT_ZERO_IMPACT_PLAYERS {
        check(NAME, Level::Suspect, detail)
    } else {
        check(NAME, Level::Ok, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::*;

    fn team(n: i32) -> TeamInfo {
        TeamInfo {
            team_id: n,
            team_name: format!("team_{n}"),
            team_side: if n == 1 { "CT" } else { "T" }.to_string(),
        }
    }

    /// A clean 5v5, 24 rounds (team_1 wins 13-11), 40 kills, 41 deaths.
    fn clean() -> DemoStats {
        let mut summaries = BTreeMap::new();
        let mut states = BTreeMap::new();
        for i in 0..10u64 {
            let t = if i < 5 { 1 } else { 2 };
            let sid = 76561197960265729 + i;
            summaries.insert(
                sid.to_string(),
                PlayerSummary {
                    player_id: sid,
                    player_name: format!("p{i}"),
                    team: Some(team(t)),
                    kills: 4,
                    deaths: if i == 0 { 5 } else { 4 },
                    damage_dealt: 420,
                    rounds_played: 24,
                    ..Default::default()
                },
            );
            states.insert(
                sid.to_string(),
                PlayerState {
                    player_id: sid,
                    player_name: format!("p{i}"),
                    team: team(t),
                    starting_money: 0,
                },
            );
        }
        // team_1 wins 13-11.
        let winners: Vec<&str> = (0..24)
            .map(|i| {
                if i % 2 == 0 || i == 23 {
                    "team_1"
                } else {
                    "team_2"
                }
            })
            .collect();
        let mut score = BTreeMap::from([("team_1".to_string(), 0), ("team_2".to_string(), 0)]);
        let rounds = winners
            .iter()
            .enumerate()
            .map(|(i, w)| {
                *score.get_mut(*w).unwrap() += 1;
                RoundData {
                    round_number: i as i32 + 1,
                    winner_team: w.to_string(),
                    winner_side: "CT".to_string(),
                    round_score: score.clone(),
                    player_states: states.clone(),
                    events: vec![],
                    player_stats: BTreeMap::new(),
                }
            })
            .collect();
        DemoStats {
            schema_version: SCHEMA_VERSION,
            map: "de_test".to_string(),
            match_date: "2026-12-06T21:39:53Z".to_string(),
            demo_file: "x.dem".to_string(),
            match_id: "m".to_string(),
            teams: BTreeMap::from([
                ("team_1".to_string(), team(1)),
                ("team_2".to_string(), team(2)),
            ]),
            final_score: score,
            rounds_played_source: "sampled".to_string(),
            rounds_played_fallback_rounds: 0,
            player_summaries: summaries,
            rounds,
            quality: None,
        }
    }

    fn status_of(report: &QualityReport, name: &str) -> String {
        report
            .checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no check {name}"))
            .status
            .clone()
    }

    fn players(s: &mut DemoStats) -> impl Iterator<Item = &mut PlayerSummary> {
        s.player_summaries.values_mut()
    }

    fn engine(s: &DemoStats) -> EngineFinal {
        EngineFinal {
            score: s.final_score.clone(),
            surrendered: false,
        }
    }

    fn check_status(s: &DemoStats, name: &str) -> String {
        status_of(&assess(s, Some(&engine(s))), name)
    }

    #[test]
    fn clean_match_passes_every_check() {
        let s = clean();
        let r = assess(&s, Some(&engine(&s)));
        assert_eq!(r.status, STATUS_OK, "{r:?}");
        assert!(r.checks.iter().all(|c| c.passed));
        assert_eq!(r.checks.len(), 6);
        // Without the engine score (re-checking a stats file) too.
        assert_eq!(assess(&s, None).status, STATUS_OK);
    }

    #[test]
    fn merged_teams_like_the_2026_12_06_ancient_parse_fail() {
        // Everyone on team_2, kills and damage all dropped as friendly fire.
        let mut s = clean();
        for p in players(&mut s) {
            p.team = Some(team(2));
            p.kills = 0;
            p.damage_dealt = 0;
        }
        let r = assess(&s, None);
        assert_eq!(r.status, STATUS_FAILED);
        for name in [
            "two_teams",
            "kills_match_deaths",
            "damage_when_kills",
            "zero_impact_players",
        ] {
            assert_eq!(status_of(&r, name), STATUS_FAILED, "{name}");
        }
    }

    #[test]
    fn team_sizes() {
        let mut s = clean();
        // Move three players to team_1: 8 v 2.
        for p in players(&mut s).skip(5).take(3) {
            p.team = Some(team(1));
        }
        assert_eq!(check_status(&s, "two_teams"), STATUS_SUSPECT);
    }

    #[test]
    fn identically_named_teams_are_told_apart_by_id() {
        let mut s = clean();
        for p in players(&mut s) {
            if let Some(t) = p.team.as_mut() {
                t.team_name = "team_X".to_string();
            }
        }
        assert_eq!(check_status(&s, "two_teams"), STATUS_OK);
    }

    #[test]
    fn engine_score_mismatch() {
        let s = clean(); // 13-11
        let swapped = EngineFinal {
            score: BTreeMap::from([("team_1".to_string(), 11), ("team_2".to_string(), 13)]),
            surrendered: false,
        };
        assert_eq!(
            status_of(&assess(&s, Some(&swapped)), "score_matches_engine"),
            STATUS_FAILED
        );
        let more_rounds = EngineFinal {
            score: BTreeMap::from([("team_1".to_string(), 13), ("team_2".to_string(), 12)]),
            surrendered: false,
        };
        assert_eq!(
            status_of(&assess(&s, Some(&more_rounds)), "score_matches_engine"),
            STATUS_SUSPECT
        );
    }

    #[test]
    fn plausible_finishes() {
        for (w, l) in [
            (13, 0),
            (13, 11),
            (16, 14),
            (16, 12),
            (19, 17),
            (12, 12),
            (15, 15),
            (16, 10),
        ] {
            assert!(plausible_finish(w, l), "{w}-{l}");
        }
        for (w, l) in [
            (13, 12),
            (14, 10),
            (16, 15),
            (17, 14),
            (9, 13),
            (1, 0),
            (12, 11),
        ] {
            assert!(!plausible_finish(w, l), "{w}-{l}");
        }
        let mut s = clean();
        *s.final_score.get_mut("team_1").unwrap() = 8;
        assert_eq!(
            status_of(&assess(&s, None), "plausible_final_score"),
            STATUS_SUSPECT
        );
        let surrender = EngineFinal {
            score: s.final_score.clone(),
            surrendered: true,
        };
        assert_eq!(
            status_of(&assess(&s, Some(&surrender)), "plausible_final_score"),
            STATUS_OK
        );
    }

    #[test]
    fn kills_vs_deaths() {
        let mut s = clean();
        players(&mut s).next().unwrap().kills = 10; // 46 kills > 41 deaths
        assert_eq!(check_status(&s, "kills_match_deaths"), STATUS_FAILED);

        let mut s = clean();
        for p in players(&mut s).take(3) {
            p.kills = 0; // 28 kills / 41 deaths = 0.68
        }
        assert_eq!(check_status(&s, "kills_match_deaths"), STATUS_SUSPECT);

        // Few deaths: no ratio judgement.
        let mut s = clean();
        for p in players(&mut s) {
            p.kills = 0;
            p.deaths = (p.deaths > 4) as i32;
        }
        assert_eq!(check_status(&s, "kills_match_deaths"), STATUS_OK);
    }

    #[test]
    fn damage_with_kills() {
        let mut s = clean();
        for p in players(&mut s) {
            p.damage_dealt = 0;
        }
        assert_eq!(check_status(&s, "damage_when_kills"), STATUS_FAILED);

        let mut s = clean();
        for p in players(&mut s) {
            p.damage_dealt = 100; // 25 per kill
        }
        assert_eq!(check_status(&s, "damage_when_kills"), STATUS_SUSPECT);
    }

    #[test]
    fn zero_impact_players_levels() {
        let mut s = clean();
        let zero = |p: &mut PlayerSummary| {
            p.kills = 0;
            p.damage_dealt = 0;
        };
        players(&mut s).take(1).for_each(zero);
        assert_eq!(check_status(&s, "zero_impact_players"), STATUS_OK);
        players(&mut s).take(3).for_each(zero);
        assert_eq!(check_status(&s, "zero_impact_players"), STATUS_SUSPECT);
        players(&mut s).for_each(zero);
        assert_eq!(check_status(&s, "zero_impact_players"), STATUS_FAILED);
    }
}
