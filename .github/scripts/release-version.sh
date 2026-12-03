#!/usr/bin/env bash
# Print the release version a tag names, or refuse the tag.
#
#   .github/scripts/release-version.sh TAG [CARGO_TOML]
#
# TAG must be vX.Y.Z or vX.Y.Z-beta.N, and X.Y.Z must be the workspace version in
# CARGO_TOML (default: Cargo.toml in the current directory). The version is the tag without
# its leading v: v0.1.0-beta.20 gives 0.1.0-beta.20.
set -euo pipefail

tag="${1:?usage: release-version.sh TAG [CARGO_TOML]}"
manifest="${2:-Cargo.toml}"

workspace="$(awk '
    /^\[workspace\.package\]/ { inside = 1; next }
    /^\[/ { inside = 0 }
    inside && /^version[[:space:]]*=/ {
        sub(/^version[[:space:]]*=[[:space:]]*"/, "")
        sub(/".*/, "")
        print
        exit
    }
' "$manifest")"
if [ -z "$workspace" ]; then
    echo "error: $manifest has no version under [workspace.package]" >&2
    exit 1
fi

if [[ ! "$tag" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)(-beta\.(0|[1-9][0-9]*))?$ ]]; then
    echo "error: tag $tag is not vX.Y.Z or vX.Y.Z-beta.N" >&2
    exit 1
fi
if [ "${BASH_REMATCH[1]}" != "$workspace" ]; then
    echo "error: tag $tag does not match the workspace version $workspace in $manifest" >&2
    exit 1
fi

echo "${tag#v}"
