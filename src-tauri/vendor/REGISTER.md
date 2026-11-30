# Vendored forks: maintenance register

Each directory here is a crate that HISTV owns a copy of, wired in through
`[patch.crates-io]` in `src-tauri/Cargo.toml`. Every fork holds its upstream
licence file, `UPSTREAM.md` (crate, version, `.crate` sha256) and `changes.diff`
(per-file unified diffs against the unpacked original).

| Item | Upstream | Removal or revisit trigger | Owner | Next review |
|---|---|---|---|---|
| `vendor/urlpattern` | 0.3.0 | Nothing resolves urlpattern 0.3.0 any more (Tauri upgrade) | Mac User | next Tauri minor release, or 2027-05-29 if sooner |
| `vendor/selectors` | 0.24.0 (MPL-2.0) | Nothing enables `tauri-utils/build` | Linux User | next Tauri minor release, or 2027-05-29 if sooner |
| `vendor/glib-macros` | 0.18.5 | Tauri on gtk 0.19 / glib 0.22 (nothing resolves glib-macros 0.18.5) | Linux User | next Tauri minor release, or 2027-05-29 if sooner |
| `vendor/gtk3-macros` | 0.18.2 | Tauri on gtk 0.19 (nothing resolves gtk3-macros 0.18.2) | Linux User | next Tauri minor release, or 2027-05-29 if sooner |

## Checks

- `ci.yml`, job `audit`: each `vendor/*/` has a licence file; `Cargo.lock` has no `[[patch.unused]]` entry (delete the fork and its `[patch.crates-io]` line when it appears).
- `dev-pins.yml` (push to `ci/dev-pins`): `fork-tests` runs each fork's own suite with `--locked`; `fork-provenance` re-fetches each original and compares `changes.diff`.
- Locally: `src-tauri/vendor/fork-provenance.sh check <name>`; after editing a fork, `... write <name>` regenerates `changes.diff`.

## Consequences of a fork

- Dependabot does not track a path package, and `cargo audit` skips lockfile packages whose source is not the default registry, so an advisory filed against a forked crate is not reported while the fork stays.
- `cargo-sources.json` has no entry for a fork; the Flatpak build reads it from the repository checkout (`type: dir`). Regenerate the file with `tools/generate-cargo-sources.py` after every `Cargo.lock` change.
- `selectors` is MPL-2.0 (the others are MIT): its `LICENSE` is the MPL-2.0 text, added because upstream ships none; per-file headers are intact and each modified file has a "HISTV fork" note. It runs on the build host only and is linked into no distributed binary.
- A fork's lints are not capped by Cargo, so its warnings show in every build.
- `glib-macros` and `gtk3-macros` carry a `[patch.crates-io]` entry for themselves in their own `Cargo.toml`: their `glib` / `gtk` dev-dependencies would otherwise resolve the registry copy, and the end-to-end cases in `tests/abort.rs` would test the original. Cargo ignores the entry when HISTV builds the fork as a dependency.

## Adding or removing a fork

1. Vendor: download the `.crate` from static.crates.io, check its sha256 against `Cargo.lock`, `tar xzf --strip-components=1` it into `vendor/<name>`, apply the change, `cargo generate-lockfile` inside the fork, write `UPSTREAM.md`, run `fork-provenance.sh write <name>`.
2. Add the `[patch.crates-io]` line, `cargo update -p <name>`, check that the package has no `source =` line in `Cargo.lock`, regenerate `cargo-sources.json`, add a row above.
3. To remove: revert the commit that added it (manifest, lockfile, `vendor/`, `cargo-sources.json`, register row together).
