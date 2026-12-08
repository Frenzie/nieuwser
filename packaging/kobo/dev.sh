#!/bin/sh
# Builds the e-ink version of Nieuwser for Kobo and runs it in an emulated reader.
# Everything this downloads or builds lives in .eink/ at the top of the repository.
# See "E-ink" in PLAN.md.
set -eu

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
WORK=$ROOT/.eink
EMULATOR=$WORK/eink-emulator
EMULATOR_COMMIT=a991abe
TOOLCHAIN=arm-kobo-linux-gnueabihf
TOOLCHAIN_URL=https://github.com/koreader/koxtoolchain/releases/download/2026.08/kobo.tar.zst
TARGET=armv7-unknown-linux-gnueabihf
MACHINE=nieuwser
# The emulator has no Libra 2. This model needs no dump from a real device: its firmware is
# a download from Kobo, and it is a Clara BW inside.
MODEL=tolino-shine-5
FIRMWARE=5.12.232736
DEVICE_DIR=/mnt/onboard/.adds/nieuwser
FONTS=${NIEUWSER_FONTS:-/usr/share/fonts/truetype/noto}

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
	if [ ! -d "$WORK/x-tools/$TOOLCHAIN" ]; then
		curl -L --fail "$TOOLCHAIN_URL" | tar --zstd -x -C "$WORK"
	fi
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

build() {
	PATH=$WORK/x-tools/$TOOLCHAIN/bin:$PATH \
		CC_armv7_unknown_linux_gnueabihf=$TOOLCHAIN-gcc \
		CXX_armv7_unknown_linux_gnueabihf=$TOOLCHAIN-g++ \
		AR_armv7_unknown_linux_gnueabihf=$TOOLCHAIN-ar \
		CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=$TOOLCHAIN-gcc \
		cargo build --release -p nieuwser --no-default-features --features eink \
		--target "$TARGET" --manifest-path "$ROOT/Cargo.toml"
}

# Collects what goes into .adds/nieuwser on the reader.
package() {
	build
	rm -rf "$WORK/package"
	mkdir -p "$WORK/package/fonts"
	cp "$ROOT/target/$TARGET/release/nieuwser" "$ROOT/packaging/kobo/nieuwser.sh" "$WORK/package/"
	cp "$FONTS"/NotoSans-Regular.ttf "$FONTS"/NotoSans-Bold.ttf "$FONTS"/NotoSans-Italic.ttf \
		"$FONTS"/NotoSans-BoldItalic.ttf "$WORK/package/fonts/"
	echo "packaged in $WORK/package"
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
	tar -C "$WORK/package" -c . | on_device "tar -C $DEVICE_DIR -x"
}

run() {
	deploy
	on_device "NIEUWSER_NO_REBOOT=1 $DEVICE_DIR/nieuwser.sh >/dev/null 2>&1 &"
}

case "${1:-}" in
setup | build | package | boot | deploy | run | stop) "$1" ;;
shell) shift && on_device "$@" ;;
# shot FILE.png
shot) qmp screendump "$2" >/dev/null && echo "$2" ;;
# tap X Y, in screen pixels
tap) qmp tap "$2" "$3" >/dev/null ;;
off) qmp quit >/dev/null ;;
*)
	echo "usage: $0 setup|build|package|boot|deploy|run|stop|shell [COMMAND]|shot FILE|tap X Y|off" >&2
	exit 1
	;;
esac
