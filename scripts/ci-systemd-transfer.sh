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

# Boot diagnostics must work before any GUI login and must not grant control
# to the group allowed to hand off evidence.
sudo groupadd --system proctoring-control
sudo install -m 0755 "$work/proctoringctl.py" /usr/local/bin/proctoringctl
sudo install -m 0644 "$work/proctoring-control.socket" "$work/proctoring-control@.service" /etc/systemd/system/
sudo systemctl daemon-reload
trap 'sudo systemctl stop proctoring-control.socket "$unit" || true' EXIT
sudo systemctl start proctoring-control.socket
sudo python3 - "$work" <<'PY'
import importlib.util, json, pathlib, subprocess, sys, uuid
root = pathlib.Path(sys.argv[1])
spec = importlib.util.spec_from_file_location("broker", root / "proctoringctl.py")
cli = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cli)
version = json.loads((root / "transfer-build.json").read_text())["version"]
api = next(line.split("=",1)[1] for line in (root / "transfer.env.example").read_text().splitlines()
           if line.startswith("PROCTORING_API_BASE="))
cli.transfer(api, version)
try:
    cli.transfer("https://other.example/v1", version)
except cli.Failure:
    pass
else:
    raise RuntimeError("transfer accepted another installation")
def rejected(group, args, error):
    result = subprocess.run(["runuser", "-u", "nobody", "-g", group, "--",
                             "/usr/local/bin/proctoringctl", *args], capture_output=True, timeout=15)
    data = json.loads(result.stdout)
    assert result.returncode == 1 and data["ok"] is False and data["error"] == error, data
    return data
rejected("proctoring-upload", ["status"], "forbidden")
data = rejected("proctoring-control", ["check"], "missing_config")
assert data["boot_id"] == pathlib.Path("/proc/sys/kernel/random/boot_id").read_text().strip()
rejected("proctoring-control", ["start", str(uuid.uuid4())], "not_ready")
PY
