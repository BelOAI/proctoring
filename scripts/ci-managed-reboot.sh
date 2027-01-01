#!/usr/bin/env bash
# Run an actual offline-to-online boot transition, never reboot the runner.
set -euo pipefail
[[ ${GITHUB_ACTIONS:-} == true && ${RUNNER_ENVIRONMENT:-} == github-hosted ]]
work="$RUNNER_TEMP/reboot"
mkdir -p "$work"/{image,root,reports}
tar -xzf "$RUNNER_TEMP"/service/*.tar.gz -C "$work/image" proctoring-transferd proctoring-transfer.service \
  proctoringctl.py proctoring-control.socket proctoring-control@.service
cp scripts/fixtures/{boot-guest.sh,transfer_guest.py} "$work/image"
cp crates/contracts/tests/fixtures/fmp4-video.mp4 "$work/image/alice.mp4"
cp crates/contracts/tests/fixtures/fmp4-audio.mp4 "$work/image/bob.mp4"
docker build -f scripts/fixtures/reboot.Dockerfile -t proctoring-guest "$work/image"
guest=$(docker create proctoring-guest)
docker export "$guest" | sudo tar -xpf - -C "$work/root"
docker rm "$guest"
export FMP4_E2E_REPO="$GITHUB_WORKSPACE" FMP4_E2E_KEY_DIR="$work/keys"
export FMP4_E2E_REPORT_DIR="$work/reports" FMP4_E2E_API_PORT=8080
PYTHONPATH=scripts python3 -c 'import os, pathlib, synthetic_control_load as s; s.create_keypair(pathlib.Path(os.environ["FMP4_E2E_KEY_DIR"]), "installed-tauri-ci")'
stack=(docker compose -p installed-tauri-e2e -f scripts/fmp4_linux_e2e_compose.yml -f scripts/installed_tauri_linux_compose.yml)
trap '"${stack[@]}" down --volumes --remove-orphans' EXIT
"${stack[@]}" up -d server
curl --retry 60 --retry-delay 2 --retry-all-errors --max-time 5 -fsS http://127.0.0.1:8080/readyz
python3 scripts/ci_managed_reboot.py prepare
for account in alice bob; do
  uid=$(awk -F: -v name="$account" '$1 == name { print $3 }' "$work/root/etc/passwd")
  [[ "$uid" =~ ^[1-9][0-9]+$ ]]
  sudo install -m 0600 -o "$uid" "$work/$account.json" "$work/root/fixture/"
done
sudo cp "$work"/root/boot/vmlinuz-* "$work/kernel"
sudo cp "$work"/root/boot/initrd.img-* "$work/initrd"
sudo chmod 644 "$work/kernel" "$work/initrd"
umask 077
truncate -s 2G "$work/guest.img"
sudo mkfs.ext4 -q -F -d "$work/root" "$work/guest.img"
for boot in 1 2; do
  nic=none
  if [[ $boot == 2 ]]; then nic=user,model=virtio-net-pci,mac=52:54:00:12:34:56; fi
  timeout 300 qemu-system-x86_64 -machine accel=tcg -m 1536 -smp 2 -no-reboot \
    -smbios 'type=1,product=Proctoring fixture' -display none -monitor none -serial stdio \
    -drive "file=$work/guest.img,format=raw,if=virtio" -nic "$nic" \
    -kernel "$work/kernel" -initrd "$work/initrd" \
    -append 'root=/dev/vda rw rootfstype=ext4 console=ttyS0 net.ifnames=0 quiet panic=5' \
    | tee "$work/boot-$boot.log"
  grep -Fq "PROCTORING_BOOT_${boot}_OK" "$work/boot-$boot.log"
done
python3 scripts/ci_managed_reboot.py finish
