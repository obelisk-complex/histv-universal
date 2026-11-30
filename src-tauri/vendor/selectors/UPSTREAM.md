# selectors (HISTV fork)

crate: selectors
version: 0.24.0
sha256: 0c37578180969d00692904465fb7f6b3d50b9a2b952b87c23d0e2e5cb5013416
upstream: https://github.com/servo/servo (components/selectors)
licence: MPL-2.0 (see LICENSE)

Unpacked from `https://static.crates.io/crates/selectors/selectors-0.24.0.crate`
and checked against the `checksum` in `src-tauri/Cargo.lock` before the change.

## Why

`tauri-utils` (feature `build`) pulls `kuchikiki` and with it `selectors` 0.24.0,
which depends on the unmaintained `fxhash` (RUSTSEC-2025-0057) and, through
`phf_codegen` 0.8 -> `phf_generator` 0.8, on the unsound `rand` 0.7.3
(RUSTSEC-2026-0097). The fork drops both, so 12 lockfile packages leave the build
graph. selectors runs only on the build host, to process HTML at build time; it is
linked into no HISTV binary. The fork is deleted when nothing enables
`tauri-utils/build` any more (a Tauri 2.12 upgrade with `tauri-plugin` 2.6 or
later); see `../REGISTER.md`.

## Licence

selectors is MPL-2.0. Upstream ships no licence file (the notice is in each source
header), so `LICENSE` is the MPL-2.0 text, added here. Every per-file MPL header
is intact. Each modified file carries a one-line "HISTV fork" note directly below
its header, as MPL-2.0 section 3.1 requires; the modified files stay under MPL-2.0.
No distributed executable contains the crate.

## Changes

See `changes.diff`:

- `build.rs` deleted. Its 46-name list of HTML attributes that match ASCII
  case-insensitively is now a sorted `const` slice in `parser.rs`, searched with
  `binary_search` where the generated `phf::Set` was searched. The lookup is by
  exact string, as before.
- `nth_index_cache.rs`: `std::collections::HashMap` with the default hasher in
  place of `fxhash::FxHashMap` (performance only; the cache is keyed by element
  pointer and the results are identical).
- `bloom.rs`: the one unit test hashes with `DefaultHasher` in place of `FxHasher`.
- `lib.rs`: `extern crate fxhash` and `extern crate phf` removed.
- `Cargo.toml`: `build`, `fxhash`, `phf` and the `phf_codegen` build-dependency removed.
- `parser.rs`: three new unit tests: the slice is sorted, free of duplicates and
  equal to the original 46 names (spelled out separately in the test); every name
  is found and a set of neighbouring and absent names is not; end-to-end through
  the selector parser.

No other behaviour changes.

## Checks

- `cd src-tauri/vendor/selectors && cargo test --locked` (CI job `fork-tests`)
- `src-tauri/vendor/fork-provenance.sh check selectors` (CI job `fork-provenance`)
- Delete the fork when nothing enables `tauri-utils/build`; see `../REGISTER.md`.
