#!/bin/sh
# Starts Nieuwser on a Kobo in place of the reader's own software (Nickel). Nieuwser quits on
# the power button; the reader then reboots, which is the dependable way to get Nickel back.
# Wi-Fi keeps the state Nickel left it in, so connect before starting.

cd "$(dirname "$0")" || exit 1

VENDOR="nickel hindenburg sickel sickel-launcher fickel strickel fontickel adobehost foxitpdf iink fmon"

sync
killall -TERM $VENDOR 2>/dev/null
# Nickel does not always go when asked, and would draw over Nieuwser if it stayed.
for _ in 1 2 3 4 5; do
	pidof nickel >/dev/null || break
	sleep 1
done
killall -KILL $VENDOR 2>/dev/null

export NIEUWSER_DATA_DIR="$PWD/data"
./nieuwser >>nieuwser.log 2>&1

sync
[ "$NIEUWSER_NO_REBOOT" ] || reboot
