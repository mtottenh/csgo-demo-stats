//! Schema conformance: round-trip generated JSON through a copy of the
//! portal's consumer structs.
//!
//! The `consumer` module below is a verbatim-shape copy of
//! `api/crates/portal-plugins/src/games/cs2/demo_stats.rs` (Cs2DemoStats and
//! friends), including the exact serde defaults. If the portal contract
//! changes, update that file first, then this copy.

use portal_demo_stats::schema::{
    DemoStats, PlayerState, PlayerSummary, RoundData, RoundEvent, RoundPlayerStats, TeamInfo,
    SCHEMA_VERSION,
};
use std::collections::BTreeMap;

/// Copy of the consumer types from portal-plugins demo_stats.rs.
mod consumer {
    use serde::{Deserialize, Serialize};
    use std::collections::HashMap;

    #[derive(Debug, Clone, Deserialize, Serialize)]
    pub struct Cs2DemoStats {
        #[serde(default = "default_schema_version")]
        pub schema_version: i32,
        pub map: String,
        pub match_date: String,
        pub demo_file: String,
        pub match_id: String,
        pub teams: HashMap<String, TeamInfo>,
        pub final_score: HashMap<String, i32>,
        #[serde(default)]
        pub rounds_played_source: Option<String>,
        #[serde(default)]
        pub rounds_played_fallback_rounds: Option<i32>,
        #[serde(default)]
        pub player_summaries: HashMap<String, PlayerSummary>,
        pub rounds: Vec<RoundData>,
    }

    fn default_schema_version() -> i32 {
        3
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    pub struct TeamInfo {
        pub team_id: i32,
        pub team_name: String,
        pub team_side: String,
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    pub struct RoundData {
        pub round_number: i32,
        pub winner_team: String,
        pub winner_side: String,
        pub round_score: HashMap<String, i32>,
        pub player_states: HashMap<String, PlayerState>,
        pub events: Vec<RoundEvent>,
        pub player_stats: HashMap<String, RoundPlayerStats>,
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    pub struct PlayerState {
        pub player_id: u64,
        pub player_name: String,
        pub team: TeamInfo,
        pub starting_money: i32,
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    pub struct RoundPlayerStats {
        pub kills: i32,
        pub deaths: i32,
        pub assists: i32,
        pub damage: i32,
    }

    #[derive(Debug, Clone, Default, Deserialize, Serialize)]
    pub struct PlayerSummary {
        pub player_id: u64,
        pub player_name: String,
        pub team: Option<TeamInfo>,
        #[serde(default)]
        pub kills: i32,
        #[serde(default)]
        pub deaths: i32,
        #[serde(default)]
        pub assists: i32,
        #[serde(default)]
        pub headshot_kills: i32,
        #[serde(default)]
        pub flash_assists: i32,
        #[serde(default)]
        pub damage_dealt: i32,
        #[serde(default)]
        pub utility_damage: i32,
        /// Absent in schema_version <= 3 output (= every round of the map).
        #[serde(default)]
        pub rounds_played: Option<i32>,
        #[serde(default)]
        pub adr: f64,
        #[serde(default)]
        pub hs_percentage: f64,
        #[serde(default)]
        pub wallbangs: i32,
        #[serde(default)]
        pub smoke_kills: i32,
        #[serde(default)]
        pub blind_kills: i32,
        #[serde(default)]
        pub blinded_kills: i32,
        #[serde(default)]
        pub flash_duration: f64,
        #[serde(default)]
        pub enemies_flashed: i32,
        #[serde(default)]
        pub bomb_plants: i32,
        #[serde(default)]
        pub bomb_defuses: i32,
        #[serde(default)]
        pub outgoing_interactions: HashMap<String, PlayerInteraction>,
        #[serde(default)]
        pub incoming_interactions: HashMap<String, PlayerInteraction>,
        #[serde(default)]
        pub weapon_kills: HashMap<String, i32>,
    }

    #[derive(Debug, Clone, Default, Deserialize, Serialize)]
    pub struct PlayerInteraction {
        #[serde(default)]
        pub killed: Option<i32>,
        #[serde(default)]
        pub assisted: Option<i32>,
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    pub struct RoundEvent {
        pub event_type: String,
        pub event_time: f64,
        #[serde(default)]
        pub source_player_id: Option<u64>,
        #[serde(default)]
        pub target_player_id: Option<u64>,
        #[serde(default)]
        pub weapon: Option<String>,
        #[serde(default)]
        pub weapon_type: Option<i32>,
        #[serde(default)]
        pub is_headshot: Option<bool>,
        #[serde(default)]
        pub attributes: Option<serde_json::Value>,
    }
}

fn sample_stats() -> DemoStats {
    let team1 = TeamInfo {
        team_id: 1,
        team_name: "team_Alpha".to_string(),
        team_side: "CT".to_string(),
    };
    let team2 = TeamInfo {
        team_id: 2,
        team_name: "team_Beta".to_string(),
        team_side: "T".to_string(),
    };
    let mut teams = BTreeMap::new();
    teams.insert(team1.team_name.clone(), team1.clone());
    teams.insert(team2.team_name.clone(), team2.clone());
    let mut final_score = BTreeMap::new();
    final_score.insert(team1.team_name.clone(), 1);
    final_score.insert(team2.team_name.clone(), 0);

    let sid = 76561198000000001u64;
    let mut weapon_kills = BTreeMap::new();
    weapon_kills.insert("ak47".to_string(), 1);
    weapon_kills.insert("knife".to_string(), 1);
    let mut player_summaries = BTreeMap::new();
    player_summaries.insert(
        sid.to_string(),
        PlayerSummary {
            player_id: sid,
            player_name: "Player1".to_string(),
            team: Some(team1.clone()),
            kills: 2,
            deaths: 1,
            damage_dealt: 205,
            rounds_played: 1,
            adr: 205.0,
            hs_percentage: 50.0,
            blind_kills: 1,
            blinded_kills: 1,
            weapon_kills,
            ..Default::default()
        },
    );

    let mut player_states = BTreeMap::new();
    player_states.insert(
        sid.to_string(),
        PlayerState {
            player_id: sid,
            player_name: "Player1".to_string(),
            team: team1.clone(),
            starting_money: 0,
        },
    );
    let mut player_stats = BTreeMap::new();
    player_stats.insert(
        sid.to_string(),
        RoundPlayerStats {
            kills: 2,
            deaths: 1,
            assists: 0,
            damage: 205,
        },
    );
    let mut round_score = BTreeMap::new();
    round_score.insert(team1.team_name.clone(), 1);
    round_score.insert(team2.team_name.clone(), 0);

    DemoStats {
        schema_version: SCHEMA_VERSION,
        map: "de_inferno".to_string(),
        match_date: "2024-09-14T20:17:30Z".to_string(),
        demo_file: "2024-09-14_20-17-30_9_de_inferno_team_Alpha_vs_team_Beta.dem.bz2".to_string(),
        match_id: "match_20240914-201730_0011aabb".to_string(),
        teams,
        final_score,
        rounds_played_source: "sampled".to_string(),
        rounds_played_fallback_rounds: 0,
        player_summaries,
        rounds: vec![RoundData {
            round_number: 1,
            winner_team: team1.team_name.clone(),
            winner_side: "CT".to_string(),
            round_score,
            player_states,
            events: vec![RoundEvent {
                event_type: "kill".to_string(),
                event_time: 23.5,
                source_player_id: Some(sid),
                target_player_id: Some(76561198000000002),
                weapon: Some("ak47".to_string()),
                is_headshot: Some(true),
            }],
            player_stats,
        }],
        quality: None,
    }
}

fn roundtrip(stats: &DemoStats) -> consumer::Cs2DemoStats {
    let json = serde_json::to_string(stats).expect("serialize");
    serde_json::from_str(&json).expect("consumer must deserialize our output")
}

#[test]
fn synthetic_output_deserializes_through_consumer_structs() {
    let mut stats = sample_stats();
    // The additive `quality` report must not break the schema-4 consumer.
    stats.quality = Some(portal_demo_stats::quality::assess(&stats, None));
    assert!(serde_json::to_string(&stats)
        .unwrap()
        .contains("\"quality\""));
    let parsed = roundtrip(&stats);

    assert_eq!(parsed.schema_version, 4);
    assert_eq!(parsed.map, "de_inferno");
    assert_eq!(parsed.match_date, "2024-09-14T20:17:30Z");
    assert_eq!(parsed.teams.len(), 2);
    assert_eq!(parsed.final_score["team_Alpha"], 1);
    assert_eq!(parsed.rounds.len(), 1);
    let round = &parsed.rounds[0];
    assert_eq!(round.round_number, 1);
    assert_eq!(round.winner_team, "team_Alpha");
    assert_eq!(round.winner_side, "CT");
    assert_eq!(round.player_states["76561198000000001"].starting_money, 0);
    assert_eq!(round.player_stats["76561198000000001"].kills, 2);
    assert_eq!(round.events[0].event_type, "kill");
    assert_eq!(round.events[0].is_headshot, Some(true));
    let ps = &parsed.player_summaries["76561198000000001"];
    assert_eq!(ps.player_id, 76561198000000001);
    assert_eq!(ps.kills, 2);
    assert_eq!(ps.team.as_ref().unwrap().team_id, 1);
    assert_eq!(ps.rounds_played, Some(1));
    assert_eq!(parsed.rounds_played_source.as_deref(), Some("sampled"));
    assert_eq!(parsed.rounds_played_fallback_rounds, Some(0));
    assert_eq!(ps.blind_kills, 1);
    assert_eq!(ps.blinded_kills, 1);
    // weapon_kills round-trips through the consumer's serde-default HashMap.
    assert_eq!(ps.weapon_kills["ak47"], 1);
    assert_eq!(ps.weapon_kills["knife"], 1);
    assert_eq!(ps.weapon_kills.values().sum::<i32>(), ps.kills);
}

/// Round-trip the real generated output (produced by the ignored
/// `real_demo` integration test or the parse-one CLI) when present.
#[test]
fn real_generated_output_deserializes_through_consumer_structs() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/003802311790264582805_1309061287.dem.stats.json");
    let Ok(json) = std::fs::read_to_string(&path) else {
        eprintln!(
            "skipping: {} not present (run the ignored real_demo test first)",
            path.display()
        );
        return;
    };
    let parsed: consumer::Cs2DemoStats =
        serde_json::from_str(&json).expect("consumer must deserialize real generated output");
    assert_eq!(parsed.schema_version, SCHEMA_VERSION);
    assert!(!parsed.map.is_empty());
    assert_eq!(parsed.teams.len(), 2);
    assert_eq!(parsed.player_summaries.len(), 10);
    assert!(!parsed.rounds.is_empty());
    let total: i32 = parsed.final_score.values().sum();
    assert_eq!(total, parsed.rounds.len() as i32);
    assert_eq!(parsed.rounds_played_source.as_deref(), Some("sampled"));
    // Consumer helper-style checks: every round references known team names.
    for round in &parsed.rounds {
        assert!(parsed.teams.contains_key(&round.winner_team));
        assert_eq!(round.player_states.len(), 10);
        assert_eq!(round.player_stats.len(), 10);
    }
    // weapon_kills invariants. Stats files generated before weapon_kills
    // existed deserialize with empty maps (serde-default), so only enforce
    // the sum invariant when the map is populated.
    for ps in parsed.player_summaries.values() {
        if !ps.weapon_kills.is_empty() {
            assert_eq!(
                ps.weapon_kills.values().sum::<i32>(),
                ps.kills,
                "{}: weapon_kills must sum to kills",
                ps.player_name
            );
            for key in ps.weapon_kills.keys() {
                assert!(
                    !key.starts_with("weapon_") && *key == key.to_ascii_lowercase(),
                    "unnormalized weapon key: {key}"
                );
            }
        }
        assert!(ps.blind_kills <= ps.kills);
        assert!(ps.blinded_kills <= ps.kills);
        // Per-player rounds played: present, positive, at most the map.
        let rp = ps.rounds_played.expect("rounds_played present");
        assert!(
            (1..=parsed.rounds.len() as i32).contains(&rp),
            "{}: rounds_played {rp}",
            ps.player_name
        );
    }
}

/// A schema_version 3 document (no `rounds_played`) still deserializes; the
/// consumer reads the missing field as `None` (= every round of the map).
#[test]
fn v3_output_without_rounds_played_still_deserializes() {
    let mut value = serde_json::to_value(sample_stats()).unwrap();
    value["schema_version"] = 3.into();
    let obj = value.as_object_mut().unwrap();
    obj.remove("rounds_played_source");
    obj.remove("rounds_played_fallback_rounds");
    for ps in value["player_summaries"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        ps.as_object_mut().unwrap().remove("rounds_played");
    }
    let parsed: consumer::Cs2DemoStats = serde_json::from_value(value).unwrap();
    assert_eq!(parsed.schema_version, 3);
    assert_eq!(
        parsed.player_summaries["76561198000000001"].rounds_played,
        None
    );
}
