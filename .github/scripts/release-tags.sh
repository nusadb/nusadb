#!/usr/bin/env bash
# Print the image tags a release sets, one per line.
#
#   .github/scripts/release-tags.sh TAG [EXISTING_TAG...]
#
# TAG is the release's tag (vX.Y.Z or vX.Y.Z-beta.N); EXISTING_TAG are the repository's version
# tags (TAG among them or not). The release always tags its version. A stable release (no
# pre-release suffix) also tags X.Y when no stable X.Y.* tag is newer, and any release tags
# latest when no version tag is newer, so a release of an older version never moves them back.
# Versions compare as X, Y, Z, then a stable release after its pre-releases, then N.
set -euo pipefail

tag="${1:?usage: release-tags.sh TAG [EXISTING_TAG...]}"
shift

pattern='^v([0-9]+)\.([0-9]+)\.([0-9]+)(-beta\.(0|[1-9][0-9]*))?$'

# "X Y Z S N" for a version tag (S is 1 for a stable release), nothing for any other tag.
key() {
    if [[ "$1" =~ $pattern ]]; then
        if [ -z "${BASH_REMATCH[4]}" ]; then
            echo "${BASH_REMATCH[1]} ${BASH_REMATCH[2]} ${BASH_REMATCH[3]} 1 0"
        else
            echo "${BASH_REMATCH[1]} ${BASH_REMATCH[2]} ${BASH_REMATCH[3]} 0 ${BASH_REMATCH[5]}"
        fi
    fi
}

# Whether version key $1 sorts after version key $2.
newer() {
    local a b
    read -r -a a <<<"$1"
    read -r -a b <<<"$2"
    for i in 0 1 2 3 4; do
        if [ "${a[$i]}" -gt "${b[$i]}" ]; then return 0; fi
        if [ "${a[$i]}" -lt "${b[$i]}" ]; then return 1; fi
    done
    return 1
}

mine="$(key "$tag")"
if [ -z "$mine" ]; then
    echo "error: tag $tag is not vX.Y.Z or vX.Y.Z-beta.N" >&2
    exit 1
fi
read -r major minor _ stable _ <<<"$mine"

latest=1
series=$stable
for other in "$@"; do
    theirs="$(key "$other")"
    [ -n "$theirs" ] || continue
    newer "$theirs" "$mine" || continue
    latest=0
    read -r o_major o_minor _ o_stable _ <<<"$theirs"
    if [ "$o_stable" = 1 ] && [ "$o_major" = "$major" ] && [ "$o_minor" = "$minor" ]; then
        series=0
    fi
done

echo "${tag#v}"
if [ "$series" = 1 ]; then echo "$major.$minor"; fi
if [ "$latest" = 1 ]; then echo latest; fi
