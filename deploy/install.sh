#!/usr/bin/env bash
# Installs or updates the caster on Ubuntu 22.04/24.04 (EC2).
# Run from the project folder on the server:  sudo bash deploy/install.sh
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then echo "run with sudo"; exit 1; fi
cd "$(dirname "$0")/.."

if ! command -v cargo >/dev/null 2>&1 && [ ! -x "${SUDO_USER:+/home/$SUDO_USER}/.cargo/bin/cargo" ]; then
  echo "Rust is not installed. As your normal user run:"
  echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"
  echo "then run this script again."
  exit 1
fi

echo "== building (release)"
sudo -u "${SUDO_USER:-root}" bash -lc "cd '$PWD' && cargo build --release"

echo "== installing binary"
install -m 0755 target/release/ntrip-caster /usr/local/bin/ntrip-caster

id ntrip >/dev/null 2>&1 || useradd --system --home /var/lib/ntrip-caster --shell /usr/sbin/nologin ntrip
install -d -o ntrip -g ntrip -m 0750 /var/lib/ntrip-caster
install -d -m 0750 -g ntrip /etc/ntrip-caster

if [ ! -f /etc/ntrip-caster/config.toml ]; then
  install -m 0640 -g ntrip config.example.toml /etc/ntrip-caster/config.toml
  echo "!! edit /etc/ntrip-caster/config.toml (passwords, bases, Django URL) before starting"
fi
if [ ! -f /etc/ntrip-caster/env ]; then
  printf 'NTRIP_DJANGO_KEY=\n' > /etc/ntrip-caster/env
  chmod 0640 /etc/ntrip-caster/env; chgrp ntrip /etc/ntrip-caster/env
  echo "!! put the Django caster key in /etc/ntrip-caster/env"
fi

install -m 0644 deploy/ntrip-caster.service /etc/systemd/system/ntrip-caster.service
systemctl daemon-reload
systemctl enable ntrip-caster >/dev/null

if /usr/local/bin/ntrip-caster check-config --config /etc/ntrip-caster/config.toml; then
  systemctl restart ntrip-caster
  sleep 1
  systemctl --no-pager --lines=5 status ntrip-caster || true
else
  echo "config not valid yet; service not started"
fi
