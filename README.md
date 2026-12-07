# portal-demo-stats

Self-hosted CS2 demo stats service — a drop-in replacement for the external
`demos.cs210mans.uk` service the gaming portal used to depend on.

It watches a demos directory (optionally fed from S3-compatible object
storage), parses CS2 GOTV demos (`.dem` / `.dem.bz2`) with the
[LaihoE demoparser](https://github.com/LaihoE/demoparser) core, aggregates
match statistics, and serves them as JSON in the exact schema the portal's
`portal-plugins` crate deserializes
(`api/crates/portal-plugins/src/games/cs2/demo_stats.rs`, `schema_version: 4`).

This is deliberately a standalone cargo project (not part of the `api`
workspace) so the heavy demo-parser dependency doesn't slow the portal's CI.

## HTTP API

| Endpoint | Description |
|---|---|
| `GET /stats/{demo}.dem.stats.json` | Stats JSON for a parsed demo (404 until parsed). File names are served literally; for `X.dem.bz2` the stats file is `X.dem.stats.json`. |
| `GET /health` | `{"status":"ok","parsed":n,"pending":n,"failed":n,"quality":{"ok":n,"suspect":n,"unchecked":n,"rejected":n}}` |

## Configuration (environment)

| Variable | Default | Description |
|---|---|---|
| `DEMO_STATS_PORT` | `3100` | HTTP listen port (binds `0.0.0.0`). |
| `DEMO_STATS_DATA_DIR` | `./data` | Data directory; the service uses `demos/` and `stats/` subdirectories inside it. |
| `DEMO_STATS_SCAN_INTERVAL_SECS` | `60` | Scan (and S3 poll) interval. |
| `DEMO_STATS_S3_BUCKET` | unset | Enable the S3 source: new `.dem`/`.dem.bz2` objects are downloaded to `demos/`. |
| `DEMO_STATS_S3_ENDPOINT` | unset | Custom S3 endpoint (e.g. Linode Object Storage). |
| `DEMO_STATS_S3_REGION` | `us-east-1` | S3 region. |
| `DEMO_STATS_S3_PREFIX` | empty | Key prefix to list under. |
| `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` | unset | S3 credentials (standard AWS env vars). |
| `METRICS_ADDR` | unset | Loopback Prometheus exporter address (e.g. `127.0.0.1:9466`); empty/unset disables it. Serves `GET /metrics`. |
| `RUST_LOG` | `portal_demo_stats=info` | Log filtering. |

Behavior notes:

- Parsing is CPU-heavy and runs one demo at a time on the blocking pool.
  Each demo takes two parser passes: the game events, then a sample of every
  player's `team_num` at one tick per live round.
- **Rounds played** (`schema_version` 4, since 0.3.0): each player's
  `rounds_played` counts the live (non-warmup) rounds in which their pawn was on
  T or CT at the round's `round_freeze_end` tick (its `round_start` tick
  when there is no freeze-end event). A disconnected player has no pawn, so
  they are not counted for rounds they missed. `adr` is
  `damage_dealt / rounds_played`. Players with **0** rounds played, for example
  someone who was only present in warmup, are **omitted** from the output
  (`player_summaries` and every round's `player_states` / `player_stats`)
  instead of being emitted with a marker. Consumers that ignore
  `rounds_played` still never credit them with a map or a lineup slot. If the
  tick sample is missing for a round, or the sampling pass fails, every
  player is credited with that round, which was the behaviour before 0.3.0.
  The failure is logged at warn, and recorded in the output's top-level
  `rounds_played_source`: `sampled`, `partial_fallback` or
  `fallback_map_total`. The count of affected rounds is in
  `rounds_played_fallback_rounds`. A player who appears on T or CT in a live
  hurt, death or blind event is always credited with that round, even if
  the freeze-end sample missed them, for example someone who joined within
  `mp_join_grace_time`.
- Upgrading does not re-parse demos that already have a stats file. To
  re-parse, move the old `stats/*.dem.stats.json` out of the stats directory.
  The portal-side procedure is in the API repo at
  `docs/runbooks/reparse-demos-rounds-played.md`.
- **Round attribution of gap events** (changed in 0.4.0): a kill, hurt or
  blind between a round's `round_end` and the next round's first
  `round_start` (exit frags, late flashes, bomb-explosion deaths) counts
  for the round that just ended, and its team numbers are read as that
  round's teams. Before 0.4.0 such events went to the next round: that
  round could show an extra kill/death (a player dying twice), and its
  damage was capped against health left over from the gap. Totals of kills
  and deaths do not change, but per-round `player_stats` / `events` and
  `damage_dealt` / `utility_damage` / `adr` change slightly (e.g. +14 to
  +100 damage for some players on the 2026-12-06 dust2 demo). **Re-parse
  demos published by 0.3.x** (move their stats files aside) to get
  consistent numbers; the de_ancient demo of 2026-12-06 must be re-parsed
  regardless, as 0.3.0 merged its teams.
- **Quality checks** (since 0.4.0, `src/quality.rs`, check set version 2):
  every parse is checked before it is written, and the result is added to
  the stats JSON as
  `quality: {version, status, checks: [{name, passed, status, detail}]}`.
  This is additive; `schema_version` stays 4. `status` is the worst check:
  `ok`, `suspect` (implausible but possible) or `failed` (cannot describe a
  real match). Checks:
  - `two_teams`: per map, by `team_id`. Failed if a team has no players;
    suspect if a team has fewer than 3 or more than 8 (subs included).
  - `kills_match_deaths`: failed if kills > deaths, or 0 kills with 10+
    deaths; suspect if kills < 0.85 x deaths.
  - `damage_when_kills`: failed if 0 damage with kills or 10+ deaths;
    suspect if damage per kill is outside 60-250 (with 10+ kills).
  - `score_matches_engine`: `final_score` against the team entities'
    scores (m_iScore) at the last round end. Failed if the totals agree but
    the split differs (rounds credited to the wrong team); suspect if the
    totals differ (e.g. a backup restore replayed rounds).
  - `plausible_final_score`: suspect unless 13-x / 16-x, an MR3 overtime
    finish, a draw at 12+3k / 15+3k, or a team surrendered.
  - `zero_impact_players`: players with deaths but no kills and no damage.
    Failed if that is every player; suspect if 3 or more.

  **Only `failed` is withheld.** A partly wrong team split (say one player
  on the wrong team, kills about 0.8 x deaths) is only `suspect`, and a
  suspect parse is **published** with its `quality` report: the portal has
  to look at `quality.status` to flag it. A `failed` parse is written to
  `stats/rejected/` (not served), recorded in `stats/rejected/index.json`
  with the service and check versions, and logged at error as `REJECTED`;
  its parse budget is spent. At startup, demos rejected by a different
  service or check version get a fresh budget, so a fixed release
  re-parses them once. Metrics: `portal_demo_stats_parse_quality_total{status}`
  per parse and `portal_demo_stats_stats_files{quality}` gauges (`ok`,
  `suspect`, `unchecked`, `rejected`). To audit existing stats files:
  `parse-one --check-stats stats/*.stats.json`.
- Stats files are written atomically (tmp + rename); nothing is written on
  parse failure. A failing demo is tried at most 3 times; the
  counts are kept in `parse-attempts.json` and survive restarts. It is then
  reported in `/health` as `failed` (to retry, delete its entry from that
  file).
- Dropping a demo file into `{data_dir}/demos/` is enough — no S3 required.

## Building

```bash
cargo build --release
```

The demo parser is **vendored in-tree** under `vendor/parser` + `vendor/csgoproto`
(from LaihoE/demoparser @ v0.41.41). The build is self-contained and hermetic —
no sibling checkout, no build-time `git clone` of `SteamDatabase/GameTracking-CS2`,
no network. The generated protobuf bindings are committed; see
`vendor/REGENERATING.md` for provenance, the local performance patches
(`PARSE_OPTIMIZATIONS.md`), and how to bump to a newer upstream.

### Benchmarking

```bash
cargo bench --bench parse_demo                        # end-to-end, rayon MT (as shipped)
RAYON_NUM_THREADS=1 cargo bench --bench parse_demo    # single-threaded (per-core decode)
BENCH_DEMO=/path/to/match.dem cargo bench --bench parse_demo
```
Defaults to the `testdata/` demo, else `vendor/parser/test_demo.dem` (both gitignored).

## Testing

```bash
cargo test                       # unit + schema conformance tests
# with a real demo in testdata/ (gitignored):
cargo test --test real_demo -- --ignored --nocapture
# or parse a single file ad hoc:
cargo run --release --bin parse-one -- testdata/some_match.dem.bz2 --json out.json
```

## Deployment (Debian package + systemd)

Packaging metadata lives in `Cargo.toml` (`[package.metadata.deb]`), modeled
on the portal's `portal-scanner` package:

```bash
cargo install cargo-deb   # once
cargo deb                 # builds target/debian/portal-demo-stats_*.deb
```

The package installs:

- `/usr/bin/portal-demo-stats`
- `lib/systemd/system/portal-demo-stats.service` (hardened unit, runs as the
  `portal` system user, `EnvironmentFile=/etc/portal/demo-stats.env`)
- `/etc/portal/demo-stats.env.example` (postinst seeds
  `/etc/portal/demo-stats.env` from it on first install)
- postinst creates the `portal` user (if absent) and
  `/var/lib/portal-demo-stats/{demos,stats}`.

## Pointing the portal at it

Set the portal's CS2 demo service URL to this host:

```
CS2_DEMO_SERVICE_URL=https://demos.example.org
```

The portal requests `{base}/stats/{demo_name}.dem.stats.json`. Note that in
production the portal validates the URL is **https and non-private**, so put
this service behind TLS (e.g. a reverse proxy with a certificate) on a public
hostname; plain `http://` or private/LAN addresses are only accepted in dev.
