//! Parse a single demo file and print a summary (and optionally the JSON).
//!
//! Usage: parse-one <demo.dem|demo.dem.bz2> [--json <out.json>]
//!        parse-one --check-stats <file.stats.json>...
//!
//! `--check-stats` runs the quality checks on existing stats files (e.g.
//! ones written before the checks existed) and exits 1 if any `failed`.

use bzip2::read::MultiBzDecoder;
use chrono::{DateTime, Utc};
use portal_demo_stats::parse::parse_demo_stats;
use std::io::Read;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--check-stats") {
        check_stats(&args[2..]);
    }
    let Some(path) = args.get(1) else {
        eprintln!("usage: parse-one <demo.dem|demo.dem.bz2> [--json <out.json>]");
        std::process::exit(2);
    };
    let json_out = args
        .iter()
        .position(|a| a == "--json")
        .and_then(|i| args.get(i + 1))
        .cloned();

    let path = std::path::Path::new(path);
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    let mtime: DateTime<Utc> = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| Utc::now());

    let file = std::fs::File::open(path).expect("open demo file");
    let started = std::time::Instant::now();
    let stats = if name.ends_with(".bz2") {
        let mut bytes = Vec::new();
        MultiBzDecoder::new(file)
            .read_to_end(&mut bytes)
            .expect("bunzip2");
        eprintln!("decompressed {} MiB", bytes.len() / (1024 * 1024));
        parse_demo_stats(&bytes, &name, mtime)
    } else {
        let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }.expect("mmap");
        parse_demo_stats(&mmap, &name, mtime)
    };
    let stats = match stats {
        Ok(s) => s,
        Err(e) => {
            eprintln!("parse failed: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("parsed in {:.1}s", started.elapsed().as_secs_f64());

    println!("map:        {}", stats.map);
    println!("match_date: {}", stats.match_date);
    println!("match_id:   {}", stats.match_id);
    println!("demo_file:  {}", stats.demo_file);
    println!("rounds:     {}", stats.rounds.len());
    for (name, info) in &stats.teams {
        println!(
            "team:       {} (id {}, side {}) score {}",
            name,
            info.team_id,
            info.team_side,
            stats.final_score.get(name).copied().unwrap_or(0)
        );
    }
    println!("players:    {}", stats.player_summaries.len());
    let mut players: Vec<_> = stats.player_summaries.values().collect();
    players.sort_by_key(|p| std::cmp::Reverse(p.kills));
    println!(
        "{:<20} {:>4} {:>4} {:>4} {:>5} {:>6} {:>4} {:>4} {:>6} team",
        "name", "K", "D", "A", "HS", "DMG", "UD", "RND", "ADR"
    );
    for p in players {
        println!(
            "{:<20} {:>4} {:>4} {:>4} {:>5} {:>6} {:>4} {:>4} {:>6.1} {}",
            p.player_name,
            p.kills,
            p.deaths,
            p.assists,
            p.headshot_kills,
            p.damage_dealt,
            p.utility_damage,
            p.rounds_played,
            p.adr,
            p.team.as_ref().map(|t| t.team_name.as_str()).unwrap_or("-")
        );
        let weapons: Vec<String> = p
            .weapon_kills
            .iter()
            .map(|(w, n)| format!("{w}:{n}"))
            .collect();
        println!(
            "  weapons[{}] blind:{} blinded:{} smoke:{}",
            weapons.join(" "),
            p.blind_kills,
            p.blinded_kills,
            p.smoke_kills
        );
    }
    let total_score: i32 = stats.final_score.values().sum();
    println!(
        "score sum {} vs rounds {} -> {}",
        total_score,
        stats.rounds.len(),
        if total_score == stats.rounds.len() as i32 {
            "OK"
        } else {
            "MISMATCH"
        }
    );

    if let Some(q) = &stats.quality {
        println!("quality:    {} (checks v{})", q.status, q.version);
        for c in &q.checks {
            println!("  [{:<7}] {:<24} {}", c.status, c.name, c.detail);
        }
    }

    if let Some(out) = json_out {
        std::fs::write(&out, serde_json::to_vec_pretty(&stats).unwrap()).expect("write json");
        eprintln!("wrote {out}");
    }
}

fn check_stats(files: &[String]) -> ! {
    let mut any_failed = false;
    for f in files {
        let stats: portal_demo_stats::schema::DemoStats = match std::fs::read(f)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{f}: unreadable: {e}");
                any_failed = true;
                continue;
            }
        };
        let q = portal_demo_stats::quality::assess(&stats, None);
        any_failed |= q.status == portal_demo_stats::quality::STATUS_FAILED;
        println!("{:<8} {f}", q.status);
        for c in q.checks.iter().filter(|c| !c.passed) {
            println!("  [{:<7}] {:<24} {}", c.status, c.name, c.detail);
        }
    }
    std::process::exit(i32::from(any_failed));
}
