#!/usr/bin/env bash
# Check that each binary reports the release version.
#
#   .github/scripts/release-binary-version.sh VERSION BINARY...
#
# Each BINARY must print exactly "NAME VERSION" for --version, where NAME is its file name
# without a .exe suffix: nusadb-server prints "nusadb-server 0.1.0-beta.22". Prints what each
# one reports; exits 1 when one reports anything else or does not run.
set -uo pipefail

version="${1:?usage: release-binary-version.sh VERSION BINARY...}"
shift
[ $# -ge 1 ] || { echo "usage: release-binary-version.sh VERSION BINARY..." >&2; exit 2; }

failed=0
for binary in "$@"; do
    name="$(basename "$binary")"
    name="${name%.exe}"
    if ! got="$("$binary" --version 2>/dev/null)"; then
        echo "error: $binary --version did not run" >&2
        failed=1
        continue
    fi
    if [ "$got" = "$name $version" ]; then
        echo "ok $binary: $got"
    else
        echo "error: $binary reports '$got', expected '$name $version'" >&2
        failed=1
    fi
done
exit "$failed"
