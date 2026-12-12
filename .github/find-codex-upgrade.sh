#!/usr/bin/env bash
set -euo pipefail

tag=$1
version=${tag#rust-v}
pulls=$(gh api --paginate --method GET "repos/$GITHUB_REPOSITORY/pulls" \
  -f state=open -f base="$BASE_BRANCH" \
  --jq '.[] | select(.head.repo.id == .base.repo.id) | [.head.ref, .head.sha, .html_url] | @tsv')

while IFS=$'\t' read -r branch sha url; do
  [[ -n $sha ]] || continue
  case "$branch" in
    "chore/upgrade-codex-$version"|"chore/upgrade-codex-$version-"*|"copilot/upgrade-upstream-codex-${version//./-}") ;;
    *)
      pinned=$(gh api "repos/$GITHUB_REPOSITORY/contents/baseline/codex-release.lock.json?ref=$sha" \
        -H 'Accept: application/vnd.github.raw+json' --jq '.tag' 2>/dev/null || true)
      [[ $pinned == "$tag" ]] || continue
      ;;
  esac
  echo "Upgrade already open: $url"
  echo "For unchanged automation PRs, rerun failed CI then the original failed upgrade jobs."
  echo "For stale PRs, review manually or close the PR and dispatch a new run on $BASE_BRANCH."
  exit 0
done <<< "$pulls"
