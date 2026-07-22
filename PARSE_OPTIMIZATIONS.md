# Parser optimizations (demo-stats local)

Local performance work on the vendored parser (`vendor/parser`,
LaihoE/demoparser @ v0.41.41). Upstream's own speedup pass (2.5–3.0× ST, commit
`0c6be8e`) is already included by virtue of vendoring v0.41.41; the changes here
are the **decoder-level** items upstream explicitly deferred to "a future
iteration" (`PARSE_SPEEDUP_BASELINE.md`: *"levers remain … `bitreader.decode`
… hashmap `entry`+`push` churn"*).

All changes are **byte-output-identical** by construction (see below) and are
tagged `[demo-stats Tier-1]` in the source so they can be re-applied on an
upstream bump (`vendor/REGENERATING.md`).

## Method

- Harness: `benches/parse_demo.rs` (criterion), release profile with
  `lto = true, codegen-units = 1`.
- Fixture: the real cs210mans match `testdata/003802311790264582805…dem.bz2`
  (~250 MB decompressed) — the same demo the `real_demo` golden test uses.
- Two thread configs: `Normal` (rayon MT, what the service ships) and
  `RAYON_NUM_THREADS=1` (isolates the per-core decode path the Tier-1 changes
  touch).
- Correctness: `cargo test --release --test real_demo -- --ignored` — tight
  demo-specific invariants (exact 10-player roster, `weapon_kills` sum to
  `kills`, `round_kills == total_kills`, headshots ≤ kills, …).

## Changes

1. **`QfMapper`: `AHashMap<u32, QuantalizedFloat>` → `Vec<QuantalizedFloat>`**
   (`second_pass/decoder.rs`, `first_pass/sendtables.rs`).
   The map keys are a gap-free `0..N` counter assigned as quantized-float fields
   are discovered in the send tables, and the decoder index is a `u8` (≤ 256
   entries). So a `Vec` indexed by position is a drop-in — it removes a hash +
   probe from **every quantized-float decode**, the single most common decoder
   (positions, angles, velocities on every entity every tick).
   *Byte-identical:* same values, same dense indices, `get(k as usize)` returns
   the same element `get(&k)` did.

2. **`Bitreader::decode_uint64`: heap `Vec` → stack `[u8; 8]`**
   (`second_pass/decoder.rs`). `read_n_bytes(8)` allocated a `Vec` per `Fixed64`
   decode; now a stack buffer via the existing `read_n_bytes_mut`.
   *Byte-identical:* same 8 bytes, same `u64::from_ne_bytes`.

3. **`Bitreader::read_string`: pre-sized buffer + single allocation**
   (`second_pass/decoder.rs`). `Vec::with_capacity(32)` skips the first reallocs;
   `into_owned()` drops the extra `Cow`→`String` copy `.to_string()` made.
   *Byte-identical:* same bytes, same lossy-UTF-8 conversion.

Deliberately **not** done (workload-dependent / higher risk, deferred):
per-entity `props` map pre-sizing (the service stores very few props, so a
larger default would only waste memory), the `create_new_entity` baseline
`clone` (low frequency; would need `Arc<[u8]>` across the baseline path), and
intra-demo MT tuning (upstream already ships it; `Normal` uses it).

## Results

Median wall-clock, criterion, same machine/fixture/profile.

| Config | Baseline (v0.41.41) | + Tier-1 | Δ |
|--------|---------------------|----------|-------|
| Multi-threaded (`Normal`)   | 137.9 ms | 132.5 ms | **−3.9%** |
| Single-threaded (`RAYON=1`) | 687.3 ms | 674.7 ms | **−1.8%** |

**Correctness: output byte-identical.** The `real_demo` golden
(`testdata/003802311790264582805…dem.stats.json`) regenerated with
v0.41.41 + Tier-1 `diff`s clean against the copy produced by the original
v0.41.1 parser — i.e. *neither the upstream bump nor these changes moved a
single byte of output* on the real demo. All `real_demo` invariants pass.

### Reading the numbers

The gains are deliberately modest. `ahash` on a small, cache-resident `u32`
map is already ~1–2 ns, so replacing it costs little of the total; the bulk of
decode time is the serial bit-reading itself (not vectorizable — a data
dependency runs through the bit cursor). The wins here are **free and safe**
(byte-identical, no risk) and reduce allocator pressure (`Fixed64` no longer
heap-allocates), which matters most under concurrent multi-demo parsing.

**The real throughput lever is Tier-2: demo-level parallelism in the scanner**
(parse N demos across cores — the service currently parses one at a time). A
single demo's entity stream is serial and already rayon-parallelized upstream
(`Normal` mode, ~4.9× over ST here); the remaining headroom is across demos,
bounded by RAM, and lives in `src/scanner.rs`, not the parser.
