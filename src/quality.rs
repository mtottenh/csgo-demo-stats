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

use crate::schema::{DemoStats, QualityCheck, QualityReport};
use std::collections::BTreeMap;

/// Bump when checks or thresholds change, so a consumer can tell which rules
/// a stats file was judged by.
pub const QUALITY_VERSION: i32 = 1;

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

/// Run every check on a finished parse.
pub fn assess(stats: &DemoStats) -> QualityReport {
    let results = [
        teams_on_both_sides(stats),
        kills_match_deaths(stats),
        damage_when_kills(stats),
        score_consistent(stats),
        rounds_played_in_range(stats),
        zero_impact_players(stats),
    ];
    let worst = results.iter().map(|(l, _)| *l).max().unwrap_or(Level::Ok);
    QualityReport {
        version: QUALITY_VERSION,
        status: worst.as_str().to_string(),
        checks: results.into_iter().map(|(_, c)| c).collect(),
    }
}

/// Every round has players on both teams (failed if a team is empty in any
/// round); each team has a plausible roster size (suspect otherwise).
fn teams_on_both_sides(stats: &DemoStats) -> (Level, QualityCheck) {
    const NAME: &str = "teams_on_both_sides";
    let team_names: Vec<&String> = stats.teams.keys().collect();
    let mut one_sided: Vec<i32> = Vec::new();
    for r in &stats.rounds {
        let mut per_team: BTreeMap<&str, usize> = BTreeMap::new();
        for ps in r.player_states.values() {
            *per_team.entry(ps.team.team_name.as_str()).or_default() += 1;
        }
        if team_names.len() != 2
            || team_names
                .iter()
                .any(|t| per_team.get(t.as_str()).copied().unwrap_or(0) == 0)
        {
            one_sided.push(r.round_number);
        }
    }
    if !one_sided.is_empty() {
        return check(
            NAME,
            Level::Failed,
            format!(
                "{}/{} round(s) have no player on one of the teams (rounds {:?})",
                one_sided.len(),
                stats.rounds.len(),
                one_sided
            ),
        );
    }
    let mut roster: BTreeMap<&str, usize> = BTreeMap::new();
    for p in stats.player_summaries.values() {
        if let Some(t) = &p.team {
            *roster.entry(t.team_name.as_str()).or_default() += 1;
        }
    }
    let odd: Vec<String> = roster
        .iter()
        .filter(|(_, &n)| !(MIN_TEAM_SIZE..=MAX_TEAM_SIZE).contains(&n))
        .map(|(t, n)| format!("{t}={n}"))
        .collect();
    if odd.is_empty() {
        check(NAME, Level::Ok, format!("players per team {roster:?}"))
    } else {
        check(
            NAME,
            Level::Suspect,
            format!(
                "team size outside {MIN_TEAM_SIZE}..={MAX_TEAM_SIZE}: {}",
                odd.join(", ")
            ),
        )
    }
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

/// Round winners, cumulative `round_score` and `final_score` agree.
fn score_consistent(stats: &DemoStats) -> (Level, QualityCheck) {
    const NAME: &str = "score_consistent";
    let mut tally: BTreeMap<&str, i32> = stats.teams.keys().map(|t| (t.as_str(), 0)).collect();
    let mut problems: Vec<String> = Vec::new();
    for r in &stats.rounds {
        match tally.get_mut(r.winner_team.as_str()) {
            Some(n) => *n += 1,
            None => problems.push(format!(
                "round {} winner {:?} is not a team",
                r.round_number, r.winner_team
            )),
        }
        let running: BTreeMap<String, i32> =
            tally.iter().map(|(k, v)| (k.to_string(), *v)).collect();
        if r.round_score != running {
            problems.push(format!(
                "round {} round_score {:?} != winners so far {:?}",
                r.round_number, r.round_score, running
            ));
        }
    }
    let tally: BTreeMap<String, i32> = tally.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    if stats.final_score != tally {
        problems.push(format!(
            "final_score {:?} != round winners {:?}",
            stats.final_score, tally
        ));
    }
    if problems.is_empty() {
        check(
            NAME,
            Level::Ok,
            format!("final_score {:?}", stats.final_score),
        )
    } else {
        problems.truncate(3);
        check(NAME, Level::Failed, problems.join("; "))
    }
}

/// Every listed player played between 1 and all of the map's rounds.
fn rounds_played_in_range(stats: &DemoStats) -> (Level, QualityCheck) {
    const NAME: &str = "rounds_played_in_range";
    let n = stats.rounds.len() as i32;
    let bad: Vec<String> = stats
        .player_summaries
        .values()
        .filter(|p| !(1..=n).contains(&p.rounds_played))
        .map(|p| format!("{}={}", p.player_name, p.rounds_played))
        .collect();
    if bad.is_empty() {
        check(NAME, Level::Ok, format!("all within 1..={n}"))
    } else {
        check(
            NAME,
            Level::Failed,
            format!("outside 1..={n}: {}", bad.join(", ")),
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

    /// A clean 5v5, 4 rounds (team_1 wins 3-1), 40 kills, 41 deaths.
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
                    rounds_played: 4,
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
        let winners = ["team_1", "team_1", "team_2", "team_1"];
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

    #[test]
    fn clean_match_passes_every_check() {
        let r = assess(&clean());
        assert_eq!(r.status, STATUS_OK, "{r:?}");
        assert!(r.checks.iter().all(|c| c.passed));
        assert_eq!(r.checks.len(), 6);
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
        for r in &mut s.rounds {
            for ps in r.player_states.values_mut() {
                ps.team = team(2);
            }
        }
        let r = assess(&s);
        assert_eq!(r.status, STATUS_FAILED);
        for name in [
            "teams_on_both_sides",
            "kills_match_deaths",
            "damage_when_kills",
            "zero_impact_players",
        ] {
            assert_eq!(status_of(&r, name), STATUS_FAILED, "{name}");
        }
        assert_eq!(status_of(&r, "score_consistent"), STATUS_OK);
    }

    #[test]
    fn team_sizes() {
        let mut s = clean();
        // Move three players to team_1: 8 v 2.
        for p in players(&mut s).skip(5).take(3) {
            p.team = Some(team(1));
        }
        assert_eq!(
            status_of(&assess(&s), "teams_on_both_sides"),
            STATUS_SUSPECT
        );
    }

    #[test]
    fn kills_vs_deaths() {
        let mut s = clean();
        players(&mut s).next().unwrap().kills = 10; // 46 kills > 41 deaths
        assert_eq!(status_of(&assess(&s), "kills_match_deaths"), STATUS_FAILED);

        let mut s = clean();
        for p in players(&mut s).take(3) {
            p.kills = 0; // 28 kills / 41 deaths = 0.68
        }
        assert_eq!(status_of(&assess(&s), "kills_match_deaths"), STATUS_SUSPECT);

        // Few deaths: no ratio judgement.
        let mut s = clean();
        for p in players(&mut s) {
            p.kills = 0;
            p.deaths = (p.deaths > 4) as i32;
        }
        assert_eq!(status_of(&assess(&s), "kills_match_deaths"), STATUS_OK);
    }

    #[test]
    fn damage_with_kills() {
        let mut s = clean();
        for p in players(&mut s) {
            p.damage_dealt = 0;
        }
        assert_eq!(status_of(&assess(&s), "damage_when_kills"), STATUS_FAILED);

        let mut s = clean();
        for p in players(&mut s) {
            p.damage_dealt = 100; // 25 per kill
        }
        assert_eq!(status_of(&assess(&s), "damage_when_kills"), STATUS_SUSPECT);
    }

    #[test]
    fn score_mismatches_fail() {
        let mut s = clean();
        *s.final_score.get_mut("team_2").unwrap() = 5;
        assert_eq!(status_of(&assess(&s), "score_consistent"), STATUS_FAILED);

        let mut s = clean();
        s.rounds[1].round_score.insert("team_2".to_string(), 1);
        assert_eq!(status_of(&assess(&s), "score_consistent"), STATUS_FAILED);

        let mut s = clean();
        s.rounds[2].winner_team = "team_9".to_string();
        assert_eq!(status_of(&assess(&s), "score_consistent"), STATUS_FAILED);
    }

    #[test]
    fn rounds_played_beyond_round_count_fails() {
        let mut s = clean();
        players(&mut s).next().unwrap().rounds_played = 5;
        assert_eq!(
            status_of(&assess(&s), "rounds_played_in_range"),
            STATUS_FAILED
        );
        let mut s = clean();
        players(&mut s).next().unwrap().rounds_played = 0;
        assert_eq!(
            status_of(&assess(&s), "rounds_played_in_range"),
            STATUS_FAILED
        );
    }

    #[test]
    fn zero_impact_players_levels() {
        let mut s = clean();
        let zero = |p: &mut PlayerSummary| {
            p.kills = 0;
            p.damage_dealt = 0;
        };
        players(&mut s).take(1).for_each(zero);
        assert_eq!(status_of(&assess(&s), "zero_impact_players"), STATUS_OK);
        players(&mut s).take(3).for_each(zero);
        assert_eq!(
            status_of(&assess(&s), "zero_impact_players"),
            STATUS_SUSPECT
        );
        players(&mut s).for_each(zero);
        assert_eq!(status_of(&assess(&s), "zero_impact_players"), STATUS_FAILED);
    }
}
