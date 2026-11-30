# urlpattern (HISTV fork)

crate: urlpattern
version: 0.3.0
sha256: 70acd30e3aa1450bc2eece896ce2ad0d178e9c079493819301573dae3c37ba6d
upstream: https://github.com/denoland/rust-urlpattern
licence: MIT (see LICENSE)

Unpacked from `https://static.crates.io/crates/urlpattern/urlpattern-0.3.0.crate`
and checked against the `checksum` in `src-tauri/Cargo.lock` before the change.

## Why

`tauri-utils` pins urlpattern 0.3.0, which depends on the five unmaintained
`unic-*` crates (RUSTSEC-2025-0075, -0080, -0081, -0098, -0100). The fork
replaces them with `unicode-ident`, which is already in the lockfile.

## Changes

See `changes.diff`:

- `src/tokenizer.rs`: `is_valid_name_codepoint` uses `unicode_ident::is_xid_start`
  / `is_xid_continue` in place of `unic_ucd_ident::is_id_start` / `is_id_continue`;
  two new tests pin the ASCII behaviour and the deliberate difference.
- `Cargo.toml`: `unic-ucd-ident` replaced by `unicode-ident`.
- `.gitignore`: `Cargo.lock` is no longer ignored (the fork's own lockfile is committed).
- `.github/workflows/ci.yml` deleted (inert inside HISTV).

Group names now use `XID_Start` / `XID_Continue` and the current Unicode tables:
a few dozen non-ASCII code points (for example U+037A, U+0E33) stop being valid
in group names, and code points assigned after Unicode 10 become valid. ASCII is
unchanged. HISTV's capabilities contain no remote URL patterns.

## Checks

- `cd src-tauri/vendor/urlpattern && cargo test --locked` (CI job `fork-tests`)
- `src-tauri/vendor/fork-provenance.sh check urlpattern` (CI job `fork-provenance`)
- Delete the fork when nothing resolves urlpattern 0.3.0 any more; see `../REGISTER.md`.
