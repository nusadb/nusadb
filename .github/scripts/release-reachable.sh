#!/usr/bin/env bash
# Refuse a tag whose commit is not on the release branch.
#
#   .github/scripts/release-reachable.sh TAG [BRANCH]
#
# The commit TAG points at must be BRANCH (default: origin/master) or one of its ancestors, so a
# release is built only from a commit that was merged. Needs the history of both: a checkout with
# fetch-depth 0.
set -euo pipefail

tag="${1:?usage: release-reachable.sh TAG [BRANCH]}"
branch="${2:-origin/master}"

if ! commit="$(git rev-parse --verify --quiet "refs/tags/$tag^{commit}")"; then
    echo "error: there is no tag $tag in this checkout" >&2
    exit 1
fi
if ! git rev-parse --verify --quiet "$branch^{commit}" >/dev/null; then
    echo "error: there is no $branch in this checkout; fetch it with its history" >&2
    exit 1
fi
if ! git merge-base --is-ancestor "$commit" "$branch"; then
    echo "error: tag $tag points at $commit, which is not on $branch; tag a commit of $branch" >&2
    exit 1
fi
echo "$tag points at $commit, which is on $branch"
