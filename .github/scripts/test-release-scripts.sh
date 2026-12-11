#!/usr/bin/env bash
# Check the release scripts against known answers: the version a tag names, the commits a tag
# may point at, the image tags a release sets, the version the binaries report, and that the
# release workflow pushes the image it tested.
#
#   .github/scripts/test-release-scripts.sh
#
# Runs from the repository root, needs bash and git only, and prints each check; exits 1 when one
# fails.
set -uo pipefail

dir="$(cd "$(dirname "$0")" && pwd)"
failed=0
checks=0

expect() {
    local label="$1" want="$2" got="$3"
    checks=$((checks + 1))
    if [ "$got" = "$want" ]; then
        echo "ok $label: $got"
    else
        echo "FAIL $label: expected '$want', got '$got'"
        failed=$((failed + 1))
    fi
}

# release-version.sh, against a manifest of version 0.1.0.
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
printf '[workspace]\n[workspace.package]\nversion = "0.1.0"\n' > "$work/Cargo.toml"
version() {
    bash "$dir/release-version.sh" "$1" "$work/Cargo.toml" 2>/dev/null || echo refused
}
expect "version v0.1.0-beta.20" "0.1.0-beta.20" "$(version v0.1.0-beta.20)"
expect "version v0.1.0" "0.1.0" "$(version v0.1.0)"
expect "version v0.1.1 (not the workspace version)" refused "$(version v0.1.1)"
expect "version v0.1.0-rc.1" refused "$(version v0.1.0-rc.1)"
expect "version v0.1.0-beta.01" refused "$(version v0.1.0-beta.01)"
# shellcheck disable=SC2016 # the tag is meant to hold the text of a command, unexpanded
expect "version with a command after it" refused "$(version 'v0.1.0-beta.2$(id)')"
expect "version with text after it" refused "$(version 'v0.1.0-beta.2 x')"

# release-tags.sh.
tags() {
    bash "$dir/release-tags.sh" "$@" 2>/dev/null | tr '\n' ' ' | sed 's/ $//' || true
}
older="v0.1.0-beta.17 v0.1.0-beta.18 v0.1.0-beta.19"
# shellcheck disable=SC2086
{
    expect "tags of the newest pre-release" "0.1.0-beta.20 latest" "$(tags v0.1.0-beta.20 $older)"
    expect "tags of an older pre-release" "0.1.0-beta.5" "$(tags v0.1.0-beta.5 $older)"
    expect "tags of a stable release after its pre-releases" "0.1.0 0.1 latest" "$(tags v0.1.0 $older)"
    expect "tags of an older stable release" "0.1.1 0.1" "$(tags v0.1.1 v0.1.0 v0.1.1 v0.2.0-beta.1)"
    expect "tags of a stable release under a newer one of its series" "0.1.2" \
        "$(tags v0.1.2 v0.1.0 v0.1.3 v0.2.0)"
    expect "tags of a pre-release of a new series" "0.2.0-beta.2 latest" \
        "$(tags v0.2.0-beta.2 v0.1.0 v0.1.1 v0.2.0-beta.1)"
    expect "tags with other tags in the repository" "0.2.1 0.2 latest" \
        "$(tags v0.2.1 v0.2.0 not-a-version v0.3.0-rc.1)"
}
expect "tags of a malformed tag" "" "$(tags v0.1.0-rc.1)"

# release-reachable.sh, in a repository of its own: master, and a commit off it.
repo="$work/repo"
git init -q "$repo"
(
    cd "$repo" || exit 1
    git config user.name test
    git config user.email test@example.com
    git commit -q --allow-empty -m one
    git commit -q --allow-empty -m two
    git update-ref refs/remotes/origin/master HEAD
    git tag v0.1.0-beta.1 HEAD~1
    git tag -a v0.1.0-beta.2 -m annotated HEAD
    git checkout -q -b side HEAD~1
    git commit -q --allow-empty -m side
    git tag v0.1.0-beta.3 HEAD
)
reachable() {
    (cd "$repo" && bash "$dir/release-reachable.sh" "$@" >/dev/null 2>&1) && echo accepted || echo refused
}
expect "a tag on an earlier commit of master" accepted "$(reachable v0.1.0-beta.1)"
expect "an annotated tag on master" accepted "$(reachable v0.1.0-beta.2)"
expect "a tag off master" refused "$(reachable v0.1.0-beta.3)"
expect "a tag that does not exist" refused "$(reachable v9.9.9)"
expect "a branch that does not exist" refused "$(reachable v0.1.0-beta.1 origin/nosuch)"

# release-binary-version.sh, against stand-in binaries that print a fixed --version line.
bins="$work/bins"
mkdir -p "$bins"
stand_in() {
    printf '#!/usr/bin/env bash\necho "%s"\n' "$2" > "$bins/$1"
    chmod +x "$bins/$1"
}
stand_in nusadb-server "nusadb-server 0.1.0-beta.22"
stand_in nusadb-cli "nusadb-cli 0.1.0-beta.22"
stand_in nusadb-cli.exe "nusadb-cli 0.1.0-beta.22"
stand_in old-server "old-server 0.1.0"
printf '#!/usr/bin/env bash\nexit 3\n' > "$bins/failing"
binary_version() {
    bash "$dir/release-binary-version.sh" "$@" >/dev/null 2>&1 && echo accepted || echo refused
}
expect "binaries of the release version" accepted \
    "$(binary_version 0.1.0-beta.22 "$bins/nusadb-server" "$bins/nusadb-cli")"
expect "a Windows binary of the release version" accepted \
    "$(binary_version 0.1.0-beta.22 "$bins/nusadb-cli.exe")"
expect "a binary of the workspace version only" refused \
    "$(binary_version 0.1.0 "$bins/nusadb-server" "$bins/old-server")"
expect "a binary of another version" refused "$(binary_version 0.1.0-beta.21 "$bins/nusadb-server")"
expect "a binary that does not run" refused "$(binary_version 0.1.0-beta.22 "$bins/failing")"
expect "no binary" refused "$(binary_version 0.1.0-beta.22)"

# The release workflow: every docker/build-push-action step builds with the same build-args and
# cache-from, so the step that pushes reuses the tested build and pushes the image that was tested.
# Each step prints one line: its build-args, then its cache-from ("-" when it has none).
build_steps() {
    awk '
        function flush() {
            if (bp) print (args == "" ? "-" : args) " | " (cache == "" ? "-" : cache)
            bp = 0; args = ""; cache = ""; key = ""
        }
        /^  [A-Za-z0-9_-]+:[[:space:]]*$/ { flush(); next }
        /^[[:space:]]*- [A-Za-z-]+:/ { flush() }
        {
            line = $0
            indent = match(line, /[^ ]/) - 1
            if (key != "" && indent > keyindent) {
                sub(/^[[:space:]]+/, "", line)
                if (key == "build-args") args = args (args == "" ? "" : " ") line
                else cache = cache (cache == "" ? "" : " ") line
                next
            }
            key = ""
        }
        /uses:[[:space:]]*docker\/build-push-action@/ { bp = 1 }
        /^[[:space:]]*(build-args|cache-from):/ {
            name = $0; sub(/^[[:space:]]*/, "", name); sub(/:.*/, "", name)
            value = $0; sub(/^[^:]*:[[:space:]]*/, "", value)
            if (value == "|" || value == ">" || value == "") {
                key = name; keyindent = match($0, /[^ ]/) - 1
            } else if (name == "build-args") {
                args = value
            } else {
                cache = value
            }
        }
        END { flush() }
    ' "$1"
}
same_build() {
    local steps
    steps="$(build_steps "$1")"
    if [ "$(printf '%s\n' "$steps" | grep -c .)" -lt 2 ]; then
        echo "fewer than two build steps"
    elif [ "$(printf '%s\n' "$steps" | sort -u | wc -l | tr -d ' ')" != 1 ]; then
        echo "build steps differ"
    elif ! grep -q 'NUSADB_VERSION=' <<<"$steps"; then
        echo "no NUSADB_VERSION"
    else
        echo same
    fi
}
expect "release workflow builds every image the same way" same \
    "$(same_build "$dir/../workflows/release.yml")"
# step NAME CACHE [ARG...]: a build step; one ARG is written on the build-args line, several as a
# block under it.
step() {
    local name="$1" cache="$2"
    shift 2
    printf '      - name: %s\n        uses: docker/build-push-action@0000 # v7\n        with:\n' "$name"
    printf '          context: .\n'
    if [ "$#" = 1 ]; then
        printf '          build-args: %s\n' "$1"
    elif [ "$#" -gt 1 ]; then
        printf '          build-args: |\n'
        printf '            %s\n' "$@"
    fi
    [ -n "$cache" ] && printf '          cache-from: %s\n' "$cache"
    printf '          provenance: false\n'
}
# shellcheck disable=SC2016 # the workflow expressions are meant to stay unexpanded
{
    {
        printf 'jobs:\n  docker:\n    steps:\n'
        step Build type=gha 'NUSADB_VERSION=${{ v }}'
        printf '      - name: Smoke test\n        run: true\n'
        step Push type=gha
    } > "$work/push-without-args.yml"
    {
        printf 'jobs:\n  docker:\n    steps:\n'
        step Build type=gha 'NUSADB_VERSION=${{ v }}'
        step Push '' 'NUSADB_VERSION=${{ v }}'
    } > "$work/push-without-cache.yml"
    {
        printf 'jobs:\n  docker:\n    steps:\n'
        step Build type=gha 'NUSADB_VERSION=${{ v }}' CARGO_BUILD_JOBS=4
        step Push type=gha 'NUSADB_VERSION=${{ v }}'
    } > "$work/push-with-fewer-args.yml"
    {
        printf 'jobs:\n  docker:\n    steps:\n'
        step Build type=gha 'NUSADB_VERSION=${{ v }}' CARGO_BUILD_JOBS=4
        step Push type=gha 'NUSADB_VERSION=${{ v }}' CARGO_BUILD_JOBS=4
    } > "$work/same-multi-line.yml"
    {
        printf 'jobs:\n  docker:\n    steps:\n'
        step Build type=gha 'NUSADB_VERSION=${{ v }}'
        printf '  other:\n    steps:\n'
        step Push type=gha 'NUSADB_VERSION=${{ w }}'
    } > "$work/push-in-another-job.yml"
}
expect "a push without the build-args of the build" "build steps differ" \
    "$(same_build "$work/push-without-args.yml")"
expect "a push without the cache-from of the build" "build steps differ" \
    "$(same_build "$work/push-without-cache.yml")"
expect "a push with fewer build-args than the build" "build steps differ" \
    "$(same_build "$work/push-with-fewer-args.yml")"
expect "build-args written over several lines" same "$(same_build "$work/same-multi-line.yml")"
expect "a push with another version" "build steps differ" \
    "$(same_build "$work/push-in-another-job.yml")"

echo "$checks checks, $failed failed"
[ "$failed" = 0 ]
