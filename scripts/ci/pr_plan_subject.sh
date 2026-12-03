#!/usr/bin/env bash
# Read the current review subject without executing or checking out PR content.
set -euo pipefail
[[ "$PR_NUMBER" =~ ^[1-9][0-9]*$ && "$BASE_SHA" =~ ^[0-9a-f]{40}$ && "$HEAD_SHA" =~ ^[0-9a-f]{40}$ ]]
[[ "$BASE_REF" == main || "$BASE_REF" == master ]]
[[ "$WORKFLOW_SHA" == "$BASE_SHA" && "$(git rev-parse 'HEAD^{commit}')" == "$BASE_SHA" ]]
repo="repos/$GITHUB_REPOSITORY"
gh api "$repo/git/ref/heads/$BASE_REF" |
  jq -e --arg b "$BASE_SHA" '.object.type == "commit" and .object.sha == $b' >/dev/null
gh api "$repo/pulls/$PR_NUMBER" |
  jq -e --arg n "$PR_NUMBER" --arg b "$BASE_SHA" --arg h "$HEAD_SHA" \
    --arg repo "$GITHUB_REPOSITORY" --arg ref "$BASE_REF" '
      (.number | tostring) == $n and .state == "open" and .draft == false and
      .base.repo.full_name == $repo and .base.ref == $ref and .base.sha == $b and
      .head.sha == $h' >/dev/null
# Keep labels as one line of JSON data. Observe all pages, including an empty first page.
gh api --paginate --slurp "$repo/issues/$PR_NUMBER/labels?per_page=100" |
  jq -ce 'if type == "array" and length > 0 and all(.[]; type == "array") and
             all(.[][]; (.name | type) == "string")
          then [.[][].name] | sort else error("incomplete label response") end'
