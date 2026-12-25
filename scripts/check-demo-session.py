"""Check demo shutdown and startup errors on private Linux X11 displays.

Run python3 -B scripts/check-demo-session.py target/debug/gpui-terminal
after building the demo. Requires Xvfb, xvfb-run -d, xauth, xdotool,
timeout, /proc and Python 3 with python-xlib. No keyboard or mouse input.
"""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


# Run in place of the interactive shell. Match the visible window by the
# demo's own PID and title on the display allocated by xvfb-run.
CHILD = r"""
import os
from pathlib import Path
import signal
import subprocess
import time

window = subprocess.check_output([
    "xdotool", "search", "--sync", "--onlyvisible", "--all",
    "--pid", str(os.getppid()), "--name", "gpui-terminal",
], text=True, timeout=30).splitlines()[0]
closing = os.environ["CASE"] == "close"
if closing:
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
Path("ready").write_text(str(os.getpid()))
if closing:
    # Xvfb has no window manager to translate _NET_CLOSE_WINDOW.
    from Xlib.display import Display
    from Xlib.protocol.event import ClientMessage
    display = Display()
    target = display.create_resource_object("window", int(window))
    target.send_event(ClientMessage(
        window=target, client_type=display.intern_atom("WM_PROTOCOLS"),
        data=(32, [display.intern_atom("WM_DELETE_WINDOW"), 0, 0, 0, 0]),
    ))
    display.sync()
    Path("requested").touch()
    time.sleep(8)
    Path("survived").touch()
"""


def check(binary: Path, case: str) -> None:
    with tempfile.TemporaryDirectory(prefix="demo-session-") as directory:
        root = Path(directory)
        runtime = root / "run"
        runtime.mkdir(mode=0o700)
        shell = root / "child"
        if case == "window":
            # There won't be a visible window. Record the PID before GPUI
            # finishes initializing the renderer and outlive a bare hangup.
            shell.write_text("#!/bin/sh\ntrap '' HUP\necho $$ > ready\nexec sleep 8\n")
        elif case != "missing":
            shell.write_text(f"#!{sys.executable} -B\n" + CHILD)
        if case != "missing":
            shell.chmod(0o700)
        env = {
            "PATH": os.defpath,
            "HOME": str(root),
            "XDG_RUNTIME_DIR": str(runtime),
            "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_DATA_HOME": str(root / "data"),
            "XDG_CACHE_HOME": str(root / "cache"),
            "XDG_STATE_HOME": str(root / "state"),
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=/dev/null",
            "LP_NUM_THREADS": "2",
            "SHELL": str(shell),
            "CASE": case,
        }
        if case == "window":
            # Hide both Vulkan and EGL drivers from this process. X11 still
            # starts, but GPUI cannot create the window's rendering surface.
            missing = str(root / "missing.json")
            env.update(VK_DRIVER_FILES=missing, VK_ICD_FILENAMES=missing,
                       __EGL_VENDOR_LIBRARY_FILENAMES=missing)
        failure = {"missing": "starting shell", "window": "opening terminal window"}.get(case)
        result = subprocess.run([
            "xvfb-run", "-d", "-w", "1", "-s", "-screen 0 1280x800x24 -noreset",
            "timeout", "-k", "2s", "6s" if failure else "40s", binary,
        ], cwd=root, env=env, stderr=subprocess.PIPE, text=True)
        if case != "missing":
            if not (root / "ready").exists():
                raise SystemExit(f"{case}: child did not start ({result.returncode}): {result.stderr}")
            pid = int((root / "ready").read_text())
            if case == "close" and not (root / "requested").exists():
                raise SystemExit("failed to request a window close")
            if (root / "survived").exists():
                raise SystemExit("child was still running eight seconds after the close request")
            if Path(f"/proc/{pid}").exists():
                # The failing control can leave our fixture alive. Let it
                # expire before its private working directory is removed.
                deadline = time.monotonic() + 9
                while Path(f"/proc/{pid}").exists() and time.monotonic() < deadline:
                    time.sleep(0.05)
                raise SystemExit(f"{case}: child {pid} survived demo shutdown")
        if failure:
            if result.returncode != 1 or failure not in result.stderr or "panicked" in result.stderr:
                raise SystemExit(f"expected error {failure}, got {result.returncode}: {result.stderr}")
        elif result.returncode:
            raise SystemExit(f"{case}: no clean window run ({result.returncode}): {result.stderr}")
        print(f"{case}: passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="built gpui-terminal demo")
    binary = parser.parse_args().binary.resolve(strict=True)
    failures = []
    for case in ("natural", "close", "missing", "window"):
        try:
            check(binary, case)
        except SystemExit as error:
            failures.append(str(error))
    if failures:
        raise SystemExit("\n".join(failures))
