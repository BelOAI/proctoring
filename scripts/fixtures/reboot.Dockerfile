# Export this disposable disk to QEMU. No test runs in the build container.
FROM debian:bookworm-slim
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    systemd-sysv dbus python3 iproute2 socat initramfs-tools linux-image-cloud-amd64 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system proctoring-upload \
    && groupadd --system proctoring-control \
    && useradd -G proctoring-upload alice && useradd -G proctoring-upload bob \
    && useradd --system --gid proctoring-upload --no-create-home --shell /usr/sbin/nologin proctoring-transfer \
    && mkdir -p /etc/proctoring /fixture /usr/local/libexec \
    && printf 'PROCTORING_API_BASE=http://127.0.0.1:8080/v1\n' > /etc/proctoring/transfer.env \
    && truncate -s 0 /etc/machine-id
COPY proctoring-transfer.service proctoring-control.socket proctoring-control@.service /etc/systemd/system/
COPY proctoringctl.py /usr/local/bin/proctoringctl
COPY proctoring-transferd /usr/local/libexec/
COPY --chown=alice --chmod=0600 alice.mp4 /fixture/
COPY --chown=bob --chmod=0600 bob.mp4 /fixture/
COPY transfer_guest.py /fixture/
COPY boot-guest.sh /fixture/
RUN printf '%s\n' '[Unit]' 'After=proctoring-transfer.service proctoring-control.socket' 'Wants=proctoring-transfer.service' \
    '[Service]' 'Type=oneshot' 'ExecStart=/bin/sh /fixture/boot-guest.sh' \
    'StandardOutput=journal+console' 'StandardError=journal+console' 'TimeoutStartSec=180' \
    '[Install]' 'WantedBy=multi-user.target' > /etc/systemd/system/transfer-check.service \
    && systemctl enable proctoring-transfer.service transfer-check.service proctoring-control.socket
