#!/usr/bin/env bash
# Compare zrsh against dash/bash/zsh with hyperfine.
# Usage: benches/run.sh [--runs N] [--warmup N]
set -euo pipefail
cd "$(dirname "$0")/.."

CARGO="${CARGO:-cargo}"
if ! command -v "$CARGO" >/dev/null 2>&1; then
  for d in /nix/store/*rust-default*/bin; do
    if [ -x "$d/cargo" ]; then CARGO="$d/cargo"; break; fi
  done
fi
"$CARGO" build --release
ZRSH="./target/release/zrsh"

DASH="${DASH:-}"
if [ -z "$DASH" ]; then DASH="$(command -v dash || true)"; fi
if [ -z "$DASH" ]; then
  for p in /nix/store/*dash*/bin/dash; do
    if [ -x "$p" ]; then DASH="$p"; break; fi
  done
fi

RUNS=20
WARMUP=2
if [ "${1:-}" = "--runs" ]; then RUNS="$2"; shift 2; fi
if [ "${1:-}" = "--warmup" ]; then WARMUP="$2"; shift 2; fi

hf() {
  local name="$1"; shift
  echo
  echo "== $name =="
  hyperfine --warmup "$WARMUP" --runs "$RUNS" \
    --export-markdown "benches/results-$name.md" "$@"
}

echo "zrsh: $ZRSH"
echo "dash: ${DASH:-not found}"

startup=(
  -n zrsh "$ZRSH -c ':'"
  -n bash "bash -c ':'"
  -n zsh "zsh -c ':'"
)
if [ -n "$DASH" ]; then startup+=( -n dash "$DASH -c ':'" ); fi
hf startup "${startup[@]}"

parse=( -n zrsh "$ZRSH --parse-only benches/fixtures/parse_heavy.sh" )
if [ -n "$DASH" ]; then parse+=( -n dash "$DASH -n benches/fixtures/parse_heavy.sh" ); fi
parse+=(
  -n bash "bash -n benches/fixtures/parse_heavy.sh"
  -n zsh "zsh -n benches/fixtures/parse_heavy.sh"
)
hf parse "${parse[@]}"

for fixture in builtins pipeline external; do
  script="benches/fixtures/$fixture.sh"
  args=( -n zrsh "$ZRSH $script" )
  if [ -n "$DASH" ]; then args+=( -n dash "$DASH $script" ); fi
  args+=(
    -n bash "bash $script"
    -n zsh "zsh $script"
  )
  hf "$fixture" "${args[@]}"
done

echo
echo "Markdown results written to benches/results-*.md"
