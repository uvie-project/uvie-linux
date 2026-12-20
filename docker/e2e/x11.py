"""Exercise the release daemon in a disposable Xvfb + GTK3 session.

Run after docker/run.sh, in a VM with no physical input devices. In the
test container install xvfb, xauth, dbus-x11, xclip, xdotool, python3-evdev,
python3-xlib, python3-gi and gir1.2-gtk-3.0. Run `python3 docker/e2e/x11.py`
with uinput access, CAP_MKNOD and access to the test keyboard (event0).
"""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import signal
import struct
import subprocess as sp
import sys
import tempfile
import threading
import time

import evdev
import gi
import mknodes
from Xlib import X, display
from Xlib.ext import xtest

gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk


def bridge(trace):
    # Xvfb cannot read uinput. Relay only successful input_event writes
    # from our child, even on VMs where event1 cannot be opened.
    server = display.Display()
    for line in trace:
        match = re.search(r'write\(\d+, "((?:\\x[0-9a-f]{2}){24})", 24\)\s+= 24', line)
        if not match:
            continue
        raw = bytes.fromhex(match[1].replace("\\x", ""))
        _, _, kind, code, value = struct.unpack("qqHHi", raw)
        if kind == evdev.ecodes.EV_KEY and value in (0, 1):
            xtest.fake_input(server, X.KeyPress if value else X.KeyRelease, code + 8)
            server.flush()


def copy(text):
    sp.run(["xclip", "-selection", "clipboard"], input=text.encode(), check=True, timeout=2)
    time.sleep(.05)


def clipboard():
    return sp.check_output(["xclip", "-selection", "clipboard", "-o"], timeout=2).decode()


def send_keys(keyboard, keys):
    for char in keys:
        code = evdev.ecodes.ecodes["KEY_" + {" ": "SPACE", "<": "BACKSPACE"}.get(char, char.upper())]
        for value in (1, 0):
            keyboard.write(evdev.ecodes.EV_KEY, code, value)
            keyboard.syn()
            time.sleep(.003)


def exercise(keyboard, field, cfg, other, other_xid):
    expected = initial_text()

    def check_text(entry, wanted, timeout=1):
        start = time.monotonic()
        while time.monotonic() - start < timeout:
            result = []
            ready = threading.Event()

            def read():
                result.append(entry.get_text())
                ready.set()

            GLib.idle_add(read, priority=GLib.PRIORITY_DEFAULT)
            if not ready.wait(timeout):
                raise TimeoutError("GTK stopped responding")
            if result[0] == wanted:
                return time.monotonic() - start
            time.sleep(.01)
        raise AssertionError(f"GTK text: {result[0][-200:]!r}, expected {wanted[-200:]!r}")

    def type_and_check(keys, text):
        nonlocal expected
        expected += text
        send_keys(keyboard, keys)
        return check_text(field, expected)

    settings = json.loads(cfg.read_text())
    cfg.write_text(json.dumps({**settings, "enabled": False}))
    time.sleep(.75)
    type_and_check("chaof ", "chaof ")
    # An editor can truncate the file before writing the new settings.
    cfg.write_text("{")
    time.sleep(.75)
    type_and_check("chaof ", "chaof ")
    cfg.write_text(json.dumps(settings))
    time.sleep(.75)
    type_and_check("tos<<", "t")
    type_and_check(" ", " ")
    copy("first")
    type_and_check("chaof<f vieetj dduwowcj ", "ch\u00e0o vi\u1ec7t \u0111\u01b0\u1ee3c ")
    time.sleep(.6)
    assert clipboard() == "first"
    copy("second")
    type_and_check("tos ", "t\u00f3 ")
    time.sleep(.6)
    assert clipboard() == "second"
    type_and_check("tos ", "t\u00f3 ")
    copy("newer copy")
    time.sleep(.6)
    assert clipboard() == "newer copy"

    with sp.Popen(["xclip", "-quiet", "-selection", "clipboard"], stdin=sp.PIPE,
                  stderr=sp.DEVNULL) as owner:
        owner.stdin.write(b"stalled owner")
        owner.stdin.close()
        time.sleep(.15)
        assert clipboard() == "stalled owner"
        owner.send_signal(signal.SIGSTOP)
        try:
            type_and_check("tos ", "t\u00f3 ")
        finally:
            owner.send_signal(signal.SIGCONT)
            owner.terminate()

    time.sleep(.6)
    copy("soak")
    for i in range(int(os.environ.get("SOAK", "5"))):
        latency = type_and_check("chaof vieetj dduwowcj " * 12,
                                 "ch\u00e0o vi\u1ec7t \u0111\u01b0\u1ee3c " * 12)
        time.sleep(.6)
        saved = clipboard()
        assert saved == "soak", f"clipboard after burst {i}: {saved!r}"
        print(f"burst {i}: exact text and clipboard, tail {latency:.3f}s", flush=True)

    # Window changes need not generate a key or a pointer event on the
    # grabbed device. A pending replacement must not edit the new window.
    server = display.Display()
    try:
        type_and_check("to", "to")
        send_keys(keyboard, "s")
        server.set_input_focus(other_xid, X.RevertToParent, X.CurrentTime)
        assert server.get_input_focus().focus.id == other_xid
    finally:
        server.close()
    time.sleep(.3)
    check_text(other, "untouched")
    assert clipboard() == "soak", "A cancelled paste replaced the clipboard"
    send_keys(keyboard, "s ")
    check_text(other, "untoucheds ")
    check_text(field, expected)
    time.sleep(.6)
    assert clipboard() == "soak"


def initial_text():
    # Repeated Shift+Left is expensive in a long single-line field.
    return "abcd " * 950 if os.environ["REWRITE_MODE"] == "select_overwrite" else ""


def run():
    if Path("/proc/bus/input/devices").read_text().strip() or evdev.list_devices():
        raise RuntimeError("Refusing to run with existing input devices")
    cfg = Path.home() / ".config/uvie/settings.json"
    cfg.parent.mkdir(parents=True)
    cfg.write_text(json.dumps({"injection_mode": "clipboard", "rewrite_mode": os.environ["REWRITE_MODE"]}))
    window = Gtk.Window()
    field = Gtk.Entry()
    window.add(field)
    window.show_all()
    field.grab_focus()
    field.set_text(initial_text())
    field.set_position(-1)
    second = Gtk.Window()
    other = Gtk.Entry()
    second.add(other)
    second.show_all()
    other.grab_focus()
    other.set_text("untouched")
    other.set_position(-1)
    other_xid = second.get_window().get_xid()
    passed = threading.Event()
    xid = str(window.get_window().get_xid())
    with ExitStack() as stack:
        keyboard = stack.enter_context(evdev.UInput({1: list(range(1, 256))}, name="UVie Test Keyboard"))
        for node in mknodes.sync_nodes():
            stack.callback(Path(node).unlink, missing_ok=True)
        cmd = ["strace", "--kill-on-exit", "-xx", "-e", "trace=write",
               "/cargo-target/release/uvie-inputd"]
        with sp.Popen(cmd, stderr=sp.PIPE, text=True) as proc:
            threading.Thread(target=bridge, args=(proc.stderr,), daemon=True).start()

            def test():
                try:
                    assert proc.poll() is None
                    sp.run(["xdotool", "windowfocus", "--sync", xid],
                           check=True, timeout=2)
                    exercise(keyboard, field, cfg, other, other_xid)
                    passed.set()
                finally:
                    GLib.idle_add(Gtk.main_quit)

            GLib.timeout_add(750, lambda: threading.Thread(target=test).start())
            try:
                Gtk.main()
            finally:
                proc.kill()
                proc.wait(timeout=3)
    return 0 if passed.is_set() else 1


if __name__ == "__main__":
    if not Path("/.dockerenv").exists() or not __debug__:
        sys.exit("Run inside an isolated Docker VM with Python assertions enabled")
    if sys.argv[1:] == ["--child"] and os.environ.get("UVIE_XVFB_TEST") == "1":
        sys.exit(run())
    with tempfile.TemporaryDirectory() as home:
        env = dict(PATH=os.environ["PATH"], HOME=home, LANG="C.UTF-8", UVIE_XVFB_TEST="1",
                   REWRITE_MODE=os.environ.get("REWRITE_MODE", "backspace"),
                   GTK_IM_MODULE="gtk-im-context-simple", SOAK=os.environ.get("SOAK", "5"))
        sys.exit(sp.call(["xvfb-run", "-a", "dbus-run-session", "--", sys.executable,
                          __file__, "--child"], env=env))
