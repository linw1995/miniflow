#!/usr/bin/env bash

# Publish the release package set to a Cargo registry in dependency order.
#
# Cargo resolves every dependency of a package against the registry while packaging, so each
# dependency must already be published and indexed before its dependents are uploaded. That
# includes dev-dependencies: packaging fails when a dev-dependency cannot be resolved.
# This script derives the order from workspace metadata, skips versions that are already
# published, and waits for each upload to become resolvable before continuing.

set -euo pipefail

usage() {
  cat <<USAGE
Usage: $(basename "${BASH_SOURCE[0]}") [--dry-run] [--registry <name>] [--package <name>]...

Publishes the miniflow release package set to a Cargo registry in dependency order.

Options:
  --dry-run          Package and resolve dependencies without uploading.
  --registry <name>  Registry to publish to (default: crates-io).
  --package <name>   Publish only this package and its workspace dependencies.
                     Repeatable. Defaults to every release package.
  -h, --help         Show this help.

Authentication uses the registry token from the Cargo environment, for example
CARGO_REGISTRY_TOKEN for crates.io.
USAGE
}

dry_run=false
registry="crates-io"
selected=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run)
      dry_run=true
      shift
      ;;
    --registry)
      if [[ $# -lt 2 || -z "$2" ]]; then
        usage >&2
        exit 2
      fi
      registry="$2"
      shift 2
      ;;
    --package)
      if [[ $# -lt 2 || -z "$2" ]]; then
        usage >&2
        exit 2
      fi
      selected+=("$2")
      shift 2
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      exit 2
      ;;
  esac
done

workspace_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cargo_bin="${CARGO:-cargo}"
case "$cargo_bin" in
  /*) ;;
  */*) cargo_bin="$PWD/$cargo_bin" ;;
esac

# Every publishable workspace package a distributed CLI or bundled example resolves from the
# registry. Order is derived from metadata, not from this list. The release scope stays explicit
# rather than inferred from workspace membership, so tool-only packages such as mfn-test-affected
# and miniflow-chat-ui are never published. scripts/check-release-support.sh checks the library
# subset of this set; mf-cli is binary-only and cannot be a probe dependency.
release_packages=(
  mf-runtime-derive
  mf-telemetry
  mf-runtime
  mf-compiler
  mfn-core
  mfn-code
  mfn-llm
  mfn-mcp
  mfn-deepseek
  mfn-coding
  mfn-server
  mf-chat
  mf-tui
  mf-protocol
  mf-web
  mf-cli
)

if [[ ${#selected[@]} -eq 0 ]]; then
  selected=("${release_packages[@]}")
fi

metadata="$("$cargo_bin" metadata --no-deps --format-version 1 --locked --manifest-path "$workspace_root/Cargo.toml")"
version="$(jq -er '.packages[] | select(.name == "mf-cli") | .version' <<< "$metadata")"
selection="$(printf '%s\n' "${selected[@]}" | jq -R . | jq -s .)"

# Reject a selection that cannot be published as a unit before uploading anything.
problems="$(jq -r --arg cli "$version" --argjson list "$selection" '
  def publishable: (.publish // ["crates-io"]) | index("crates-io") != null;
  (.packages | map({key: .name, value: .}) | from_entries) as $p
  | ($list | map(select($p[.] == null) | "unknown package: \(.)")) as $unknown
  | ($list | map(select($p[.] != null and ($p[.] | publishable | not)) | "not publishable to crates.io: \(.)")) as $blocked
  | ($list | map(select($p[.] != null and $p[.].version != $cli) | "version \($p[.].version) differs from mf-cli \($cli): \(.)")) as $mismatch
  | ($unknown + $blocked + $mismatch)[]
' <<< "$metadata")"
if [[ -n "$problems" ]]; then
  printf 'Cannot publish the requested package set:\n%s\n' "$problems" >&2
  exit 1
fi

# Order the selection so that every workspace dependency precedes its dependents. All
# dependency kinds count, because packaging resolves dev-dependencies against the registry too.
ordered=()
while IFS= read -r name; do
  ordered+=("$name")
done < <(jq -r --argjson list "$selection" '
  (.packages | map({key: .name, value: .}) | from_entries) as $p
  | def deps($n): [$p[$n].dependencies[]? | select(.path != null) | .name] | unique;
  def visit($n; $marks; $out):
      if $marks[$n] == "done" then {marks: $marks, out: $out}
      elif $marks[$n] == "open" then error("dependency cycle at " + $n)
      else
        reduce deps($n)[] as $x ({marks: ($marks + {($n): "open"}), out: $out};
          if .marks[$x] == "open" then error("dependency cycle at " + $x) else visit($x; .marks; .out) end)
        | {marks: (.marks + {($n): "done"}), out: (.out + [$n])}
      end;
  ($list | sort) as $roots
  | reduce $roots[] as $r ({marks: {}, out: []}; visit($r; .marks; .out))
  | .out[]
' <<< "$metadata")

# A registry query must not resolve a local workspace member, or an unpublished version
# would look available. Run it from an empty directory outside the checkout.
probe_dir="$(mktemp -d "${TMPDIR:-/tmp}/mf-publish-probe.XXXXXX")"
trap 'rm -rf "$probe_dir"' EXIT

published_on_registry() {
  (cd "$probe_dir" && "$cargo_bin" info "$1@$version" --registry "$registry" > /dev/null 2>&1)
}

# A dry run verifies packaging, which resolves every dependency against the registry. Point
# the registry at the checkout so an unpublished dependency order can still be validated.
# Only patch what each package depends on, so Cargo does not warn about unused patches.
dry_run_config=()
if [[ "$dry_run" == true ]]; then
  dry_run_config=(--config "$probe_dir/local-patch.toml")
fi

write_local_patch() {
  jq -r --arg name "$1" '
    (.packages | map({key: .name, value: .}) | from_entries) as $p
    # Packaging resolves the own dev-dependencies of the packaged crate, but only normal and
    # build dependencies of everything below it. Keep these lines free of a leading pipe.
    | def deps($n; $dev):
        [$p[$n].dependencies[]? | select(.path != null and ($dev or .kind == null or .kind == "build")) | .name] | unique;
    def closure($n; $dev; $seen):
        if ($seen | index($n)) then $seen
        else reduce deps($n; $dev)[] as $x ($seen + [$n]; closure($x; false; .)) end;
    closure($name; true; []) | .[] | select(. != $name) | "\(.) = { path = \"\($p[.].manifest_path | sub("/Cargo.toml$"; ""))\" }"
  ' <<< "$metadata" > "$probe_dir/local-patch.toml.body"
  {
    printf '[patch.crates-io]\n'
    cat "$probe_dir/local-patch.toml.body"
  } > "$probe_dir/local-patch.toml"
  rm -f "$probe_dir/local-patch.toml.body"
}

printf 'Publishing %d package(s) at version %s to %s\n' "${#ordered[@]}" "$version" "$registry"

# crates.io rate-limits how many new crates may be published in a short window. A rejected
# upload leaves the version unpublished, so wait for the advertised window and retry instead
# of aborting a release that is otherwise fine.
max_attempts="${MF_PUBLISH_MAX_ATTEMPTS:-5}"
max_wait_seconds="${MF_PUBLISH_MAX_WAIT_SECONDS:-3600}"
attempt_log="$probe_dir/publish-attempt.log"

# Seconds until the retry time the registry advertised, or empty when it cannot be parsed.
# GNU date and BSD date spell the same RFC 1123 timestamp differently.
retry_after_delay() {
  local advertised epoch now delay
  advertised="$(sed -n 's/.*[Pp]lease try again after \(.*\) and see.*/\1/p' <<< "$1" | head -n 1)"
  [[ -n "$advertised" ]] || return 0
  epoch="$(date -d "$advertised" +%s 2>/dev/null)" ||
    epoch="$(date -j -f '%a, %d %b %Y %H:%M:%S %Z' "$advertised" +%s 2>/dev/null)" ||
    return 0
  [[ -n "$epoch" ]] || return 0
  now="$(date +%s)"
  delay=$((epoch - now))
  ((delay > 0)) || delay=0
  printf '%s\n' "$delay"
}

publish_with_retry() {
  local name="$1" attempt=1 delay
  while true; do
    : > "$attempt_log"
    # tee keeps the upload progress in the workflow log while leaving it inspectable.
    if "$cargo_bin" publish --package "$name" --registry "$registry" \
      --no-verify --locked --manifest-path "$workspace_root/Cargo.toml" \
      2>&1 | tee "$attempt_log"; then
      return 0
    fi

    # Only a rate limit is worth retrying; every other failure needs a human.
    if ! grep -qiE 'status 429|Too Many Requests' "$attempt_log"; then
      return 1
    fi
    if ((attempt >= max_attempts)); then
      printf '%s hit the %s rate limit %d times; rerun to continue\n' \
        "$name" "$registry" "$max_attempts" >&2
      return 1
    fi

    delay="$(retry_after_delay "$(cat "$attempt_log")")"
    if [[ -z "$delay" ]]; then
      # No advertised window, so back off exponentially from one minute.
      delay=$((60 * 2 ** (attempt - 1)))
    fi
    if ((delay > max_wait_seconds)); then
      printf '%s must wait %ds for the %s rate limit, above the %ds cap; rerun later\n' \
        "$name" "$delay" "$registry" "$max_wait_seconds" >&2
      return 1
    fi

    printf '==> %s was rate limited; retrying in %ds (attempt %d/%d)\n' \
      "$name" "$delay" "$((attempt + 1))" "$max_attempts" >&2
    sleep "$delay"
    attempt=$((attempt + 1))

    # A rejected upload normally leaves nothing behind, but never upload a version twice.
    if published_on_registry "$name"; then
      printf '==> %s %s became available while waiting; skipping the retry\n' "$name" "$version"
      return 0
    fi
  done
}

for name in "${ordered[@]}"; do
  if [[ "$dry_run" == true ]]; then
    printf '==> %s (dry run)\n' "$name"
    write_local_patch "$name"
    "$cargo_bin" publish --package "$name" --registry "$registry" \
      --dry-run --no-verify --locked --manifest-path "$workspace_root/Cargo.toml" \
      "${dry_run_config[@]}"
    continue
  fi

  if published_on_registry "$name"; then
    printf '==> %s %s is already published; skipping\n' "$name" "$version"
    continue
  fi

  printf '==> %s\n' "$name"
  # Cargo polls the index until the upload is resolvable, which is exactly the wait the
  # next package needs before it can resolve this dependency.
  publish_with_retry "$name"

  if ! published_on_registry "$name"; then
    printf '%s %s was uploaded but is not yet resolvable from %s; rerun to continue\n' \
      "$name" "$version" "$registry" >&2
    exit 1
  fi
done

printf 'Published %d package(s) at version %s to %s\n' "${#ordered[@]}" "$version" "$registry"
