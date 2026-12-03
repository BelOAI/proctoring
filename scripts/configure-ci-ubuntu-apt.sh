#!/usr/bin/env bash
set -euo pipefail

# Recent Ubuntu runner images can use a mirror list referenced by a .sources file.
sudo find /etc/apt -type f \( -name '*.list' -o -name '*.sources' -o -name 'apt-mirrors.txt' \) \
  -exec sed -i 's/us-west-2\.ec2\.archive\.ubuntu\.com/archive.ubuntu.com/g' {} +
sudo tee /etc/apt/apt.conf.d/99-ci-network-timeouts >/dev/null <<'APT'
Acquire::http::Timeout "30";
Acquire::https::Timeout "30";
Acquire::Retries "3";
APT
