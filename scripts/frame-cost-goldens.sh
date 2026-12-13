#!/usr/bin/env bash
# Golden renders of libmsdf and the apps that use it, for the frame cost
# plan's pixel checks (docs/design/20261212_01_FRAME_COST_PLAN.md, step 2).
#
#   scripts/frame-cost-goldens.sh render <out dir> [app...]
#       Render every app (or the ones named) against THIS libmsdf checkout
#       into <out dir>/<app>/. Prints the apps it did not render and why.
#   scripts/frame-cost-goldens.sh compare <baseline dir> <candidate dir>
#       Compare every PNG pixel for pixel (examples/golden_diff.rs); exits 1
#       if any pixel differs or an image is missing.
#   scripts/frame-cost-goldens.sh check <out dir> [app...]
#       Render twice (<out dir>/run1, <out dir>/run2) and compare them: the
#       renders must be deterministic.
#
# Each app is rendered from a copy of its source under $WORK (its .git,
# target, out and .claude are not copied), with a [patch] appended to the
# copy's workspace manifest that points its libmsdf at this checkout. The
# app's own repository is only read: nothing is written into it.
#
# Environment:
#   WORK              where the app copies go (default: $TMPDIR/frame-cost-goldens)
#   CARGO_TARGET_DIR  shared by every build, so wgpu and the other common
#                     dependencies build once (default: $WORK/target)
#   SRC               where the apps are checked out (default: $HOME/src)
#   FELT_SRC          the Felt checkout to render (default: $SRC/Felt); point
#                     it at a worktree pinned to one commit so Felt's own
#                     changes do not show up as pixel differences
#   MIN_FREE_KB       a build is skipped, and the app listed as "not built:
#                     disk space", when / has less free (default: 1 GiB)

set -euo pipefail

LIBMSDF="$(cd "$(dirname "$0")/.." && pwd)"
SRC="${SRC:-$HOME/src}"
FELT_SRC="${FELT_SRC:-$SRC/Felt}"
WORK="${WORK:-${TMPDIR:-/tmp}/frame-cost-goldens}"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$WORK/target}"
MIN_FREE_KB="${MIN_FREE_KB:-1048576}"

# Every app in the plan's section 9 table that is not rendered here, with
# the reason. The vendored copies are not moving this round (plan amendment
# of 2026-12-12 21:15).
NOT_RENDERED=(
  "highbay|vendored copy of libmsdf in deps/libmsdf, not moving this round"
  "NoblesKeep|vendored copy of libmsdf in deps/libmsdf, not moving this round"
  "sigilweaver|vendored copy of libmsdf in deps/libmsdf, not moving this round"
  "tinytrowel|vendored copy of libmsdf in deps/libmsdf, not moving this round"
  "flankr|no headless render command: its scripted renders are unit tests writing to temporary directories, and it pins libmsdf bd7383d (0.6.2)"
  "flankr-persistent-services|no headless render command (as flankr), pins libmsdf bd7383d (0.6.2)"
  "shottoss s23_screens.morph|not deterministic: two renders of the same build differ (thumbnails and the preview load asynchronously); only background.morph is kept"
)

ALL_APPS=(libmsdf libcontrols felt highbay_nx highbay_nx_rebuild shottoss pomscapade libvoicexn bubble)

free_kb() { df -k / | awk 'NR==2 {print $4}'; }

enough_disk() {
  local free
  free="$(free_kb)"
  if (( free < MIN_FREE_KB )); then
    echo "frame-cost-goldens: $1: only $((free / 1024)) MiB free, not built" >&2
    NOT_RENDERED+=("$1|not built: disk space")
    return 1
  fi
}

# Copy an app's source to $WORK/<name> and point its libmsdf at this checkout.
# $1 = name, $2 = source dir, $3 = manifest (relative) that gets the [patch].
copy_app() {
  local name="$1" src="$2" manifest="$3" dst="$WORK/$1"
  mkdir -p "$dst"
  rsync -a --delete --exclude .git --exclude target --exclude /out \
    --exclude .claude "$src/" "$dst/"
  cat >>"$dst/$manifest" <<EOF

# frame-cost-goldens.sh: this copy builds against the local libmsdf.
[patch."https://github.com/tmzt/libmsdf"]
libmsdf = { path = "$LIBMSDF" }
EOF
  echo "$dst"
}

render_libmsdf() {
  local out="$1/libmsdf"
  (cd "$LIBMSDF" && cargo run --release -q --example golden_scenes -- "$out" >/dev/null)
}

render_libcontrols() {
  local out="$1/libcontrols" dir
  dir="$(copy_app libcontrols "$SRC/libcontrols" Cargo.toml)"
  mkdir -p "$out"
  (cd "$dir" && LIBCONTROLS_EVIDENCE="$out" cargo test --release -q --test drawer_gpu >/dev/null 2>&1)
}

# One scripted Felt render: $1 = out dir, $2 = run name, $3 = script,
# $4.. = cargo run arguments before `--`. Environment for the run is set by
# the caller.
felt_run() {
  local out="$1" name="$2" script="$3"
  shift 3
  mkdir -p "$out/$name"
  cargo run --release -q -p poker-app "$@" --features script -- \
    --morph-script "modules/poker/poker-app/scripts/$script" \
    --morph-out "$out/$name" >"$out/$name.log" 2>&1
  # Only the PNGs are compared; the run's cache and storage are not kept.
  rm -rf "$out/$name/cache" "$out/$name/storage"
}

render_felt() {
  local out="$1/felt" dir
  dir="$(copy_app felt "$FELT_SRC" Cargo.toml)"
  # Felt names adsim by a path relative to its checkout.
  sed -i '' "s#adsim = { path = \"../adsim\" }#adsim = { path = \"$SRC/adsim\" }#" "$dir/Cargo.toml"
  mkdir -p "$out"
  (
    cd "$dir"
    felt_run "$out" board board.morph --example board
    FELT_HEXES=15 FELT_UNLOCKED=11 felt_run "$out" board11 board.morph --example board
    felt_run "$out" boardpan board-pan.morph --example board
    felt_run "$out" boardhop board-hop.morph --example board
    felt_run "$out" table table.morph
    for m in offer step3 step5 marks step8 view; do
      FELT_DECK=$m felt_run "$out" "deck-$m" deck.morph --example deck
      FELT_DECK=$m felt_run "$out" "deckl-$m" deck-landscape.morph --example deck
    done
  )
}

# An absolute path: the renders run from inside the app copies.
abspath() { mkdir -p "$1" && (cd "$1" && pwd); }

# highbay-nx and highbay-nx-rebuild: baychat's scripted screens, from the
# committed bundle ($1 = out dir, $2 = app name, $3 = repository folder).
render_baychat() {
  local out="$1/$2" dir
  dir="$(copy_app "$2" "$SRC/$3" Cargo.toml)"
  mkdir -p "$out"
  (
    cd "$dir"
    for s in rows navigation profile; do
      cargo run --release -q -p bglui-host -- --bundle apps/baychat/baychat.bglb \
        --device galaxy_s24 --device-width 1080 --device-height 2316 --device-pixel-ratio 2 \
        --morph-script "apps/baychat/scripts/$s.morph" --morph-out "$out/$s" >"$out/$s.log" 2>&1
    done
  )
}

render_highbay_nx() { render_baychat "$1" highbay_nx highbay-nx; }
render_highbay_nx_rebuild() { render_baychat "$1" highbay_nx_rebuild highbay-nx-rebuild; }

render_shottoss() {
  local out="$1/shottoss" dir
  dir="$(copy_app shottoss "$SRC/ShotToss" Cargo.toml)"
  # Without --root the desktop build walks ~/Pictures, and how much of it
  # is found by frame 5 is a race: give it an empty root instead.
  mkdir -p "$out" "$WORK/shottoss-empty-root"
  (
    cd "$dir"
    cargo run --release -q -p shottoss --bin shottoss-desktop --features script -- \
      --morph-script app/tests/scripts/background.morph --morph-out "$out/background" \
      --root "$WORK/shottoss-empty-root" \
      >"$out/background.log" 2>&1
  )
}

render_pomscapade() {
  local out="$1/pomscapade" dir
  dir="$(copy_app pomscapade "$SRC/Pomscapade" Cargo.toml)"
  mkdir -p "$out"
  (
    cd "$dir"
    cargo run --release -q -p pom-desktop -- --seed 1 \
      --morph-script crates/pom-desktop/scripts/island1_witness_seed1.morph \
      --morph-out "$out/island1_witness_seed1" >"$out/island1_witness_seed1.log" 2>&1
  )
}

render_libvoicexn() {
  local out="$1/libvoicexn" dir
  dir="$(copy_app libvoicexn "$SRC/libvoicexn" Cargo.toml)"
  # Its scripts live in its out/, which the copy leaves out.
  cp "$SRC/libvoicexn/out/ui.morph" "$dir/ui.morph"
  mkdir -p "$out"
  (
    cd "$dir"
    cargo run --release -q -p voicexn --features libmorph/script -- \
      --morph-script ui.morph --morph-out "$out/ui" >"$out/ui.log" 2>&1
  )
}

render_bubble() {
  local out="$1/bubble" dir
  dir="$(copy_app bubble "$SRC/bubble" Cargo.toml)"
  mkdir -p "$out"
  (
    cd "$dir"
    cargo run --release -q --features script -- --seed 1 --morph-script scripts/shots.morph \
      --morph-out "$out/shots" >"$out/shots.log" 2>&1
  )
}

render() {
  local out
  out="$(abspath "$1")"
  shift
  local apps=("$@")
  (( ${#apps[@]} )) || apps=("${ALL_APPS[@]}")
  mkdir -p "$out"
  for app in "${apps[@]}"; do
    enough_disk "$app" || continue
    echo "frame-cost-goldens: rendering $app" >&2
    # A subshell with -e of its own, so any failing step fails the app
    # (-e is ignored in a function called as an `if` condition).
    set +e
    (set -e; "render_$app" "$out")
    local rc=$?
    set -e
    if (( rc != 0 )) || [[ -z "$(find "$out/$app" -name '*.png' -print -quit 2>/dev/null)" ]]; then
      NOT_RENDERED+=("$app|render failed (see $out/$app)")
    fi
  done
  echo "Not rendered:"
  for entry in "${NOT_RENDERED[@]}"; do
    echo "  ${entry%%|*}: ${entry#*|}"
  done
}

compare() {
  local a b
  a="$(abspath "$1")"
  b="$(abspath "$2")"
  (cd "$LIBMSDF" && cargo run --release -q --example golden_diff -- "$a" "$b")
}

case "${1:-}" in
  render) shift; render "$@" ;;
  compare) shift; compare "$@" ;;
  check)
    shift
    out="$1"
    shift
    render "$out/run1" "$@"
    render "$out/run2" "$@" >/dev/null
    compare "$out/run1" "$out/run2"
    ;;
  *)
    sed -n '2,30p' "$0"
    exit 2
    ;;
esac
