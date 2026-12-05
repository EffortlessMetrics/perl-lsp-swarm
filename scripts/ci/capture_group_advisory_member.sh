#!/usr/bin/env bash
# Native title already proved the squash tree and queue membership. Bind its
# same-run outputs to this checkout, then read live metadata under read-only scope.
set -euo pipefail
mode="${1:?expected capture or recheck}"
[[ "$mode" == capture || "$mode" == recheck ]]
[[ "$GITHUB_EVENT_NAME" == merge_group && "$GITHUB_REPOSITORY" == EffortlessMetrics/perl-lsp-swarm ]]
[[ "$GITHUB_REPOSITORY_ID" == 1244101844 && "$MEMBER_NUMBER" =~ ^[1-9][0-9]*$ ]]
[[ "$GITHUB_RUN_ID" =~ ^[1-9][0-9]*$ && "$GITHUB_RUN_ATTEMPT" =~ ^[1-9][0-9]*$ ]]
[[ "$MEMBER_METADATA_SHA256" =~ ^[0-9a-f]{64}$ && "$MEMBER_HEAD" =~ ^[0-9a-f]{40}$ ]]
base="$(jq -er '.merge_group.base_sha' "$GITHUB_EVENT_PATH")"
[[ "$base" =~ ^[0-9a-f]{40}$ && "$GITHUB_SHA" =~ ^[0-9a-f]{40}$ ]]
zero=0000000000000000000000000000000000000000
[[ "$MEMBER_HEAD" != "$zero" && "$base" != "$zero" && "$GITHUB_SHA" != "$zero" ]]
[[ "$MEMBER_HEAD" != "$base" && "$MEMBER_HEAD" != "$GITHUB_SHA" && "$GITHUB_SHA" != "$base" ]]
[[ "$GITHUB_REF" == "refs/heads/gh-readonly-queue/main/pr-${MEMBER_NUMBER}-${base}" ]]
[[ "$GITHUB_WORKFLOW_SHA" == "$GITHUB_SHA" &&
   "$GITHUB_WORKFLOW_REF" == "$GITHUB_REPOSITORY/.github/workflows/merge-group-title-check.yml@$GITHUB_REF" ]]
[[ "$MEMBER_SUBJECT" == "$base:$GITHUB_SHA:$GITHUB_RUN_ID:$GITHUB_RUN_ATTEMPT" ]]
jq -e --arg group "$GITHUB_SHA" --arg ref "$GITHUB_REF" '
  .action == "checks_requested" and .repository.id == 1244101844 and
  .merge_group.base_ref == "refs/heads/main" and .merge_group.head_ref == $ref and .merge_group.head_sha == $group
' "$GITHUB_EVENT_PATH" > /dev/null
[[ "$(git rev-parse HEAD)" == "$GITHUB_SHA" && "$(git show -s --format=%P HEAD)" == "$base" ]]

snapshot="$RUNNER_TEMP/advisory-member.json"
temporary="$(mktemp "$RUNNER_TEMP/advisory-member.XXXXXX")"
trap 'rm -f "$temporary"' EXIT
gh api "repos/$GITHUB_REPOSITORY/pulls/$MEMBER_NUMBER" |
  jq -ce --arg base "$base" --arg head "$MEMBER_HEAD" --argjson n "$MEMBER_NUMBER" '
    select(.number == $n and .state == "open" and .draft == false and
           .base.ref == "main" and .base.sha == $base and .head.sha == $head and
           .base.repo.id == 1244101844 and .head.repo.id == 1244101844 and
           (.title | type) == "string" and has("body") and (.body == null or (.body | type) == "string") and
           (.labels | type) == "array" and all(.labels[]; (.name | type) == "string"))
    | {event_name:"pull_request", pull_request:{number,title,body,labels:([.labels[] | {name}] | sort_by(.name)),
                                               base:{ref:.base.ref,sha:.base.sha},head:{sha:.head.sha}}}
  ' > "$temporary"
digest="$(jq -cj '.pull_request | [.title,.body,[.labels[].name]]' "$temporary" | sha256sum | cut -d' ' -f1)"
[[ "$digest" == "$MEMBER_METADATA_SHA256" ]]
api="repos/$GITHUB_REPOSITORY/git/ref"
[[ "$(gh api "$api/heads/main" --jq '.object.sha')" == "$base" ]]
[[ "$(gh api "$api/${GITHUB_REF#refs/}" --jq '.object.sha')" == "$GITHUB_SHA" ]]
if [[ "$mode" == capture ]]; then
  mv "$temporary" "$snapshot"
else
  cmp "$temporary" "$snapshot"
fi
