#!/usr/bin/env bash
# Optional replay data only. The RIPR analysis and quality receipts own the verdict.
set -euo pipefail

for name in RIPR_FRESHNESS_HANDOFF RIPR_FRESHNESS_TOKEN RIPR_GIT_REPOSITORY \
  RIPR_GIT_REV RIPR_VERSION RIPR_BASE_SHA RIPR_EVALUATED_SHA GITHUB_RUN_ID \
  GITHUB_RUN_ATTEMPT MEASUREMENT_IMAGE_ID MEASUREMENT_IMAGE_DIGEST; do
  [[ -n "${!name:-}" ]] || { printf 'RIPR executable export: missing %s\n' "$name" >&2; exit 1; }
done

artifact="$RIPR_FRESHNESS_HANDOFF/ripr-executable"
[[ -d "$RIPR_FRESHNESS_HANDOFF" && ! -L "$RIPR_FRESHNESS_HANDOFF" ]] || exit 1
head="$(git rev-parse --verify HEAD^{commit})"
base="$(git rev-parse --verify "$RIPR_BASE_SHA^{commit}")"
[[ "$head" == "$RIPR_EVALUATED_SHA" && "$base" == "$RIPR_BASE_SHA" ]] || exit 1
# Keep requested install inputs separate from the binary's observed version.
binding="$(jq -n \
  --arg repository "$RIPR_GIT_REPOSITORY" --arg revision "$RIPR_GIT_REV" \
  --arg requested_version "$RIPR_VERSION" --arg base "$base" --arg head "$head" \
  --arg run_id "$GITHUB_RUN_ID" --arg run_attempt "$GITHUB_RUN_ATTEMPT" \
  --arg freshness_token "$RIPR_FRESHNESS_TOKEN" \
  --arg image_id "$MEASUREMENT_IMAGE_ID" --arg image_digest "$MEASUREMENT_IMAGE_DIGEST" \
  '{schema_version: 1, kind: "ripr_executable_diagnostic",
    requested_source: {repository: $repository, revision: $revision, version: $requested_version},
    subject: {base: $base, head: $head},
    run: {id: $run_id, attempt: $run_attempt, freshness_token: $freshness_token},
    image: {id: $image_id, digest: $image_digest}}')"

digest() { sha256sum -- "$1" | cut -d ' ' -f 1; }

verify() {
  [[ -d "$artifact" && ! -L "$artifact" && -f "$artifact/manifest.json" &&
     ! -L "$artifact/manifest.json" && -f "$artifact/ripr" && -x "$artifact/ripr" &&
     ! -L "$artifact/ripr" ]] || return 1
  local members sha bytes
  shopt -s nullglob dotglob
  members=("$artifact"/*)
  [[ "${#members[@]}" -eq 2 ]] || return 1
  sha="$(digest "$artifact/ripr")" || return 1
  bytes="$(stat -c %s -- "$artifact/ripr")" || return 1
  jq -e --argjson binding "$binding" --arg sha "$sha" --argjson bytes "$bytes" '
    (del(.binary, .toolchain) == $binding) and
    (.binary | keys == ["bytes", "file", "observed_version", "sha256"]) and
    .binary.file == "ripr" and .binary.sha256 == $sha and .binary.bytes == $bytes and
    (.binary.observed_version | type == "string" and length > 0) and
    (.toolchain | keys == ["cargo", "rustc"]) and
    (.toolchain.cargo | type == "string" and length > 0) and
    (.toolchain.rustc | type == "string" and length > 0)
  ' "$artifact/manifest.json" >/dev/null
}

case "${1:-}" in
  verify)
    [[ "$#" -eq 1 ]] || exit 1
    verify
    ;;
  export)
    [[ "$#" -eq 6 ]] || exit 1
    binary="$2"; observed_sha="$3"; observed_version="$4"
    rustc_version="$5"; cargo_version="$6"
    # Invalidate a previous export before any new copy can fail. Partial files
    # live outside the uploaded directory, which appears only after verification.
    rm -rf -- "$artifact"
    [[ -f "$binary" && -x "$binary" && ! -L "$binary" &&
       "$observed_sha" =~ ^[0-9a-f]{64}$ && -n "$observed_version" &&
       -n "$rustc_version" && -n "$cargo_version" ]] || exit 1
    [[ "$(digest "$binary")" == "$observed_sha" ]] || exit 1
    stage="$(mktemp -d "$RIPR_FRESHNESS_HANDOFF/.ripr-executable.XXXXXX")"
    trap 'rm -rf -- "$stage"' EXIT
    cp -- "$binary" "$stage/ripr"
    chmod 555 "$stage/ripr"
    [[ "$(digest "$stage/ripr")" == "$observed_sha" &&
       "$(digest "$binary")" == "$observed_sha" ]] || exit 1
    [[ "$("$stage/ripr" --version)" == "$observed_version" ]] || exit 1
    bytes="$(stat -c %s -- "$stage/ripr")"
    jq -n --argjson binding "$binding" --arg sha "$observed_sha" \
      --argjson bytes "$bytes" --arg version "$observed_version" \
      --arg rustc "$rustc_version" --arg cargo "$cargo_version" \
      '$binding + {binary: {file: "ripr", sha256: $sha, bytes: $bytes, observed_version: $version},
        toolchain: {rustc: $rustc, cargo: $cargo}}' > "$stage/manifest.json"
    # The container writes as root; the host uploader must be able to read it.
    chmod 444 "$stage/manifest.json"
    chmod 755 "$stage"
    mv -T -- "$stage" "$artifact"
    verify
    ;;
  *) printf 'usage: %s export BINARY SHA256 VERSION RUSTC CARGO | verify\n' "$0" >&2; exit 1 ;;
esac
