//! End-to-end test against a real demo in `testdata/` (gitignored).
//!
//! Ignored by default: needs the ~85 MB demo present and takes minutes.
//! Run with:
//!   cargo test --test real_demo -- --ignored --nocapture

use bzip2::read::MultiBzDecoder;
use chrono::{DateTime, Utc};
use portal_demo_stats::parse::parse_demo_stats;
use std::io::Read;
use std::path::PathBuf;

const DEMO_NAME: &str = "003802311790264582805_1309061287.dem.bz2";

fn testdata(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

#[test]
#[ignore = "requires the real demo in testdata/ and several minutes of CPU"]
fn parses_real_demo_with_plausible_stats() {
    let path = testdata(DEMO_NAME);
    let file = std::fs::File::open(&path)
        .unwrap_or_else(|e| panic!("missing test demo {}: {e}", path.display()));
    let mut bytes = Vec::new();
    MultiBzDecoder::new(file)
        .read_to_end(&mut bytes)
        .expect("bunzip2");

    let mtime: DateTime<Utc> = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| Utc::now());

    let stats = parse_demo_stats(&bytes, DEMO_NAME, mtime).expect("parse");

    // Map name populated.
    assert!(
        stats.map.starts_with("de_") || !stats.map.is_empty(),
        "map: {}",
        stats.map
    );

    // Every round was tick-sampled.
    assert_eq!(stats.rounds_played_source, "sampled");
    assert_eq!(stats.rounds_played_fallback_rounds, 0);

    // Exactly two teams, 10 players.
    assert_eq!(stats.teams.len(), 2);
    assert_eq!(stats.player_summaries.len(), 10, "expected a 5v5 match");

    // Rounds present; final score sums to rounds played.
    assert!(!stats.rounds.is_empty());
    let total: i32 = stats.final_score.values().sum();
    assert_eq!(total, stats.rounds.len() as i32);

    // Plausible per-player kill counts and internal consistency.
    let mut total_kills = 0;
    for (sid, p) in &stats.player_summaries {
        assert_eq!(&p.player_id.to_string(), sid);
        assert!(
            (0..=60).contains(&p.kills),
            "{} has implausible kills {}",
            p.player_name,
            p.kills
        );
        assert!(p.headshot_kills <= p.kills);
        assert!(p.team.is_some());
        assert!(p.adr >= 0.0);
        // Per-player rounds played (tick-sampled): everyone in a clean 5v5
        // played at least one round and at most the whole map, and ADR is
        // computed over their own rounds.
        assert!(
            (1..=stats.rounds.len() as i32).contains(&p.rounds_played),
            "{} rounds_played {}",
            p.player_name,
            p.rounds_played
        );
        let expected_adr = f64::from(p.damage_dealt) / f64::from(p.rounds_played);
        assert!(
            (p.adr - expected_adr).abs() < 0.006,
            "{}: adr {} vs {expected_adr}",
            p.player_name,
            p.adr
        );

        // weapon_kills: populated for anyone with kills, keys normalized,
        // and — since it counts exactly the same enemy-kill events as
        // `kills` — the values sum to `kills` exactly.
        if p.kills > 0 {
            assert!(
                !p.weapon_kills.is_empty(),
                "{} has {} kills but empty weapon_kills",
                p.player_name,
                p.kills
            );
        }
        assert_eq!(
            p.weapon_kills.values().sum::<i32>(),
            p.kills,
            "{}: weapon_kills must sum to kills",
            p.player_name
        );
        for key in p.weapon_kills.keys() {
            assert!(
                !key.is_empty()
                    && !key.starts_with("weapon_")
                    && !key.starts_with("knife_")
                    && *key != "bayonet"
                    && *key == key.to_ascii_lowercase(),
                "unnormalized weapon key: {key}"
            );
        }

        // Blind stats: bounded by kills and in a plausible per-match range.
        assert!(p.blind_kills <= p.kills);
        assert!(p.blinded_kills <= p.kills);
        assert!(p.smoke_kills <= p.kills);
        assert!(
            (0..=5).contains(&p.blind_kills),
            "{} has implausible blind_kills {}",
            p.player_name,
            p.blind_kills
        );

        total_kills += p.kills;
    }
    // A full match has a substantial number of kills.
    assert!(
        total_kills > stats.rounds.len() as i32 * 3,
        "total kills {total_kills}"
    );

    // Per-round data shape.
    for round in &stats.rounds {
        assert!(stats.teams.contains_key(&round.winner_team));
        assert!(matches!(round.winner_side.as_str(), "T" | "CT"));
        assert_eq!(round.player_states.len(), 10);
        assert_eq!(round.player_stats.len(), 10);
        for ev in &round.events {
            assert_eq!(ev.event_type, "kill");
            assert!(ev.event_time >= 0.0);
        }
    }

    // Round kills should roughly reconcile with summary kills.
    let round_kills: i32 = stats
        .rounds
        .iter()
        .flat_map(|r| r.player_stats.values())
        .map(|s| s.kills)
        .sum();
    assert_eq!(round_kills, total_kills);

    // Persist the output for the schema-conformance test to pick up.
    let out = testdata("003802311790264582805_1309061287.dem.stats.json");
    std::fs::write(&out, serde_json::to_vec_pretty(&stats).unwrap()).expect("write stats json");
    let mut played: Vec<(&str, i32)> = stats
        .player_summaries
        .values()
        .map(|p| (p.player_name.as_str(), p.rounds_played))
        .collect();
    played.sort();
    eprintln!("rounds_played: {played:?}");
    eprintln!(
        "map={} rounds={} score={:?} -> wrote {}",
        stats.map,
        stats.rounds.len(),
        stats.final_score,
        out.display()
    );
}

/// Match 5 map 2 (de_ancient, 2026-12-06 21:39 UTC). A flash thrown at the
/// end of round 12 popped after the halftime `round_end` and before the side
/// swap; its `player_blind` events (pre-swap teams) fell into round 13's
/// window, and up to 0.3.x merged both teams into one: every player on
/// team_2, 0 kills and 0 damage for everyone. Copy the demo (~240 MB) from
/// the demo-stats host's `demos/` directory into `testdata/` to run:
///   cargo test --release --test real_demo -- --ignored halftime --nocapture
const ANCIENT_HALFTIME_FLASH: &str =
    "2026-12-06_21-39-53_5_de_ancient_Ultimate_Crew_Reloaded_vs_Nova_My_Dead_Body.dem";

#[test]
#[ignore = "requires the 2026-12-06 de_ancient demo in testdata/"]
fn halftime_flash_does_not_merge_teams() {
    let path = testdata(ANCIENT_HALFTIME_FLASH);
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("missing test demo {}: {e}", path.display()));
    let stats = parse_demo_stats(&bytes, ANCIENT_HALFTIME_FLASH, Utc::now()).expect("parse");

    assert_eq!(stats.rounds.len(), 22);
    assert_eq!(stats.player_summaries.len(), 10);
    for round in &stats.rounds {
        let mut per_team: std::collections::BTreeMap<&str, usize> = Default::default();
        for ps in round.player_states.values() {
            *per_team.entry(ps.team.team_name.as_str()).or_default() += 1;
        }
        assert_eq!(
            per_team.values().copied().collect::<Vec<_>>(),
            vec![5, 5],
            "round {}: {per_team:?}",
            round.round_number
        );
    }
    let total = |f: fn(&portal_demo_stats::schema::PlayerSummary) -> i32| -> i32 {
        stats.player_summaries.values().map(f).sum()
    };
    let (kills, deaths) = (total(|p| p.kills), total(|p| p.deaths));
    assert!(
        kills > 150 && kills <= deaths,
        "kills {kills} deaths {deaths}"
    );
    assert!(total(|p| p.damage_dealt) > 15_000);
    let score: Vec<i32> = stats.final_score.values().copied().collect();
    assert_eq!(score, vec![9, 13], "team_1 9 - 13 team_2");

    // The quality checks pass on the fixed parse...
    let quality = stats.quality.as_ref().expect("quality report");
    assert_eq!(quality.status, "ok", "{quality:#?}");

    // ...and fail on what 0.3.0 produced for this demo (the production stats
    // file, saved next to the demo as `<demo>.v0.3.0.stats.json`), so that
    // output would never have been published.
    let old = testdata(&format!("{ANCIENT_HALFTIME_FLASH}.v0.3.0.stats.json"));
    match std::fs::read(&old) {
        Ok(json) => {
            let old: portal_demo_stats::schema::DemoStats =
                serde_json::from_slice(&json).expect("0.3.0 stats deserialize");
            let report = portal_demo_stats::quality::assess(&old, None);
            assert_eq!(report.status, "failed", "{report:#?}");
        }
        Err(_) => eprintln!("skipping 0.3.0 comparison: {} missing", old.display()),
    }
}
