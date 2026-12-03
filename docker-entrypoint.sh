#!/bin/sh
# NusaDB container entrypoint with first-run SQL initialisation.
#
# On a *fresh* data directory, any `*.sql` file mounted under
# /docker-entrypoint-initdb.d is run (in lexical order) against the server once it
# accepts connections, so a script that provisions databases, schemas and roles runs
# end to end before the server takes clients. NusaDB is multi-database and
# multi-schema: an init script may `CREATE DATABASE app;` (a real physical database
# under <data-dir>/base/<name>/) and `CREATE SCHEMA tenant;` (a namespace within a
# database), then create tables qualified as `app.tenant.t` / `tenant.t`.
#
# When there are no init scripts, or the data directory already holds a database,
# this is a transparent passthrough: the server is `exec`-ed directly (no wrapper
# process, signals delivered straight to it).
#
# Env:
#   NUSADB_USER / NUSADB_PASSWORD: credentials the init client authenticates with,
#                                  and (read by nusadb-server) the auth identity it
#                                  requires. Canonical superuser is `nusadb-root` /
#                                  `nusadb-root`. Omit both for a trust-on-startup
#                                  server (any user, no password).
#   NUSADB_INITDB_DIR:             override the init-script directory.
set -eu

INITDB_DIR="${NUSADB_INITDB_DIR:-/docker-entrypoint-initdb.d}"

# The data directory the server will use: the value following `--data-dir` in the
# arguments, else the image default. Kept in sync with the Dockerfile CMD.
data_dir="/var/lib/nusadb"
prev=""
for arg in "$@"; do
    if [ "$prev" = "--data-dir" ]; then
        data_dir="$arg"
        break
    fi
    prev="$arg"
done

# The listen address the init client connects to: the value following `--listen`,
# else the image default. Connect over loopback regardless of the bind address.
listen="127.0.0.1:5678"
prev=""
for arg in "$@"; do
    if [ "$prev" = "--listen" ]; then
        listen="${arg##*:}"
        listen="127.0.0.1:${listen}"
        break
    fi
    prev="$arg"
done

has_init_scripts() {
    [ -d "$INITDB_DIR" ] || return 1
    for f in "$INITDB_DIR"/*.sql; do
        [ -e "$f" ] && return 0
    done
    return 1
}

data_dir_is_fresh() {
    # Fresh = absent or empty. A populated data dir means the database already
    # exists, so init scripts must NOT re-run (they would error on re-create).
    [ ! -d "$data_dir" ] || [ -z "$(ls -A "$data_dir" 2>/dev/null)" ]
}

# Written before the first init script runs and removed only once every script has
# succeeded. A data dir still carrying it was left half provisioned by a failed
# init; serving it would look healthy while the roles, schemas or tables the
# scripts were meant to create are missing, so refuse to start instead.
init_marker="${data_dir}/.nusadb-init-incomplete"
if [ -e "$init_marker" ]; then
    echo "nusadb-entrypoint: the first-time initialisation of ${data_dir} did not complete (an init script failed, or the server did not start); refusing to start on a database that may be partly provisioned. See the earlier log, fix the cause and start again with an empty data directory." >&2
    exit 1
fi

# Fast path: nothing to initialise, so become the server directly.
if ! has_init_scripts || ! data_dir_is_fresh; then
    exec nusadb-server "$@"
fi

echo "nusadb-entrypoint: fresh data dir and init scripts present, running first-time initialisation"

# The init client's connection flags are rebuilt per call as a positional list, so
# a path or name containing spaces survives intact (a flat string would be split).
# NUSADB_PASSWORD is read from the environment by nusadb-cli; never put it on the
# command line (it would leak into the process list).
run_cli() {
    _flag="$1"
    _value="$2"
    _option="${3:-}"
    set -- --host "$listen"
    if [ -n "${NUSADB_USER:-}" ]; then
        set -- "$@" --user "$NUSADB_USER"
    fi
    if [ -n "$tls_cert" ]; then
        set -- "$@" --tls-ca "$tls_ca"
        if [ -n "${NUSADB_TLS_DOMAIN:-}" ]; then
            set -- "$@" --tls-domain "$NUSADB_TLS_DOMAIN"
        fi
    fi
    if [ -n "$_option" ]; then
        set -- "$@" "$_option"
    fi
    nusadb-cli "$@" "$_flag" "$_value"
}

# A server started with --tls-cert speaks TLS on the same port, so the init client
# has to as well: a plaintext probe against it is read as a corrupt record and
# never connects, which would leave TLS and init scripts unusable together.
# There is no system trust store, so the client is told what to trust: the
# server's own certificate by default (a self-signed cert is its own CA), or
# NUSADB_TLS_CA when the cert was issued by a separate CA.
tls_cert=""
prev=""
for arg in "$@"; do
    if [ "$prev" = "--tls-cert" ]; then
        tls_cert="$arg"
        break
    fi
    prev="$arg"
done
if [ -n "$tls_cert" ]; then
    tls_ca="${NUSADB_TLS_CA:-$tls_cert}"
    if [ ! -r "$tls_ca" ]; then
        echo "nusadb-entrypoint: TLS is on but the certificate to trust (${tls_ca}) is not readable; set NUSADB_TLS_CA to the CA that signed it" >&2
        exit 1
    fi
    # The connection is made over loopback, so the certificate has to be valid for
    # the name used there. NUSADB_TLS_DOMAIN names it when the certificate was
    # issued for something else (a service name, the container's hostname).
fi

mkdir -p "$data_dir"
: > "$init_marker"

# Start the server in the background, then foreground it again via `wait` so it
# remains PID-reachable and signals can be forwarded for a clean shutdown.
nusadb-server "$@" &
server_pid=$!

term() {
    kill -TERM "$server_pid" 2>/dev/null || true
}
trap term TERM INT

# Wait (up to ~30s) for the server to accept connections before running scripts.
ready=false
i=0
while [ "$i" -lt 60 ]; do
    if ! kill -0 "$server_pid" 2>/dev/null; then
        echo "nusadb-entrypoint: server exited during startup" >&2
        wait "$server_pid"
        exit 1
    fi
    # Keep the last failure: if the wait runs out, why it never connected is the
    # only useful thing to say, and swallowing it leaves a silent 30-second death.
    if probe_error="$(run_cli --command "SELECT 1" 2>&1 >/dev/null)"; then
        ready=true
        break
    fi
    i=$((i + 1))
    sleep 0.5
done

if [ "$ready" != true ]; then
    echo "nusadb-entrypoint: server did not become ready in time" >&2
    if [ -n "${probe_error:-}" ]; then
        echo "nusadb-entrypoint: last connection attempt said: ${probe_error}" >&2
    fi
    if [ -n "$tls_cert" ]; then
        echo "nusadb-entrypoint: the server is using TLS; if the certificate is not valid for the loopback address, set NUSADB_TLS_DOMAIN to a name it does cover" >&2
    fi
    term
    wait "$server_pid"
    exit 1
fi

# Run each init script in lexical order. The first failing statement stops its
# script, and a failing script stops the server and the container: a broken
# provisioning file is loud, not silently skipped, and the marker left behind
# keeps a restart from serving the half-provisioned database.
for f in "$INITDB_DIR"/*.sql; do
    [ -e "$f" ] || continue
    echo "nusadb-entrypoint: running init script ${f}"
    if ! run_cli --file "$f" --on-error-stop; then
        echo "nusadb-entrypoint: init script ${f} failed; stopping" >&2
        term
        wait "$server_pid" || true
        exit 1
    fi
done
rm -f "$init_marker"

echo "nusadb-entrypoint: initialisation complete, server is ready"

# Hand control to the running server (foreground it; signals forwarded via trap).
wait "$server_pid"
