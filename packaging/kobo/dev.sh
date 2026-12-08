#!/bin/sh
# Builds the e-ink version of Nieuwser for Kobo and runs it in an emulated reader.
# Everything this downloads or builds lives in .eink/ at the top of the repository.
# See "E-ink" in PLAN.md.
set -eu

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
WORK=$ROOT/.eink
EMULATOR=$WORK/eink-emulator
EMULATOR_COMMIT=a991abe
TARGET=armv7-unknown-linux-gnueabihf
MACHINE=nieuwser
# The emulator has no Libra 2. This model needs no dump from a real device: its firmware is
# a download from Kobo, and it is a Clara BW inside.
MODEL=tolino-shine-5
FIRMWARE=5.12.232736
DEVICE_DIR=/mnt/onboard/.adds/nieuwser
# What package.sh stages for the release archive.
STAGED=${CARGO_TARGET_DIR:-$ROOT/target}/kobo-package/root/.adds/nieuwser

on_device() {
	ssh -i "$EMULATOR/build/ssh/id_ed25519" -p 2222 -F /dev/null -o LogLevel=ERROR \
		-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null root@127.0.0.1 "$@"
}

qmp() {
	python3 "$EMULATOR/scripts/eink-qmp.py" --machine "$MACHINE" "$@"
}

setup() {
	mkdir -p "$WORK"
	rustup target add "$TARGET"
	if [ ! -d "$EMULATOR" ]; then
		git clone https://github.com/katadelos/eink-emulator "$EMULATOR"
		git -C "$EMULATOR" checkout -q "$EMULATOR_COMMIT"
		# The submodule is listed with an SSH address, which needs a GitHub account.
		git -C "$EMULATOR" config submodule.qemu.url https://github.com/katadelos/qemu.git
		git -C "$EMULATOR" submodule update --init --depth 1 qemu
	fi
	(cd "$EMULATOR" && ./eink build)
	if [ ! -d "$EMULATOR/machines/$MACHINE" ]; then
		(cd "$EMULATOR" && ./eink create "$MACHINE" --model "$MODEL" --firmware "$FIRMWARE")
	fi
}

# Cross-compiles (fetching the toolchain the first time) and stages the reader's files.
package() {
	DIST=$WORK/dist "$ROOT/packaging/kobo/package.sh"
}

boot() {
	(cd "$EMULATOR" && ./eink run "$MACHINE" --headless --qmp-socket --serial-socket) \
		>"$WORK/emulator.log" 2>&1 &
	echo "booting; waiting for SSH"
	until on_device true 2>/dev/null; do sleep 5; done
	echo "the reader is up"
}

stop() {
	on_device 'killall -TERM nieuwser.sh nieuwser' 2>/dev/null || true
}

deploy() {
	package
	stop
	on_device "mkdir -p $DEVICE_DIR"
	tar -C "$STAGED" -c . | on_device "tar -C $DEVICE_DIR -x"
}

run() {
	deploy
	on_device "NIEUWSER_NO_REBOOT=1 $DEVICE_DIR/nieuwser.sh >/dev/null 2>&1 &"
}

case "${1:-}" in
setup | package | boot | deploy | run | stop) "$1" ;;
shell) shift && on_device "$@" ;;
# shot FILE.png
shot) qmp screendump "$2" >/dev/null && echo "$2" ;;
# tap X Y, in screen pixels
tap) qmp tap "$2" "$3" >/dev/null ;;
off) qmp quit >/dev/null ;;
*)
	echo "usage: $0 setup|package|boot|deploy|run|stop|shell [COMMAND]|shot FILE|tap X Y|off" >&2
	exit 1
	;;
esac
