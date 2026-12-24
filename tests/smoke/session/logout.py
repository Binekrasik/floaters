#!/usr/bin/env python3
"""Log out of an isolated headless session with apps open.

Asserts that logging out asks before it does anything, that an app which closes when asked is gone
while one that refuses stays on the "Logging out" screen, that Cancel gives the desktop back with
that app, that "Exit anyway" kills it and ends the session, and that the session ends by itself once
the last app has closed.
"""
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor
from harness.keys import KEY_DELETE, KEY_ENTER, KEY_ESC, KEY_LEFTALT, KEY_LEFTCTRL, KEY_TAB

OUTPUT = "1280x800@60"
# A part of the desktop that the prompt covers.
CARD = (500, 330, 800, 470)

CLIENT = '''
import sys
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, GLib
name, title, refuses = sys.argv[1], sys.argv[2], sys.argv[3] == "refuses"
GLib.set_prgname(name)
window = Gtk.Window(title=title)
window.set_default_size(560, 380)
def close(*_):
    print("asked to close", flush=True)
    return refuses
window.connect("delete-event", close)
window.connect("destroy", Gtk.main_quit)
window.show_all()
Gtk.main()
'''


class Session:
    def __init__(self, binaries, artifacts):
        artifacts.mkdir(parents=True)
        self.compositor = Compositor(binaries, artifacts, ("--shell",), outputs=(OUTPUT,))
        applications = self.compositor.home / "data" / "applications"
        applications.mkdir(parents=True)
        for app, label, icon in (
            ("org.example.Notes", "Notes", "accessories-text-editor"),
            ("org.example.Music", "Music", "multimedia-player"),
        ):
            (applications / f"{app}.desktop").write_text(
                f"[Desktop Entry]\nType=Application\nName={label}\nIcon={icon}\nExec=true\n"
            )

    def app(self, name, title, answer):
        count = len(self.compositor.snapshot()["windows"])
        client = self.compositor.launch(["python3", "-c", CLIENT, name, title, answer])
        self.compositor.wait_for(lambda: len(self.compositor.snapshot()["windows"]) == count + 1, f"{title} mapped")
        return client

    def titles(self):
        return [window["title"] for window in self.compositor.snapshot()["windows"]]

    def ask(self):
        """Opens the prompt that asks whether to log out."""
        self.key(KEY_LEFTCTRL, True)
        self.compositor.chord(KEY_LEFTALT, KEY_DELETE)
        self.key(KEY_LEFTCTRL, False)

    def key(self, code, pressed):
        self.compositor.test_input({"type": "key", "code": code, "pressed": pressed})

    def press_last(self, code):
        """Presses a key that can end the compositor before it answers."""
        try:
            self.key(code, True)
        except (OSError, ValueError):
            pass

    def capture(self, name):
        # Hover fades and app icons settle within this.
        time.sleep(0.6)
        return self.compositor.capture("Headless-1", f"{name}.png")


def run(binaries, artifacts):
    session = Session(binaries, artifacts)
    compositor = session.compositor
    try:
        polite = session.app("org.example.Music", "Now playing", "closes")
        stubborn = session.app("org.example.Notes", "Unsaved notes", "refuses")
        desktop = session.capture("desktop")
        session.ask()
        session.capture("exit-prompt")
        assert len(session.titles()) == 2, "asking to log out closed an app"
        compositor.key(KEY_ESC)
        compositor.wait_for(
            lambda: session.capture("answered").crop(CARD) == desktop.crop(CARD), "the desktop after Escape")

        session.ask()
        compositor.key(KEY_ENTER)
        compositor.wait_for(lambda: session.titles() == ["Unsaved notes"], "the app that closes")
        assert polite.wait(timeout=5) == 0
        waiting = session.capture("logging-out")
        # The screen covers the whole output, the taskbar included.
        assert all(waiting.getpixel(at) != desktop.getpixel(at) for at in ((20, 20), (1260, 780)))
        compositor.key(KEY_ENTER)
        assert session.titles() == ["Unsaved notes"], "Enter must not throw away unsaved work"
        print("logging out waits for the app that is still open: ok")

        compositor.key(KEY_ESC)
        kept = session.capture("cancelled")
        assert all(kept.getpixel(at) == desktop.getpixel(at) for at in ((20, 20), (1260, 780)))
        assert session.titles() == ["Unsaved notes"] and stubborn.poll() is None
        print("cancelling gives the desktop back: ok")

        session.ask()
        compositor.key(KEY_ENTER)
        time.sleep(0.6)
        # Tab reaches "Cancel" first.
        for code in (KEY_TAB, KEY_TAB):
            compositor.key(code)
        session.press_last(KEY_ENTER)
        assert compositor.process.wait(timeout=5) == 0, "the compositor didn't exit cleanly"
        assert stubborn.wait(timeout=2) != 0, "the app wasn't killed"
        print("exiting anyway kills the app and ends the session: ok")
    finally:
        compositor.close()
    logs.check(artifacts)


def run_last_app(binaries, artifacts):
    session = Session(binaries, artifacts)
    compositor = session.compositor
    try:
        client = session.app("org.example.Music", "Now playing", "closes")
        session.ask()
        session.press_last(KEY_ENTER)
        assert compositor.process.wait(timeout=10) == 0, "the compositor didn't exit cleanly"
        assert client.wait(timeout=2) == 0, "the app didn't get to close by itself"
        print("the session ends once the last app closed: ok")
    finally:
        compositor.close()
    logs.check(artifacts)


def main():
    parser = arguments.parser(__doc__)
    args = parser.parse_args()
    arguments.require_binaries(parser, args, "floaters", "floaters-shell", "floaters-warden")
    binaries = arguments.binaries(args)
    artifacts = arguments.artifacts(args, "floaters-logout-")
    run(binaries, artifacts / "stay")
    run_last_app(binaries, artifacts / "last")


if __name__ == "__main__":
    main()
