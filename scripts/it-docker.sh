#!/usr/bin/env bash
# Disposable Postgres 16 + MySQL 8.4 + OpenSSH for the live integration tests
# (Phase 5 SSH tunnel DoD, Phase 6 parameter DoD).
#
#   scripts/it-docker.sh up      # start (idempotent), writes target/it-env.sh
#   scripts/it-docker.sh test    # up + run the live integration suite
#   scripts/it-docker.sh down    # remove containers (images are kept)
#
# Safety on a shared host:
#   * every container is named idb-it-* and nothing else is touched;
#   * DB ports are published on 127.0.0.1 only;
#   * sshd uses host networking but listens on 127.0.0.1 only, and
#     PermitOpen restricts forwarding to the two test DB ports;
#   * memory is capped per container; passwords are random per `up`
#     and stored in target/it-env.sh (gitignored).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ENV_FILE="$ROOT/target/it-env.sh"
PG_PORT="${IDB_IT_PG_PORT:-55432}"
MY_PORT="${IDB_IT_MYSQL_PORT:-53306}"
SSH_PORT="${IDB_IT_SSH_PORT:-52222}"
PG_IMAGE="postgres:16-alpine"
MY_IMAGE="mysql:8.4"
SSH_IMAGE="idb-it-sshd:local"

rand() { head -c 24 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 20; }

running() { [ "$(docker inspect -f '{{.State.Running}}' "$1" 2>/dev/null || true)" = "true" ]; }

wait_for() {
    local what="$1"; shift
    for _ in $(seq 1 90); do
        if "$@" >/dev/null 2>&1; then echo "  $what ready"; return 0; fi
        sleep 2
    done
    echo "  $what did not become ready" >&2
    return 1
}

# The host has no pg_dump / mysqldump. These shims run the client tools from
# the already-pulled DB images in throw-away idb-it-tool-* containers on the
# host network (so 127.0.0.1:<port> and SSH local forwards work). Only
# stdin/stdout/stderr, exit codes and files under $TMPDIR (mounted at the same
# path) cross the boundary; PG*/MYSQL_PWD env vars are forwarded.
BIN_DIR="$ROOT/target/it-bin"
write_tool_shims() {
    mkdir -p "$BIN_DIR"
    local tool image
    for tool in pg_dump pg_restore psql mysqldump mysql; do
        case "$tool" in
            pg_*|psql) image="$PG_IMAGE" ;;
            *) image="$MY_IMAGE" ;;
        esac
        cat > "$BIN_DIR/$tool" <<SHIM
#!/usr/bin/env bash
tmp="\${TMPDIR:-/tmp}"
exec docker run --rm -i --name "idb-it-tool-\$\$-\$RANDOM" --network host --memory 256m \\
    --user "\$(id -u):\$(id -g)" -v "\$tmp:\$tmp" -e TMPDIR="\$tmp" -e HOME="\$tmp" \\
    -e PGPASSWORD -e PGSSLMODE -e PGCONNECT_TIMEOUT -e PGAPPNAME -e MYSQL_PWD \\
    --entrypoint $tool $image "\$@"
SHIM
        chmod 755 "$BIN_DIR/$tool"
    done
}

up() {
    mkdir -p "$ROOT/target"
    if [ -f "$ENV_FILE" ] && running idb-it-pg && running idb-it-mysql && running idb-it-sshd; then
        echo "idb-it containers already running ($ENV_FILE)"
        return 0
    fi
    down >/dev/null 2>&1 || true
    local pg_pw my_pw my_root_pw ssh_pw
    pg_pw="$(rand)"; my_pw="$(rand)"; my_root_pw="$(rand)"; ssh_pw="$(rand)"

    echo "Building $SSH_IMAGE ..."
    docker build -q -t "$SSH_IMAGE" "$ROOT/scripts/it-sshd" >/dev/null

    echo "Starting idb-it-pg ($PG_IMAGE) on 127.0.0.1:$PG_PORT"
    docker run -d --name idb-it-pg --memory 256m --cpus 1 \
        -e POSTGRES_USER=invoke -e POSTGRES_PASSWORD="$pg_pw" -e POSTGRES_DB=invoke_it \
        -p "127.0.0.1:$PG_PORT:5432" --tmpfs /var/lib/postgresql/data:rw,size=512m \
        "$PG_IMAGE" -c fsync=off -c shared_buffers=32MB >/dev/null

    echo "Starting idb-it-mysql ($MY_IMAGE) on 127.0.0.1:$MY_PORT"
    # performance_schema stays ON: the session/lock monitor (Phase 7) reads
    # performance_schema.data_lock_waits for blocking detection.
    docker run -d --name idb-it-mysql --memory 768m --cpus 1 \
        -e MYSQL_ROOT_PASSWORD="$my_root_pw" -e MYSQL_DATABASE=invoke_it \
        -e MYSQL_USER=invoke -e MYSQL_PASSWORD="$my_pw" \
        -p "127.0.0.1:$MY_PORT:3306" --tmpfs /var/lib/mysql:rw,size=1g \
        "$MY_IMAGE" --innodb-buffer-pool-size=64M --skip-name-resolve \
        --innodb-lock-wait-timeout=30 >/dev/null

    echo "Starting idb-it-sshd on 127.0.0.1:$SSH_PORT (forwarding limited to the test DBs)"
    docker run -d --name idb-it-sshd --memory 64m --network host \
        -e SSH_TEST_PASSWORD="$ssh_pw" -e SSHD_PORT="$SSH_PORT" -e SSHD_LISTEN=127.0.0.1 \
        -e SSHD_PERMIT_OPEN="127.0.0.1:$PG_PORT 127.0.0.1:$MY_PORT" \
        -e SSHD_LOG_LEVEL="${IDB_IT_SSHD_LOG_LEVEL:-DEBUG1}" \
        "$SSH_IMAGE" >/dev/null

    wait_for "postgres" docker exec idb-it-pg pg_isready -U invoke -d invoke_it -h 127.0.0.1
    wait_for "mysql" docker exec idb-it-mysql mysql -uinvoke -p"$my_pw" -h127.0.0.1 -e "SELECT 1" invoke_it
    # DBA-style grants for the monitor: see every session + lock waits.
    docker exec idb-it-mysql mysql -uroot -p"$my_root_pw" -h127.0.0.1 -e \
        "GRANT PROCESS ON *.* TO 'invoke'@'%'; GRANT SELECT ON performance_schema.* TO 'invoke'@'%';" \
        2>/dev/null
    wait_for "sshd" bash -c "exec 3<>/dev/tcp/127.0.0.1/$SSH_PORT"

    umask 077
    cat > "$ENV_FILE" <<ENV
export DATABASE_URL='postgres://invoke:$pg_pw@127.0.0.1:$PG_PORT/invoke_it'
export MYSQL_URL='mysql://invoke:$my_pw@127.0.0.1:$MY_PORT/invoke_it'
export SSH_TEST_HOST='127.0.0.1'
export SSH_TEST_PORT='$SSH_PORT'
export SSH_TEST_USER='tunnel'
export SSH_TEST_PASSWORD='$ssh_pw'
ENV
    write_tool_shims
    cat >> "$ENV_FILE" <<ENV
export IDB_PG_DUMP='$BIN_DIR/pg_dump'
export IDB_PG_RESTORE='$BIN_DIR/pg_restore'
export IDB_PSQL='$BIN_DIR/psql'
export IDB_MYSQLDUMP='$BIN_DIR/mysqldump'
export IDB_MYSQL='$BIN_DIR/mysql'
ENV
    echo "Wrote $ENV_FILE  (source it, then: cargo test -p integration)"
}

down() {
    docker rm -f idb-it-pg idb-it-mysql idb-it-sshd >/dev/null 2>&1 || true
    docker ps -aq --filter name=^idb-it-tool- | xargs -r docker rm -f >/dev/null 2>&1 || true
    rm -f "$ENV_FILE"
    echo "idb-it containers removed"
}

run_tests() {
    up
    # shellcheck disable=SC1090
    . "$ENV_FILE"
    cd "$ROOT"
    cargo test -p integration -- --test-threads=1 --nocapture
}

case "${1:-}" in
    up) up ;;
    down) down ;;
    test) run_tests ;;
    *) echo "usage: $0 {up|test|down}" >&2; exit 2 ;;
esac
