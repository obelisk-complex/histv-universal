#!/usr/bin/env bash
# Provenance of a vendored fork: vendor/<name>/UPSTREAM.md records the crate,
# version and .crate sha256; vendor/<name>/changes.diff is per-file `diff -uN` (sorted) of the
# unpacked original against the fork.
#
#   fork-provenance.sh check <name>   re-fetch the original, verify the sha256,
#                                     and compare the diff hunks with changes.diff
#   fork-provenance.sh write <name>   regenerate changes.diff (after editing the fork)
#
# The ---/+++ header lines carry file timestamps and are left out of the
# comparison. UPSTREAM.md, changes.diff, Cargo.lock and target/ are not part of
# the compared tree.
set -euo pipefail

mode=${1:?usage: fork-provenance.sh check|write <name>}
name=${2:?usage: fork-provenance.sh check|write <name>}
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
fork="$here/$name"
[ -f "$fork/UPSTREAM.md" ] || { echo "missing $fork/UPSTREAM.md" >&2; exit 1; }

field() { sed -n "s/^$1: *//p" "$fork/UPSTREAM.md" | head -n1; }
crate=$(field crate)
version=$(field version)
sha=$(field sha256)
[ -n "$crate" ] && [ -n "$version" ] && [ -n "$sha" ] || { echo "UPSTREAM.md needs crate, version and sha256" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

curl -sSfL -o "$work/orig.crate" "https://static.crates.io/crates/$crate/$crate-$version.crate"
echo "$sha  $work/orig.crate" | sha256sum -c - >/dev/null || { echo "sha256 mismatch for $crate-$version" >&2; exit 1; }
mkdir "$work/a" "$work/b"
tar xzf "$work/orig.crate" --strip-components=1 -C "$work/a"
(cd "$fork" && tar cf - --exclude=./UPSTREAM.md --exclude=./changes.diff --exclude=./Cargo.lock --exclude=./target .) | tar xf - -C "$work/b"

# One `diff -uN` per file in sorted order: `diff -r` walks directories in
# filesystem order, which differs between machines. diff exits 1 when a file
# differs, which is the expected case.
(
  cd "$work"
  export LC_ALL=C
  { (cd a && find . -type f); (cd b && find . -type f); } | sed 's|^\./||' | sort -u |
    while IFS= read -r f; do
      diff -uN "a/$f" "b/$f" || [ $? -eq 1 ]
    done > "$work/fresh.diff"
)
strip() { grep -v -e '^--- ' -e '^+++ ' "$1"; }

case "$mode" in
  write)
    # Keep the file headers, minus the timestamps, so the file is readable.
    sed -E 's/^((---|\+\+\+) [^\t]*)\t.*/\1/' "$work/fresh.diff" > "$fork/changes.diff"
    echo "wrote $fork/changes.diff"
    ;;
  check)
    if diff <(strip "$fork/changes.diff") <(strip "$work/fresh.diff") >/dev/null; then
      echo "$name: provenance ok ($crate $version, sha256 verified, diff hunks match)"
    else
      echo "$name: changes.diff does not match the fork; diff of the two:" >&2
      diff <(strip "$fork/changes.diff") <(strip "$work/fresh.diff") >&2 || true
      exit 1
    fi
    ;;
  *) echo "usage: fork-provenance.sh check|write <name>" >&2; exit 2 ;;
esac
