# Vendored demoparser — provenance & regeneration

`vendor/parser` and `vendor/csgoproto` are vendored, in-tree copies of the CS2
demo parser from **[LaihoE/demoparser](https://github.com/LaihoE/demoparser)**,
extracted at:

| | |
|---|---|
| Commit | `ba39cc4` |
| Tag | `v0.41.41` |
| Crates | `parser` (0.1.1) + its path dep `csgoproto` (0.1.5) |
| License | MIT (see `vendor/NOTICE`) |

We vendor rather than depend on a sibling checkout or a git dependency because
upstream's build is **non-hermetic and mutates its own source tree** (see below);
that behaviour is safe in a working copy we control, not in cargo's git cache.

## What we changed vs. pristine upstream

Kept byte-for-byte identical **except**:

1. **Deleted `vendor/csgoproto/build.rs`.** Upstream's build script ran
   `git clone --depth=1 https://github.com/SteamDatabase/GameTracking-CS2` at
   build time (network required, unpinned → non-reproducible) and prost-generated
   `src/protobuf.rs` *into the source tree*. We instead **commit the generated
   `src/protobuf.rs`, `src/maps.rs`, `src/message_type.rs`** (referenced as
   normal modules in `csgoproto/src/lib.rs`), so builds are offline, deterministic
   and network-free. Removed the now-unused `prost-build` build-dependency.

2. **Deleted `vendor/parser/build.rs`.** It ran `cargo run` in `../csgoproto`
   to regenerate `maps.rs`/`message_type.rs` — same story; those files are
   committed.

3. **Dropped the `[profile.*]` tables** from `vendor/parser/Cargo.toml` (cargo
   ignores profiles in path-dependency crates; the root `portal-demo-stats`
   package owns them).

4. **Local Tier-1 performance patches** (byte-identical parser output; see
   `PARSE_OPTIMIZATIONS.md`). These are ours and must be **re-applied on a bump**:
   - `QfMapper.map`: `AHashMap<u32, QuantalizedFloat>` → `Vec<QuantalizedFloat>`
     (dense `0..N` keys; removes a hash+probe per quantized-float decode).
   - `Bitreader::decode_uint64`: stack `[u8; 8]` via `read_n_bytes_mut` instead
     of a heap `Vec` per `Fixed64` decode.
   - `Bitreader::read_string`: pre-sized scratch + single allocation.

5. **Local backports of upstream CS2 format fixes** (needed for demos from CS2
   build 14197, 2026-11-11, and later; without them every such demo fails with
   `EntityNotFound` because the entity bitstream goes out of step). Marked
   `[demo-stats local patch]` in the source; covered by
   `tests/parser_decoders.rs` in the root crate. **Drop them on a bump to an
   upstream rev that contains both commits:**
   - upstream `4ba136a` (#375), "fixed8" encoder: `Decoder::Fixed8Decoder`,
     `Fixed8SignedDecoder`, `Fixed8Unsigned64Decoder` in
     `second_pass/decoder.rs`, applied in `first_pass/sendtables.rs`
     `generate_field_data`. Upstream inlines the remap; we put it in
     `pub fn fixed8_decoder` so the root crate can test it.
   - upstream `4f4b07d` (#382), `"ResourceId_t" => self.find_uint_decoder()`
     in `ConstructorField::find_decoder` (64-bit resource hashes such as
     `CDynamicProp.m_primaryGraphId` were read as 32-bit varints).

## Bumping to a newer upstream

```bash
# From a checkout of LaihoE/demoparser at the desired rev <REV>:
D=/path/to/demoparser
cd /path/to/demo-stats-service
rm -rf vendor/parser vendor/csgoproto
mkdir -p vendor/parser vendor/csgoproto
git -C "$D" archive --format=tar <REV>:src/parser    | tar -x -C vendor/parser
git -C "$D" archive --format=tar <REV>:src/csgoproto | tar -x -C vendor/csgoproto

# Re-apply the hermetic surgery (items 1–3 above):
rm -f vendor/parser/build.rs vendor/csgoproto/build.rs \
      vendor/parser/Cargo.lock vendor/csgoproto/Cargo.lock
#   - drop [build-dependencies] prost-build from vendor/csgoproto/Cargo.toml
#   - drop [profile.*] from vendor/parser/Cargo.toml

# Re-apply the Tier-1 patches (item 4) — or drop them if upstream has landed
# equivalents; verify with the golden output + the parse_demo bench.
# Drop the item 5 backports if <REV> contains 4ba136a and 4f4b07d (keep or port
# tests/parser_decoders.rs accordingly).

# Verify: output unchanged + it still builds.
cargo test --test real_demo -- --ignored --nocapture   # golden invariants
cargo bench --bench parse_demo                          # perf delta
```

`csgoproto`'s generated files are the *pinned schema snapshot* for that upstream
rev — that's the schema pin. Regenerating them from raw `.proto` requires the
GameTracking-CS2 game files upstream cloned; we do not vendor those (multi-MB,
and the service consumes none of the cosmetic maps they feed). If a genuine
schema regeneration is ever needed, do it in an upstream checkout and copy the
resulting `.rs` files back.
