#!/usr/bin/env bash

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mode="${1:-}"

cd "$repo_root"

case "$mode" in
  core)
    cargo test --workspace --locked --lib --examples --quiet
    exec cargo test --workspace --locked --doc --quiet
    ;;
  warder)
    # Warder tests build restrict_lang with --offline, so every workspace
    # dependency must already be in the cargo registry cache.
    cargo fetch --locked
    exec cargo test -p warder --locked --quiet -- --test-threads=1
    ;;
  integration)
    shard_index="${2:-}"
    shard_count="${3:-}"
    if [[ ! "$shard_index" =~ ^[0-9]+$ || ! "$shard_count" =~ ^[1-9][0-9]*$ ]]; then
      echo "Usage: bash scripts/ci-test-shard.sh integration INDEX COUNT" >&2
      exit 2
    fi
    if ((shard_index >= shard_count)); then
      echo "INDEX must be smaller than COUNT" >&2
      exit 2
    fi

    # Test targets are few and very uneven (integration_07 and the two language
    # groups take most of the time), so a round-robin over the sorted list would
    # put the slow ones together. Assign targets greedily, slowest first, to the
    # least loaded shard. Weights are approximate serial seconds from a local
    # run; a target missing from this list gets the default weight and is still
    # run, so a new target is never dropped.
    default_weight=5
    weights="
42 integration_07
28 scopes_and_values
25 language_features
4 integration_01
4 programs_and_std
3 integration_05
2 integration_03
2 quality_gates
1 components
"

    sorted_targets=()
    while IFS= read -r line; do
      sorted_targets+=("$line")
    done < <(
      while IFS= read -r test_file; do
        target="${test_file#tests/}"
        target="${target%.rs}"
        weight="$(awk -v t="$target" -v d="$default_weight" \
          '$2 == t { found = $1 } END { print (found == "" ? d : found) }' <<<"$weights")"
        echo "$weight $target"
      done < <(find tests -maxdepth 1 -type f -name '*.rs' -print | LC_ALL=C sort) |
        LC_ALL=C sort -k1,1nr -k2,2
    )

    shard_loads=()
    for ((i = 0; i < shard_count; i++)); do
      shard_loads+=(0)
    done

    cargo_args=(cargo test -p restrict_lang --locked --quiet)
    selected_targets=()
    for entry in "${sorted_targets[@]}"; do
      weight="${entry%% *}"
      target="${entry#* }"
      lightest=0
      for ((i = 1; i < shard_count; i++)); do
        if ((shard_loads[i] < shard_loads[lightest])); then
          lightest=$i
        fi
      done
      shard_loads[lightest]=$((shard_loads[lightest] + weight))
      if ((lightest == shard_index)); then
        cargo_args+=(--test "$target")
        selected_targets+=("$target")
      fi
    done

    if ((${#selected_targets[@]} == 0)); then
      echo "Integration shard $shard_index/$shard_count selected no tests" >&2
      exit 2
    fi

    echo "Integration shard $((shard_index + 1))/$shard_count: ${#selected_targets[@]} targets"
    printf '  %s\n' "${selected_targets[@]}"
    cargo_args+=(-- --test-threads=1)
    exec "${cargo_args[@]}"
    ;;
  *)
    echo "Usage: bash scripts/ci-test-shard.sh core|warder|integration INDEX COUNT" >&2
    exit 2
    ;;
esac
