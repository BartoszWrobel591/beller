#!/usr/bin/env bash
set -euo pipefail

project_dir="$(dirname "$0")"
installed_program="$HOME/.local/bin/beller"
installed_service="$HOME/.config/systemd/user/beller.service"

build_release() {
  PATH="$HOME/.cargo/bin:$PATH" cargo build --release
}

install_program_and_service() {
  install -D -m 755 target/release/beller "$installed_program"
  install -D -m 644 beller.service "$installed_service"
}

enable_and_restart_service() {
  systemctl --user daemon-reload
  systemctl --user enable beller.service
  systemctl --user restart beller.service
}

cd "$project_dir"
build_release
install_program_and_service
enable_and_restart_service
echo "Installed and running. Logs: journalctl --user -u beller -f"
