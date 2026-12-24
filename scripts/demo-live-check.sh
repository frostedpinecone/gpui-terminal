#!/usr/bin/env bash
# File:          demo-live-check.sh
# Repository:    gpui-terminal
# Path:          scripts/demo-live-check.sh
# Last changed:  2026-12-24
# Summary:       Runs the two program outputs that once crashed the widget in the standalone demo on Xvfb.
#
# Description:
#   Starts the built demo twice on a private Xvfb display with no window manager. Each run
#   uses a small script as $SHELL, which the demo starts in its PTY:
#     wide      prints a wide character, returns to column 0 and deletes one cell
#     scrolled  prints 60 lines, scrolls the view to the top of its history with the wheel,
#               then deletes a line below the first row
#   A check passes when the demo is still running after its script reached the end. Before
#   525d36f the demo exited on both with a panic in Alacritty. The scrolled check cannot see
#   whether the view scrolled: look at scrolled/scrolled.png, which must show the first
#   lines.
#   Every run has its own display, a scratch HOME, configuration, cache and runtime
#   directory under OUT_DIR, and no session bus. The demo opens no files or addresses.
#   Needs Xvfb with -displayfd, xrandr, xdotool, ImageMagick's import and identify, and seq.
#
# Usage:         scripts/demo-live-check.sh OUT_DIR
#                OUT_DIR must be new or empty. Build the demo first with
#                cargo build --locked --bin gpui-terminal. On a shared host run it inside
#                agent-builds.slice. Exit 0 when both checks pass, 1 when one fails or a
#                tool is missing, 2 on invalid usage.
# Env:           APP - binary to run (default: target/debug/gpui-terminal in the project)
#                START_TIMEOUT - seconds to wait for the window and its first frame (default: 60)

set -euo pipefail

usage() {
	cat <<'EOF'
Usage: scripts/demo-live-check.sh OUT_DIR

Run the standalone demo twice on private Xvfb displays, each time with a script
as its shell: one leaves half a wide character in column 0, the other deletes a
line while the view is scrolled to the top of its history. OUT_DIR must be new
or empty and receives one folder per check with app.log, xvfb.log and captures.

APP overrides the binary (default: the project's target/debug/gpui-terminal).
START_TIMEOUT is the wait for the window and its first frame (default: 60).

Exit status: 0 both checks passed, 1 a check failed or a tool is missing,
2 invalid usage.
EOF
}

if [[ ${1-} == -h || ${1-} == --help ]]; then
	usage
	exit 0
fi
if (($# != 1)); then
	usage >&2
	exit 2
fi
out=$1
if [[ -e $out && -n $(ls -A -- "$out") ]]; then
	printf 'demo-live-check: %s is not empty; name a new folder\n' "$out" >&2
	exit 2
fi
start_timeout=${START_TIMEOUT:-60}
[[ $start_timeout =~ ^[1-9][0-9]*$ ]] || {
	printf 'demo-live-check: START_TIMEOUT must be a whole number of seconds\n' >&2
	exit 2
}

project=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
app=${APP:-$project/target/debug/gpui-terminal}
for tool in Xvfb xrandr xdotool import identify seq; do
	command -v "$tool" >/dev/null || {
		printf 'demo-live-check: %s not found on PATH\n' "$tool" >&2
		exit 1
	}
done
[[ -x $app ]] || {
	printf 'demo-live-check: %s is not an executable; build the demo first\n' "$app" >&2
	exit 1
}

mkdir -p -- "$out"
out=$(cd -- "$out" && pwd -P)
mkdir -- "$out/shells" "$out/home" "$out/run"
chmod 700 "$out/run"

# Each script runs as the demo's shell, inside its PTY and on its display.
cat >"$out/shells/wide" <<'EOF'
#!/bin/bash
printf 'wide: start\r\n'
printf '\xe6\xb0\xb4\r\x1b[P'
sleep 4
printf '\r\nwide: finished\r\n'
echo finished >"${MARK:?}"
sleep 600
EOF
cat >"$out/shells/scrolled" <<'EOF'
#!/bin/bash
for n in $(seq 1 60); do printf 'line %s\r\n' "$n"; done
window=
for _ in $(seq 1 150); do
	window=$(xdotool search --name 'gpui-terminal' 2>/dev/null | head -1) && [ -n "$window" ] && break
	sleep 0.2
done
sleep 2
eval "$(xdotool getwindowgeometry --shell "$window")"
xdotool mousemove $((X + WIDTH / 2)) $((Y + HEIGHT / 2))
xdotool click --repeat 40 --delay 40 4
echo scrolled >"${MARK:?}.scrolled"
sleep 4
printf '\x1b[5;1H\x1b[M'
sleep 4
printf '\x1b[999;1Hscrolled: finished\r\n'
echo finished >"${MARK:?}"
sleep 600
EOF
chmod +x "$out"/shells/*

xpid='' apid=''
stop() {
	# Under set -e a failed kill, such as for a demo that already exited, would
	# end the trap before Xvfb is stopped.
	if [[ -n $apid ]]; then kill "$apid" 2>/dev/null || true; fi
	if [[ -n $xpid ]]; then kill "$xpid" 2>/dev/null || true; fi
	wait 2>/dev/null || true
	xpid='' apid=''
}
trap stop EXIT

# Runs one check in this shell, so that stop can end what it started. Leaves
# its failure in problem, or nothing there when it passed.
problem=
run() {
	local name=$1 dir=$out/$1 display display_fd window colours deadline
	problem=
	mkdir -- "$dir"
	# Let the server reserve a display. Lock files in a private /tmp cannot
	# tell us which abstract X11 sockets are already in use.
	exec {display_fd}< <(exec Xvfb -displayfd 1 -screen 0 1400x900x24 -nolisten tcp -noreset 2>"$dir/xvfb.log")
	xpid=$!
	if ! IFS= read -r -t 10 -u "$display_fd" display || [[ ! $display =~ ^[0-9]+$ ]] || ! kill -0 "$xpid" 2>/dev/null; then
		problem="Xvfb did not start; see $dir/xvfb.log"
		return
	fi
	exec {display_fd}<&-
	export DISPLAY=":$display"
	# Xvfb reports a 1280x1024 monitor whatever the screen's size, and the
	# pointer stops at its edge.
	if ! {
		xrandr --newmode check 0 1400 0 0 1400 900 0 0 900 &&
			xrandr --addmode screen check && xrandr --output screen --mode check
	} 2>>"$dir/xvfb.log"; then
		problem="could not set the monitor size; see $dir/xvfb.log"
		return
	fi
	env -u WAYLAND_DISPLAY HOME="$out/home" XDG_CONFIG_HOME="$out/home/.config" \
		XDG_CACHE_HOME="$out/home/.cache" XDG_RUNTIME_DIR="$out/run" \
		DBUS_SESSION_BUS_ADDRESS=unix:path=/dev/null SHELL="$out/shells/$name" MARK="$dir/mark" \
		"$app" >"$dir/app.log" 2>&1 &
	apid=$!
	deadline=$((SECONDS + start_timeout))
	window=
	while ((SECONDS < deadline)) && kill -0 "$apid" 2>/dev/null; do
		window=$(xdotool search --name 'gpui-terminal' 2>/dev/null | head -1 || true)
		[[ -n $window ]] && break
		sleep 0.2
	done
	if [[ -z $window ]]; then
		problem="no window appeared; see $dir/app.log"
		return
	fi
	# Until its first frame the window is a single colour.
	colours=0
	while ((SECONDS < deadline)) && kill -0 "$apid" 2>/dev/null; do
		colours=$(import -window "$window" png:- 2>/dev/null | identify -format %k - 2>/dev/null) || colours=0
		((colours > 1)) && break
		sleep 0.2
	done
	# Without a window manager nothing gives the window keyboard focus.
	xdotool windowfocus --sync "$window" 2>/dev/null || true
	deadline=$((SECONDS + 40))
	while ((SECONDS < deadline)) && kill -0 "$apid" 2>/dev/null && [[ ! -f $dir/mark ]]; do
		if [[ $name == scrolled && -f $dir/mark.scrolled && ! -f $dir/scrolled.png ]]; then
			sleep 1
			import -window root "$dir/scrolled.png"
		fi
		sleep 0.2
	done
	sleep 1
	import -window root "$dir/after.png" 2>/dev/null || true
	if ! kill -0 "$apid" 2>/dev/null; then
		problem="the demo exited; see $dir/app.log"
	elif [[ ! -f $dir/mark ]]; then
		problem="the script did not finish; see $dir"
	fi
}

failed=0
for name in wide scrolled; do
	run "$name"
	stop
	if [[ -z $problem ]]; then
		printf 'ok    %-9s demo running, script finished\n' "$name"
	else
		printf 'FAIL  %-9s %s\n' "$name" "$problem"
		failed=1
	fi
done
exit "$failed"
