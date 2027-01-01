#!/bin/sh
# Runs only inside the test VM. The first boot has no virtual NIC.
set -eu
test "$(cat /sys/class/dmi/id/product_name)" = "Proctoring fixture"
trap 'systemctl poweroff --no-block' EXIT
ip link set lo up
if [ -f /fixture/boot-id ]; then
  # QEMU user networking exposes only the host loopback services we need.
  # No default route or DNS is configured in this guest.
  # The kernel and systemd can assign different interface names.
  modprobe virtio_net
  for attempt in $(seq 1 20); do
    nic=$(ls /sys/class/net | grep -vx lo || true)
    test -n "$nic" && break
    sleep 0.25
  done
  ip -brief link
  test -n "$nic"
  ip link set "$nic" up
  ip addr add 10.0.2.15/24 dev "$nic"
  for port in 8080 9090; do
    socat TCP4-LISTEN:$port,bind=127.0.0.1,reuseaddr,fork TCP4:10.0.2.2:$port &
  done
fi
python3 -u /fixture/transfer_guest.py
