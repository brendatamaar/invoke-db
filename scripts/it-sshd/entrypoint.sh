#!/bin/sh
# Sets the test user's password and runs sshd in the foreground.
# Env: SSH_TEST_PASSWORD (required), SSHD_PORT, SSHD_LISTEN, SSHD_PERMIT_OPEN,
# SSHD_LOG_LEVEL (default INFO; DEBUG1 logs every direct-tcpip channel).
set -eu
: "${SSH_TEST_PASSWORD:?SSH_TEST_PASSWORD is required}"
echo "tunnel:${SSH_TEST_PASSWORD}" | chpasswd >/dev/null 2>&1
exec /usr/sbin/sshd -D -e \
    -o "Port=${SSHD_PORT:-22}" \
    -o "ListenAddress=${SSHD_LISTEN:-0.0.0.0}" \
    -o "PermitOpen=${SSHD_PERMIT_OPEN:-any}" \
    -o "LogLevel=${SSHD_LOG_LEVEL:-INFO}"
