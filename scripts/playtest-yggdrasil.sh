#!/usr/bin/env bash
# Run the Dungeon playtest on Yggdrasil: build the test binary once, then run it
# detached under a transient systemd unit that loads the Ghostlight connector key.
#
#   scripts/playtest-yggdrasil.sh [--turns N] [--worlds id,id] [--wall-minutes M]
#                                 [--out DIR] [--rev REV]
#   scripts/playtest-yggdrasil.sh --atlas [--set NAME=VALUE ...] [--rev REV]
#
# --atlas runs the elaboration-only world atlas (playtest::atlas::live_atlas) instead of
# the play-through; each --set becomes an environment variable of the unit. The atlas knobs
# are GHOSTLIGHT_ATLAS_{VAULT,ERA,PERSONS,INSTITUTIONS,POPULATIONS,SWEEPS,SWEEP_SESSIONS,
# SEED_SESSIONS,TOKEN_CAP,CONCURRENCY}; set GHOSTLIGHT_CONTROLLER_MAX_CONCURRENT (the pool Begin
# seeds under) to the same concurrency, or the run refuses to start.
#
# Defaults: every world in crates/ghostlight-dungeon/playtest/plan.json, 12 turns
# per character, 240 minutes of wall time. Run it from a worktree with the
# Eureka skill's ygg-verify.sh reachable as $YGG_VERIFY (default
# ~/.claude/skills/eureka/tools/stopgap/ygg-verify.sh). The launcher clones REV on
# Yggdrasil, builds there, and exits once the unit is running; the unit keeps going.
# Vault copies live under $VAULT_BASE (default ~/ghostlight-playtest/vaults, holding
# AetheriaLore/Aetheria and Delvehold/Delvehold); output goes under $OUT_BASE.
set -euo pipefail

IMAGE=${IMAGE:-eureka-verify-rust:b99d30ec441e}
KEY=${KEY:-/etc/gamecult/claude-connector/connection-ghostlight.key}
CONNECTOR_ADDR=${CONNECTOR_ADDR:-127.0.0.1:4110}
turns=""; worlds=""; wall=""; out=""; rev=""; on_host=0; stamp=""; atlas=0; sets=()
while [ $# -gt 0 ]; do
  case "$1" in
    --turns) turns=$2; shift 2 ;;
    --worlds) worlds=$2; shift 2 ;;
    --wall-minutes) wall=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    --rev) rev=$2; shift 2 ;;
    --on-host) on_host=1; shift ;;
    --stamp) stamp=$2; shift 2 ;;
    --atlas) atlas=1; shift ;;
    --set) sets+=("$2"); shift 2 ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
done

if [ "$on_host" = 0 ]; then
  here=$(cd "$(dirname "$0")/.." && pwd)
  rev=${rev:-$(git -C "$here" rev-parse --short HEAD)}
  stamp=$(date -u +%Y-%m-%dT%H%MZ)
  verify=${YGG_VERIFY:-$HOME/.claude/skills/eureka/tools/stopgap/ygg-verify.sh}
  args="--on-host --rev $rev --stamp $stamp"
  [ -n "$turns" ] && args="$args --turns $turns"
  [ -n "$worlds" ] && args="$args --worlds $worlds"
  [ -n "$wall" ] && args="$args --wall-minutes $wall"
  [ -n "$out" ] && args="$args --out $out"
  [ "$atlas" = 1 ] && args="$args --atlas"
  for kv in "${sets[@]}"; do args="$args --set $kv"; done
  RUN_ON_HOST=1 TIMEOUT=3000 bash "$verify" "$here" "$rev" "$IMAGE" "bash scripts/playtest-yggdrasil.sh $args"
  exit $?
fi

# On the Yggdrasil host, inside the clone of REV.
base=${PLAYTEST_BASE:-$HOME/ghostlight-playtest}
out=${out:-$base/out}
bin_dir=$base/bin
mkdir -p "$bin_dir" "$out"
bin=$bin_dir/ghostlight-dungeon-$rev
if [ ! -x "$bin" ]; then
  sudo docker run --rm --cpus=4 --memory=6g \
    -v "$PWD:/src" -v eureka-cargo-home:/cargo-home -e CARGO_HOME=/cargo-home \
    -v /etc/machine-id:/etc/machine-id:ro -e GIT_CONFIG_COUNT=1 -e GIT_CONFIG_KEY_0=safe.directory -e GIT_CONFIG_VALUE_0='*' \
    -e GHOSTLIGHT_BUILD_COMMIT="$rev" -v "$bin_dir:/out" -w /src "$IMAGE" bash -c '
      set -euo pipefail
      exe=$(cargo test --locked -p ghostlight-dungeon --no-run --message-format=json 2>/out/build.log \
        | grep "\"test\":true" | grep "\"executable\":\"[^\"]*/ghostlight_dungeon-" \
        | sed "s/.*\"executable\":\"\([^\"]*\)\".*/\1/" | tail -1)
      test -n "$exe"
      cp "$exe" /out/ghostlight-dungeon-'"$rev"'
    '
fi
test -x "$bin"

if [ "$atlas" = 1 ]; then kind=atlas; test_name=playtest::atlas::live_atlas; else kind=playtest; test_name=playtest::live_playtest; fi
unit=ghostlight-$kind-$stamp
env_args=(--setenv=GHOSTLIGHT_CONNECTOR_ADDR="$CONNECTOR_ADDR"
  --setenv=GHOSTLIGHT_CONNECTOR_KEY_FILE="/run/credentials/$unit.service/connector-key"
  --setenv=GHOSTLIGHT_VAULT_BASE="${VAULT_BASE:-$base/vaults}"
  --setenv=GHOSTLIGHT_PLAYTEST_OUT="$out" --setenv=GHOSTLIGHT_PLAYTEST_STAMP="$stamp" --setenv=GHOSTLIGHT_ATLAS_STAMP="$stamp")
for kv in "${sets[@]}"; do env_args+=(--setenv="$kv"); done
[ -n "$turns" ] && env_args+=(--setenv=GHOSTLIGHT_PLAYTEST_TURNS="$turns")
[ -n "$worlds" ] && env_args+=(--setenv=GHOSTLIGHT_PLAYTEST_WORLDS="$worlds")
[ -n "$wall" ] && env_args+=(--setenv=GHOSTLIGHT_PLAYTEST_WALL_MINUTES="$wall")
[ -n "${GHOSTLIGHT_CONTROLLER_MAX_CONCURRENT:-}" ] && env_args+=(--setenv=GHOSTLIGHT_CONTROLLER_MAX_CONCURRENT="$GHOSTLIGHT_CONTROLLER_MAX_CONCURRENT")

sudo systemd-run --unit "$unit" --collect --quiet \
  -p User="$(id -un)" -p LoadCredential=connector-key:"$KEY" \
  -p StandardOutput=append:"$out/$stamp.run.log" -p StandardError=append:"$out/$stamp.run.log" \
  "${env_args[@]}" \
  "$bin" --ignored --exact "$test_name" --nocapture --test-threads=1

echo "unit:      $unit"
echo "output:    $out/$stamp"
echo "run log:   $out/$stamp.run.log"
echo "progress:  tail -f $out/$stamp/progress.log"
echo "status:    systemctl status $unit"
