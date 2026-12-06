#!/bin/sh
# Sets the test user's password and runs sshd in the foreground.
# Env: SSH_TEST_PASSWORD (required), SSHD_PORT, SSHD_LISTEN, SSHD_PERMIT_OPEN,
# SSHD_LOG_LEVEL (default INFO; DEBUG1 logs every direct-tcpip channel).
# Optional (Docker Desktop / Windows, where --network host is unavailable):
#   SOCAT_FORWARDS="127.0.0.1:55432=idb-it-pg:5432 127.0.0.1:53306=idb-it-mysql:3306"
# makes the *container's own* loopback port reach the named container, so the
# tunnel target in DATABASE_URL / MYSQL_URL resolves identically on both sides.
set -eu
: "${SSH_TEST_PASSWORD:?SSH_TEST_PASSWORD is required}"
echo "tunnel:${SSH_TEST_PASSWORD}" | chpasswd >/dev/null 2>&1
for pair in ${SOCAT_FORWARDS:-}; do
    listen="${pair%%=*}"
    target="${pair#*=}"
    lhost="${listen%:*}"
    lport="${listen##*:}"
    socat "TCP-LISTEN:${lport},bind=${lhost},fork,reuseaddr" "TCP:${target}" &
done
exec /usr/sbin/sshd -D -e \
    -o "Port=${SSHD_PORT:-22}" \
    -o "ListenAddress=${SSHD_LISTEN:-0.0.0.0}" \
    -o "PermitOpen=${SSHD_PERMIT_OPEN:-any}" \
    -o "LogLevel=${SSHD_LOG_LEVEL:-INFO}"
