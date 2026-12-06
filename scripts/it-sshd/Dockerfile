# Minimal OpenSSH server for Invoke DB integration tests (Phase 5 DoD).
# Password auth + local TCP forwarding only; restricted further at runtime
# via sshd flags passed by scripts/it-docker.sh (ListenAddress, PermitOpen).
FROM alpine:3.20
RUN apk add --no-cache openssh-server socat \
    && ssh-keygen -A \
    && adduser -D -s /bin/sh tunnel \
    && printf '%s\n' \
        'PermitRootLogin no' \
        'PasswordAuthentication yes' \
        'KbdInteractiveAuthentication no' \
        'AllowTcpForwarding local' \
        'GatewayPorts no' \
        'X11Forwarding no' \
        'PermitTunnel no' \
        'AllowUsers tunnel' \
        > /etc/ssh/sshd_config.d/invoke-it.conf
COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
