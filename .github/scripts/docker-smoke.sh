#!/usr/bin/env bash
# Smoke test of a NusaDB server image.
#
#   .github/scripts/docker-smoke.sh [--quick] IMAGE [PREVIOUS_IMAGE]
#
# IMAGE is the image under test. PREVIOUS_IMAGE (default nusadb/nusadb:latest) is the last
# release: the upgrade check writes a data directory with it and then opens that directory
# with IMAGE. --quick runs only the image checks and a write that survives a restart, for an
# image that is already published.
#
# Every statement runs through the nusadb-cli inside the container, so the script needs
# nothing but bash and docker. Environment:
#   SMOKE_PLATFORM  the platform the image must be (default: the Docker host's)
#   SMOKE_VERSION   the version both binaries and the server's version() and server_version
#                   must report (default: the workspace version in Cargo.toml)
#   SMOKE_NAME      prefix of the containers and volumes the script creates (default
#                   nusadb-smoke). It refuses to start if one of them exists already and
#                   removes them all on exit.
#
# Each check prints what it got. A mismatch prints the expected value too, and the script
# exits 1 after the remaining checks. A container that does not start, or a statement that
# only prepares a check and fails, stops the run at once with the container's log.
set -euo pipefail

usage() {
    echo "usage: $0 [--quick] IMAGE [PREVIOUS_IMAGE]" >&2
    exit 2
}

quick=false
if [ "${1:-}" = "--quick" ]; then
    quick=true
    shift
fi
[ $# -ge 1 ] && [ $# -le 2 ] || usage
image="$1"
previous="${2:-nusadb/nusadb:latest}"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
workspace_version() {
    awk '
        /^\[workspace\.package\]/ { inside = 1; next }
        /^\[/ { inside = 0 }
        inside && /^version[[:space:]]*=/ {
            sub(/^version[[:space:]]*=[[:space:]]*"/, "")
            sub(/".*/, "")
            print
            exit
        }
    ' "$root/Cargo.toml"
}
version="${SMOKE_VERSION:-$(workspace_version)}"
[ -n "$version" ] || { echo "error: no version in $root/Cargo.toml; set SMOKE_VERSION" >&2; exit 2; }
platform="${SMOKE_PLATFORM:-$(docker version --format '{{.Server.Os}}/{{.Server.Arch}}')}"
case "$platform" in
    linux/amd64) machine=x86_64 ;;
    linux/arm64) machine=aarch64 ;;
    *) echo "error: unsupported platform $platform" >&2; exit 2 ;;
esac
name="${SMOKE_NAME:-nusadb-smoke}"

# Every container and volume the run may create. Each scenario uses one volume of its own
# name; the upgrade scenario runs two containers on its volume.
scenarios="basic memory auth init init-fail upgrade"
containers=""
volumes=""
for s in $scenarios; do
    containers="$containers $name-$s"
    volumes="$volumes $name-$s"
done
containers="$containers $name-upgrade-old"

for c in $containers; do
    if docker container inspect "$c" >/dev/null 2>&1; then
        echo "error: container $c exists already; remove it or set SMOKE_NAME" >&2
        exit 2
    fi
done
for v in $volumes; do
    if docker volume inspect "$v" >/dev/null 2>&1; then
        echo "error: volume $v exists already; remove it or set SMOKE_NAME" >&2
        exit 2
    fi
done

tmp="$(mktemp -d)"
# shellcheck disable=SC2329 # invoked by the EXIT trap below
cleanup() {
    for c in $containers; do
        docker rm -f "$c" >/dev/null 2>&1 || true
    done
    for v in $volumes; do
        docker volume rm "$v" >/dev/null 2>&1 || true
    done
    rm -rf "${tmp:?}"
}
trap cleanup EXIT
# A failure inside a command substitution ends only that subshell; die() leaves a marker and
# signals the script, so the run stops there as well.
trap 'exit 1' USR1

checks=0
fails=0

section() {
    printf '\n== %s\n' "$1"
}

# A value on one line: rows joined with "; ".
oneline() {
    printf '%s\n' "$1" | paste -sd ';' - | sed 's/;/; /g'
}

# check LABEL WANT GOT
check() {
    [ ! -e "$tmp/abort" ] || exit 1
    checks=$((checks + 1))
    if [ "$3" = "$2" ]; then
        printf 'ok    %s: %s\n' "$1" "$(oneline "$3")"
    else
        fails=$((fails + 1))
        printf 'FAIL  %s\n      expected: %s\n      got:      %s\n' "$1" "$(oneline "$2")" "$(oneline "$3")"
    fi
}

# Stop the run: print why and the end of the container's log.
die() {
    local container="$1"
    shift
    printf 'ERROR %s\n' "$*" >&2
    if [ -n "$container" ]; then
        echo "---- last log lines of $container" >&2
        docker logs --tail 40 "$container" >&2 2>&1 || true
    fi
    : >"$tmp/abort"
    kill -USR1 "$$" 2>/dev/null || true
    exit 1
}

# Wait until the server in CONTAINER answers a query, for up to 120 seconds.
wait_ready() {
    local c="$1" i=0 err=""
    while [ "$i" -lt 240 ]; do
        if [ "$(docker inspect -f '{{.State.Running}}' "$c")" != true ]; then
            die "$c" "container $c stopped while starting"
        fi
        if err="$(docker exec "$c" nusadb-cli -c 'SELECT 1' 2>&1 >/dev/null)"; then
            return 0
        fi
        i=$((i + 1))
        sleep 0.5
    done
    die "$c" "container $c did not accept a query within 120 s; last attempt: $err"
}

# Wait until the log of CONTAINER has a line containing TEXT, for up to 120 seconds.
wait_log() {
    local c="$1" text="$2" i=0
    until docker logs "$c" 2>&1 | grep -q -F "$text"; do
        if [ "$(docker inspect -f '{{.State.Running}}' "$c")" != true ]; then
            die "$c" "container $c stopped before logging: $text"
        fi
        i=$((i + 1))
        [ "$i" -lt 240 ] || die "$c" "container $c did not log within 120 s: $text"
        sleep 0.5
    done
}

# Wait until CONTAINER has exited, for up to 120 seconds, and print its exit code.
wait_exit() {
    local c="$1" i=0
    while [ "$(docker inspect -f '{{.State.Running}}' "$c")" = true ]; do
        i=$((i + 1))
        [ "$i" -lt 240 ] || die "$c" "container $c did not exit within 120 s"
        sleep 0.5
    done
    docker inspect -f '{{.State.ExitCode}}' "$c"
}

# start CONTAINER VOLUME [docker run options] IMAGE: run IMAGE detached with VOLUME as its data
# directory and wait until it answers.
start() {
    local c="$1" vol="$2"
    shift 2
    docker run -d --name "$c" --platform "$platform" -v "$vol:/var/lib/nusadb" "$@" >/dev/null
    wait_ready "$c"
}

# Print the number of checks and failures, and exit 1 if any check failed.
finish() {
    printf '\n%d checks, %d failed\n' "$checks" "$fails"
    [ "$fails" -eq 0 ] || exit 1
    exit 0
}

# Stop CONTAINER with SIGTERM, check that the server exits cleanly, and remove the container
# (its volume stays).
stop() {
    local c="$1"
    docker stop "$c" >/dev/null
    check "$c stops cleanly (exit code)" "0" "$(docker inspect -f '{{.State.ExitCode}}' "$c")"
    docker rm "$c" >/dev/null
}

# rows CONTAINER SQL [nusadb-cli options]: the result rows of one query as CSV lines, without
# the header line. A failing query stops the run.
rows() {
    local c="$1" sql="$2" out
    shift 2
    if ! out="$(docker exec "$c" nusadb-cli -F csv "$@" -c "$sql" 2>"$tmp/stderr")"; then
        die "$c" "query failed: $sql"$'\n'"$(cat "$tmp/stderr")"
    fi
    printf '%s\n' "$out" | sed 1d
}

# run CONTAINER SQL [nusadb-cli options]: run a statement that must succeed and print its
# command tag. A failing statement stops the run.
run() {
    local c="$1" sql="$2" out
    shift 2
    if ! out="$(docker exec "$c" nusadb-cli -F csv "$@" -c "$sql" 2>"$tmp/stderr")"; then
        die "$c" "statement failed: $sql"$'\n'"$(cat "$tmp/stderr")"
    fi
    printf '%s\n' "$out"
}

# check_error LABEL SQLSTATE CONTAINER SQL: the statement must fail with SQLSTATE.
check_error() {
    local label="$1" want="$2" c="$3" sql="$4" got
    if docker exec "$c" nusadb-cli -F csv -c "$sql" >/dev/null 2>"$tmp/stderr"; then
        got="accepted"
    else
        got="$(sed -n 's/^ERROR \([0-9A-Z]\{5\}\): .*/\1/p' "$tmp/stderr" | head -n 1)"
        [ -n "$got" ] || got="$(cat "$tmp/stderr")"
    fi
    check "$label" "$want" "$got"
    sed -n '/^ERROR /{s/^/      /;p;q;}' "$tmp/stderr"
}

echo "image:    $image"
echo "platform: $platform"
echo "version:  $version"
$quick || echo "previous: $previous"

section "image"
check "platform" "$platform" "$(docker image inspect -f '{{.Os}}/{{.Architecture}}' "$image")"
check "machine" "$machine" "$(docker run --rm --platform "$platform" --entrypoint uname "$image" -m)"
check "server version" "nusadb-server $version" \
    "$(docker run --rm --platform "$platform" --entrypoint nusadb-server "$image" --version)"
check "shell version" "nusadb-cli $version" \
    "$(docker run --rm --platform "$platform" --entrypoint nusadb-cli "$image" --version)"
check "user" "uid=10001(nusadb) gid=10001(nusadb) groups=10001(nusadb)" \
    "$(docker run --rm --platform "$platform" --entrypoint id "$image")"

if $quick; then
    section "queries and a restart"
    c="$name-basic"
    start "$c" "$c" -m 1g --memory-swap 1g "$image"
    check "SELECT 1" "1" "$(rows "$c" 'SELECT 1')"
    check "version()" "NusaDB $version" "$(rows "$c" 'SELECT version()')"
    run "$c" 'CREATE TABLE t (id int PRIMARY KEY, v text)' >/dev/null
    check "insert" "INSERT 1000" "$(run "$c" 'INSERT INTO t SELECT g, md5(g::text) FROM generate_series(1, 1000) g')"
    check "CHECKPOINT" "CHECKPOINT" "$(run "$c" 'CHECKPOINT')"
    stop "$c"
    start "$c" "$c" -m 1g --memory-swap 1g "$image"
    check "rows after restart" "1000,500500" "$(rows "$c" 'SELECT count(*), sum(id) FROM t')"
    stop "$c"
    finish
fi

section "queries"
c="$name-basic"
start "$c" "$c" -m 1g --memory-swap 1g "$image"
check "SELECT 1" "1" "$(rows "$c" 'SELECT 1')"
check "version()" "NusaDB $version" "$(rows "$c" 'SELECT version()')"
check "server_version" "$version" "$(rows "$c" 'SHOW server_version')"
run "$c" 'CREATE TABLE t (id int PRIMARY KEY, v text, j jsonb)' >/dev/null
check "insert" "INSERT 20000" "$(run "$c" "INSERT INTO t SELECT g, md5(g::text), jsonb_build_object('a', g, 'b', ARRAY[g, g + 1]) FROM generate_series(1, 20000) g")"
check "count and sum" "20000,200010000" "$(rows "$c" 'SELECT count(*), sum(id) FROM t')"
check "jsonb path" "8" "$(rows "$c" "SELECT j -> 'b' ->> 1 FROM t WHERE id = 7")"
run "$c" 'CREATE INDEX t_v ON t (v)' >/dev/null
check "index lookup" "123" "$(rows "$c" "SELECT id FROM t WHERE v = md5('123')")"
check "update" "UPDATE 100" "$(run "$c" "UPDATE t SET v = 'x' WHERE id <= 100")"
check "delete" "DELETE 100" "$(run "$c" 'DELETE FROM t WHERE id > 19900')"
check "after update and delete" "19900,100" "$(rows "$c" "SELECT count(*), count(*) FILTER (WHERE v = 'x') FROM t")"
check "recursive CTE" "500500" \
    "$(rows "$c" 'WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 1000) SELECT sum(n) FROM r')"
check "sort of 1M rows" "1000000" \
    "$(rows "$c" 'SELECT count(*) FROM (SELECT g FROM generate_series(1, 1000000) g ORDER BY g DESC) s')"
check "window" "19900" "$(rows "$c" 'SELECT max(r) FROM (SELECT row_number() OVER (ORDER BY v, id) r FROM t) s')"
run "$c" 'CREATE ROLE ro LOGIN' >/dev/null
run "$c" 'GRANT SELECT ON t TO ro' >/dev/null
check "CHECKPOINT" "CHECKPOINT" "$(run "$c" 'CHECKPOINT')"

section "restart on the volume"
stop "$c"
start "$c" "$c" -m 1g --memory-swap 1g "$image"
check "rows after restart" "19900" "$(rows "$c" 'SELECT count(*) FROM t')"
check "grant after restart" "19900" "$(rows "$c" 'SELECT count(*) FROM t' -u ro)"

section "statements"
run "$c" 'CREATE TABLE sw (a int, b int)' >/dev/null
run "$c" 'INSERT INTO sw VALUES (10, 20)' >/dev/null
run "$c" 'UPDATE sw SET a = b, b = a' >/dev/null
check "SET a = b, b = a swaps" "20,10" "$(rows "$c" 'SELECT a, b FROM sw')"
run "$c" 'CREATE MATERIALIZED VIEW mt AS SELECT count(*) AS c FROM t' >/dev/null
check "matview table_type" "MATERIALIZED VIEW" \
    "$(rows "$c" "SELECT table_type FROM information_schema.tables WHERE table_name = 'mt'")"
run "$c" 'CREATE TABLE vv (id int PRIMARY KEY, e vector(3))' >/dev/null
run "$c" "INSERT INTO vv VALUES (1, '[1,0,0]'), (2, '[0,1,0]'), (3, '[5,5,5]')" >/dev/null
run "$c" 'CREATE INDEX vv_e ON vv USING hnsw (e vector_l2_ops)' >/dev/null
check "KNN over the HNSW index" "$(printf '2\n1')" "$(rows "$c" "SELECT id FROM vv ORDER BY e <-> '[0,1,0]' LIMIT 2")"
check_error "KNN with another dimension" 22023 "$c" "SELECT id FROM vv ORDER BY e <-> ('[0,1' || ']')::vector LIMIT 1"
check_error "empty vector" 22P02 "$c" "SELECT '[]'::vector"
check "vector dimension in information_schema" "3" \
    "$(rows "$c" "SELECT character_maximum_length FROM information_schema.columns WHERE table_name = 'vv' AND column_name = 'e'")"
stop "$c"

section "memory limit (512 MiB)"
c="$name-memory"
start "$c" "$c" -m 512m --memory-swap 512m "$image"
check_error "JSON doubling refused" 53200 "$c" \
    'WITH RECURSIVE r(j, n) AS (SELECT '"'"'[{"a":1,"b":2}]'"'"'::jsonb, 1 UNION ALL SELECT j || j, n + 1 FROM r WHERE n < 30) SELECT max(n) FROM r'
check "alive after the refusal" "2" "$(rows "$c" 'SELECT 2')"
check "not OOM-killed, still running" "false true" "$(docker inspect -f '{{.State.OOMKilled}} {{.State.Running}}' "$c")"
stop "$c"

section "authentication"
c="$name-auth"
password="smoke-$RANDOM-$RANDOM"
start "$c" "$c" -m 1g --memory-swap 1g -e NUSADB_USER=nusadb-root -e NUSADB_PASSWORD="$password" "$image"
check "right password" "3" "$(rows "$c" 'SELECT 3' -W "$password")"
if docker exec "$c" nusadb-cli -W "wrong-$password" -c 'SELECT 4' >"$tmp/stdout" 2>"$tmp/stderr"; then
    got="accepted: $(cat "$tmp/stdout")"
elif grep -q 'authentication failed' "$tmp/stderr"; then
    got="refused: authentication failed"
else
    got="refused otherwise: $(cat "$tmp/stderr")"
fi
check "wrong password" "refused: authentication failed" "$got"
stop "$c"

section "first-run init scripts"
c="$name-init"
printf '%s\n' \
    'CREATE DATABASE app;' \
    'CREATE SCHEMA tenant;' \
    'CREATE TABLE tenant.account (id int PRIMARY KEY, name text);' \
    "INSERT INTO tenant.account VALUES (1, 'a'), (2, 'b');" >"$tmp/01-init.sql"
docker create --name "$c" --platform "$platform" -v "$c:/var/lib/nusadb" "$image" >/dev/null
docker cp "$tmp/01-init.sql" "$c:/docker-entrypoint-initdb.d/01-init.sql"
docker start "$c" >/dev/null
# The server answers before the scripts run; the entrypoint logs when they are done.
wait_log "$c" "nusadb-entrypoint: initialisation complete"
check "init script ran" "2" "$(rows "$c" 'SELECT count(*) FROM tenant.account')"
check "database it created" "1" "$(rows "$c" 'SELECT 1' -d app)"
check "init log" "nusadb-entrypoint: initialisation complete, server is ready" \
    "$(docker logs "$c" 2>&1 | grep -o 'nusadb-entrypoint: initialisation complete.*' || true)"
docker stop "$c" >/dev/null
docker rm "$c" >/dev/null

c="$name-init-fail"
printf '%s\n' 'CREATE TABLE ok (id int);' 'SELECT * FROM no_such_table;' >"$tmp/01-init.sql"
docker create --name "$c" --platform "$platform" -v "$c:/var/lib/nusadb" "$image" >/dev/null
docker cp "$tmp/01-init.sql" "$c:/docker-entrypoint-initdb.d/01-init.sql"
docker start "$c" >/dev/null
check "failing init script stops the container (exit code)" "1" "$(wait_exit "$c")"
docker start "$c" >/dev/null
check "restart on the half-provisioned directory (exit code)" "1" "$(wait_exit "$c")"
check "refusal in the log" "1" "$(docker logs "$c" 2>&1 | grep -c 'refusing to start on a database that may be partly provisioned' || true)"
docker rm "$c" >/dev/null

section "upgrade from $previous"
c="$name-upgrade"
old="$name-upgrade-old"
echo "previous release: $(docker run --rm --platform "$platform" --entrypoint nusadb-server "$previous" --version)," \
    "image $(docker image inspect -f '{{.Id}}' "$previous")"
start "$old" "$c" -m 1g --memory-swap 1g "$previous"
run "$old" 'CREATE TABLE u (id serial PRIMARY KEY, v int)' >/dev/null
run "$old" 'INSERT INTO u (v) SELECT g FROM generate_series(1, 5000) g' >/dev/null
run "$old" 'CREATE MATERIALIZED VIEW mu AS SELECT count(*) AS c FROM u' >/dev/null
run "$old" 'CREATE ROLE r2 LOGIN' >/dev/null
run "$old" 'GRANT SELECT ON u TO r2' >/dev/null
run "$old" 'CHECKPOINT' >/dev/null
stop "$old"
start "$c" "$c" -m 1g --memory-swap 1g "$image"
check "upgrade: rows" "5000,12502500" "$(rows "$c" 'SELECT count(*), sum(v) FROM u')"
check "upgrade: matview" "5000" "$(rows "$c" 'SELECT c FROM mu')"
# A sequence records a block of 32 values on disk at a time, so after a restart the next id
# may skip the rest of the last block. It must come after every id the old release handed out.
id="$(rows "$c" 'INSERT INTO u (v) VALUES (1) RETURNING id')"
check "upgrade: serial after the old ids, within one block" "yes" \
    "$(if [ "$id" -gt 5000 ] 2>/dev/null && [ "$id" -le 5032 ]; then echo yes; else echo "no: $id"; fi)"
check "upgrade: grant" "5001" "$(rows "$c" 'SELECT count(*) FROM u' -u r2)"
stop "$c"

finish
