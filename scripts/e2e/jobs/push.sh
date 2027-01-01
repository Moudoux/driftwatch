#!/bin/sh
# Puts the test scripts into the guest, and with `bin` also the programs from target/release.
set -eu
cd "$(dirname "$0")"
for f in setup.sh lib.sh nginx.conf speed.sh ui.sh t*.sh; do ./vm.sh put "$f" "/root/$f"; done
[ "${1:-}" = bin ] || exit 0
target=../../../target
for f in "$target/release/driftwatch" "$target/release/driftwatch-lab" "$target/release/dw" "$target/prototype/release/jobs-proto"; do
	# The prototype is only there on one machine, to compare the speed.
	[ ! -f "$f" ] || ./vm.sh put "$f" "/usr/local/bin/$(basename "$f")"
done
./vm.sh ssh /root/setup.sh
