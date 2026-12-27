#!/usr/bin/env bash
# Only run on a disposable hosted VM. No media or live provider is needed.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
[[ $(ps -p 1 -o comm=) == systemd ]]
archive=${1:?expected service archive}
unit=proctoring-transfer.service
state=/var/lib/proctoring-transfer
socket=/run/proctoring-transfer/transfer.sock
[[ ! -e "$state" && ! -e "/etc/systemd/system/$unit" && ! -e /etc/proctoring/transfer.env ]]
work=$(mktemp -d)
tar -xzf "$archive" -C "$work"
cd "$work"
sudo groupadd --system proctoring-upload
sudo useradd --system --gid proctoring-upload --no-create-home --shell /usr/sbin/nologin proctoring-transfer
sudo install -D -m 0755 proctoring-transferd /usr/local/libexec/proctoring-transferd
sudo install -D -m 0644 "$unit" "/etc/systemd/system/$unit"
sudo install -D -m 0600 transfer.env.example /etc/proctoring/transfer.env
cd /
sudo systemctl daemon-reload
trap 'sudo systemctl stop "$unit" || true' EXIT
sudo systemctl start "$unit"
ready() {
  for i in {1..50}; do
    if sudo test -S "$socket" && sudo systemctl is-active --quiet "$unit"; then
      [[ $(sudo stat -c '%U:%G:%a' "$socket") == proctoring-transfer:proctoring-upload:660 ]]
      [[ $(sudo stat -c '%U:%a' "$state") == proctoring-transfer:700 ]]
      return
    fi
    sleep 0.2
  done
  sudo journalctl -u "$unit" --no-pager -n 30
  exit 1
}
ready
echo "Checking the socket with upload group membership"
sudo runuser -u nobody -g proctoring-upload -- python3 - "$socket" <<'PY'
import socket, sys
with socket.socket(socket.AF_UNIX) as stream:
    stream.settimeout(3)
    stream.connect(sys.argv[1])
    stream.sendall(b"\x00\x00\x00\x02{}")
    if stream.recv(1) != b"\x03":
        raise SystemExit("Expected rejection of invalid handoff")
PY
echo "Checking the socket without upload group membership"
sudo runuser -u nobody -- python3 - "$socket" <<'PY'
import socket, sys
with socket.socket(socket.AF_UNIX) as stream:
    stream.settimeout(3)
    try:
        stream.connect(sys.argv[1])
    except PermissionError:
        pass
    else:
        raise SystemExit("Unexpected socket access without upload group")
PY
before=$(sudo stat -c '%d:%i' "$state/transfers.sqlite3")
sudo systemctl restart "$unit"
ready
[[ $(sudo stat -c '%d:%i' "$state/transfers.sqlite3") == "$before" ]]
echo "Managed queue persisted across a systemd restart with restricted socket access"
