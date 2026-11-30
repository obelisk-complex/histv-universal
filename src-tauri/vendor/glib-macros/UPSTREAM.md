# glib-macros (HISTV fork)

crate: glib-macros
version: 0.18.5
sha256: 0bb0228f477c0900c880fd78c8759b95c7636dbd7842707f49e132378aa2acdc
upstream: https://github.com/gtk-rs/gtk-rs-core
licence: MIT (see LICENSE)

Unpacked from `https://static.crates.io/crates/glib-macros/glib-macros-0.18.5.crate`
and checked against the `checksum` in `src-tauri/Cargo.lock` before the change.

## Why

`glib-macros` 0.18 (GTK 3 bindings, held by `tauri` on Linux) depends on the
unmaintained `proc-macro-error` and `proc-macro-error-attr` (RUSTSEC-2024-0370).
The fork reports macro errors through a small private module instead, so both
crates leave the build graph. The gtk-rs 0.18 line is frozen; the fork is
deleted when Tauri moves to gtk 0.19 / glib 0.22.

## Changes

See `changes.diff`:

- `src/diag.rs` (new): `abort!`, `abort_span!`, `abort_call_site!` and the `entry`
  wrapper, modelled on proc-macro-error 1.0.4. An abort stores the finished
  `compile_error!` tokens in a thread-local slot and unwinds with a private marker;
  `entry` turns the marker back into those tokens and re-raises any other panic.
  Unit tests cover message text, the note form, and panic pass-through.
- `src/lib.rs`: the 12 `#[proc_macro_error]` entry points call `diag::entry`.
- `src/closure.rs`, `src/variant_derive.rs` and the other derive modules: `use`
  lines point at `diag`; the two call sites that pass a `Span` use `abort_span!`.
- `Cargo.toml`: `proc-macro-error` removed; `[patch.crates-io]` makes the `glib`
  dev-dependency (and the trybuild2 projects, which copy that section) use this
  fork, so the tests exercise it and not the registry copy.
- `tests/abort.rs` (new): end-to-end compile-fail cases, one per kind of abort,
  with the location and underline in the expected text.

The text, location and underline of every error in `tests/abort.rs` were
compared against the unmodified crate and are identical. Generated code for valid
input is untouched.

## Checks

- `cd src-tauri/vendor/glib-macros && cargo test --locked` (CI job `fork-tests`)
- `src-tauri/vendor/fork-provenance.sh check glib-macros` (CI job `fork-provenance`)
- Delete the fork when Tauri is on gtk 0.19; see `../REGISTER.md`.
