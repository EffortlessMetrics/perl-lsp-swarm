#!/usr/bin/env bash
# The workflow invokes this read-only step only for prospective publications.
set -euo pipefail

[[ "$GITHUB_SHA" =~ ^[0-9a-f]{40}$ && "$(git rev-parse HEAD)" == "$GITHUB_SHA" ]]
case "$GITHUB_EVENT_NAME" in
  push)
    [[ "$BEFORE_SHA" =~ ^[0-9a-f]{40}$ && "$BEFORE_SHA" != 0000000000000000000000000000000000000000 ]]
    if ! git cat-file -e "$BEFORE_SHA^{commit}" 2>/dev/null; then
      git fetch --no-tags --depth=1 origin "$BEFORE_SHA"
    fi
    prior=$(mktemp -d "${RUNNER_TEMP:?}/pages-before.XXXXXXXX")
    trap 'git worktree remove --force "$prior" >/dev/null' EXIT
    git worktree add --quiet --detach "$prior" "$BEFORE_SHA"
    # Comparing two books with one renderer proves nothing about a transition
    # between renderer versions. That case requires explicit manual intent.
    old_version=$(sed -nE '/^      - name: Install mdBook$/,/^      - name: / {
      s/^          cargo install mdbook --version ([0-9]+\.[0-9]+\.[0-9]+) --locked( \|\| true)?$/\1/p
    }' "$prior/.github/workflows/docs-deploy.yml")
    [[ "$old_version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
    renderer=$(mdbook --version)
    [[ "$renderer" =~ ^mdbook\ v[0-9]+\.[0-9]+\.[0-9]+$ ]]
    if [[ "$renderer" != "mdbook v$old_version" ]]; then
      echo "Renderer changed; use an explicit protected-main dispatch to publish this build."
      exit 0
    fi
    # Link rewriting consults files throughout the previous complete checkout.
    (cd "$prior" && unset GH_TOKEN GITHUB_ENV GITHUB_OUTPUT GITHUB_PATH && bash scripts/populate-book.sh && mdbook build book)
    if diff --no-dereference --brief --recursive "$prior/book/book" book/book; then
      echo "Rendered book is unchanged; retaining the current site."
      exit 0
    else
      status=$?
      [[ $status == 1 ]] || exit "$status"
    fi
    ;;
  workflow_dispatch) ;; # The caller requires the explicit boolean deploy input.
  *) exit 1 ;;
esac

# Repository metadata requires no Pages write or OIDC token. Only a current
# enabled site and the exact live protected tip may admit the environment.
repo=EffortlessMetrics/perl-lsp-swarm
metadata=$(gh api --hostname github.com "repos/$repo")
jq -e --arg repo "$repo" '.id == 1244101844 and .full_name == $repo and .has_pages == true' <<< "$metadata" >/dev/null
site=$(gh api --hostname github.com "repos/$repo/pages")
jq -e --arg url "https://api.github.com/repos/$repo/pages" \
  '.url == $url and .build_type == "workflow" and (.html_url | type == "string" and length > 0)' <<< "$site" >/dev/null
branch=$(gh api --hostname github.com "repos/$repo/branches/main")
jq -e --arg sha "$GITHUB_SHA" '.name == "main" and .protected == true and .commit.sha == $sha' <<< "$branch" >/dev/null
printf 'publish=%s\n' "$GITHUB_SHA" >> "$GITHUB_OUTPUT"
