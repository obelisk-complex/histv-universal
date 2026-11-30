# gtk3-macros (HISTV fork)

crate: gtk3-macros
version: 0.18.2
sha256: 52ff3c5b21f14f0736fed6dcfc0bfb4225ebf5725f3c0209edeec181e4d73e9d
upstream: https://github.com/gtk-rs/gtk3-rs
licence: MIT (see LICENSE)

Unpacked from `https://static.crates.io/crates/gtk3-macros/gtk3-macros-0.18.2.crate`
and checked against the `checksum` in `src-tauri/Cargo.lock` before the change.

## Why

`gtk3-macros` 0.18 (GTK 3 bindings, held by `tauri` on Linux) depends on the
unmaintained `proc-macro-error` (RUSTSEC-2024-0370). The fork reports macro
errors through a small private module instead. The gtk-rs 0.18 line is frozen;
the fork is deleted when Tauri moves to gtk 0.19.

## Changes

See `changes.diff`:

- `src/diag.rs` (new): `abort_span!`, `abort_call_site!` and the `entry` wrapper,
  modelled on proc-macro-error 1.0.4 (same design as the glib-macros fork).
  Unit tests cover message text and panic pass-through.
- `src/lib.rs`: the `#[proc_macro_error]` entry point calls `diag::entry`;
  `#![allow(dead_code)]` keeps two upstream dead-field warnings out of every build.
- `src/composite_template_derive.rs`: `use` line points at `diag`; the one call
  site that passes a `Span` uses `abort_span!`.
- `Cargo.toml`: `proc-macro-error` removed; `doctest = false` (the one doc test reads
  `src/composite_template.ui`, which the published crate excludes); `trybuild2`
  dev-dependency and a `[[test]]` entry added (upstream has `autotests = false` and no tests);
  `[patch.crates-io]` makes the `gtk` dev-dependency (and the trybuild2
  projects, which copy that section) use this fork.
- `tests/abort.rs` (new): end-to-end compile-fail cases, one per kind of abort,
  with the location and underline in the expected text.

The text, location and underline of every error in `tests/abort.rs` were
compared against the unmodified crate and are identical. Generated code for valid
input is untouched.

The fork's own `Cargo.lock` still holds the registry `glib-macros` (and with it
`proc-macro-error`) through the `gtk` dev-dependency; that graph is test-only
and never part of the HISTV build.

## Checks

- `cd src-tauri/vendor/gtk3-macros && cargo test --locked` (CI job `fork-tests`)
- `src-tauri/vendor/fork-provenance.sh check gtk3-macros` (CI job `fork-provenance`)
- Delete the fork when Tauri is on gtk 0.19; see `../REGISTER.md`.
