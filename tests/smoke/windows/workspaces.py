#!/usr/bin/env python3
"""Check workspaces, three-finger swipes and the overview on headless Floaters.

Asserts that Super+Shift+Left/Right create and switch workspaces and that empty ones disappear;
that a swipe moves the desktop with the fingers, holds still with them, turns back with them and
goes where they were heading when they lift; the same for the overview; that three fingers on a
touchscreen do what they do on a touchpad and take their touches back from the client beneath; and
that the overview's cards, workspace strip and add button work with pointer, wheel and keys; that
its windows cover everything else in it, cards sink under a press
and can be carried to workspaces by pointer and finger, workspaces can be carried to another place in
the strip and new ones out of the add button, which stays where it is, its outlines follow the accent in shell.toml, and
that switching, creating and rearranging workspaces leaves it open.
Positions are measured in captures. `--scale` runs the first output scaled.

It never touches the running desktop.
"""
from pathlib import Path
import sys
import time

from PIL import Image, ImageChops

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor, Settings, rule
from harness.keys import BTN_LEFT, KEY_ENTER, KEY_ESC, KEY_LEFT, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_RIGHT, KEY_TAB

sys.dont_write_bytecode = True
RED, GREEN, BLUE = (200, 40, 40), (40, 160, 80), (40, 80, 200)
ACCENTS = (225, 173, 255), (120, 255, 10)
# Touchpad units that move by one workspace, that open the overview, and that decide the axis.
WORKSPACE, OVERVIEW, SLOP = 400.0, 300.0, 8.0

WINDOW = '''
import sys
import gi
gi.require_version("Gdk", "3.0")
gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, Gtk
colour = [int(part) / 255 for part in sys.argv[1].split(",")]
window = Gtk.Window(title=sys.argv[1])
window.set_default_size(500, 400)
area = Gtk.DrawingArea()
area.add_events(Gdk.EventMask.TOUCH_MASK)
def draw(_, context):
    context.set_source_rgb(*colour)
    context.paint()
area.connect("draw", draw)
area.connect("touch-event", lambda _, event: print("touch", event.type.value_nick, flush=True))
window.add(area)
window.connect("destroy", Gtk.main_quit)
window.show_all()
Gtk.main()
'''


def bounds(image, colour):
    """The box around the pixels of `colour`, or None when there are none."""
    difference = ImageChops.difference(image, Image.new("RGB", image.size, colour)).split()
    furthest = ImageChops.lighter(ImageChops.lighter(difference[0], difference[1]), difference[2])
    return furthest.point(lambda value: 255 if value < 6 else 0).getbbox()


class Test:
    def __init__(self, binaries, artifacts, scale):
        self.artifacts = artifacts
        self.compositor = Compositor(binaries, artifacts, ("--shell",), outputs=("1920x1080@60", "1280x1024@60"))
        self.scale = scale
        self.width = 1920 / scale
        self.height = 1080 / scale

    def state(self):
        snapshot = self.compositor.snapshot()
        return snapshot["workspaces"].index(snapshot["workspace"]), len(snapshot["workspaces"]), snapshot["overview"]

    def expect(self, current, count, overview=False, what="the workspaces"):
        try:
            self.compositor.wait_for(lambda: self.state() == (current, count, overview), what, 5)
        except TimeoutError:
            raise AssertionError(f"{what}: {self.state()} instead of {(current, count, overview)}") from None
        self.compositor.wait_for(lambda: not self.compositor.snapshot()["animating"], f"{what} to settle", 5)

    def keys(self, *codes):
        for pressed, order in ((True, codes), (False, codes[::-1])):
            for code in order:
                self.compositor.test_input({"type": "key", "code": code, "pressed": pressed})

    def step(self, key):
        self.keys(KEY_LEFTMETA, KEY_LEFTSHIFT, key)

    def toggle_overview(self):
        self.keys(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_TAB)

    def window(self, colour):
        before = {window["id"] for window in self.windows()}
        name = ",".join(map(str, colour))
        self.compositor.launch(["python3", "-c", WINDOW, name])
        self.compositor.wait_for(lambda: {window["id"] for window in self.windows()} - before, f"the window {name}")
        self.compositor.wait_for(lambda: not self.compositor.snapshot()["animating"], "the window to open")

    def windows(self):
        return self.compositor.snapshot()["windows"]

    def close_focused(self):
        response = self.compositor.request({"type": "action", "action": "close", "window": None})
        assert response["error"] is None, response

    def see(self, name, colour):
        return bounds(self.compositor.capture("Headless-1", f"{name}.png"), colour)

    def begin(self):
        self.compositor.test_input({"type": "swipe_begin", "fingers": 3})

    def move(self, dx=0.0, dy=0.0, steps=5):
        for _ in range(steps):
            self.compositor.test_input({"type": "swipe_update", "dx": dx / steps, "dy": dy / steps})
            time.sleep(0.008)

    def frame(self):
        """Long enough for the last movement to reach the screen."""
        time.sleep(0.05)

    def lift(self, cancelled=False):
        self.compositor.test_input({"type": "swipe_end", "cancelled": cancelled})

    def rest(self):
        """Longer than the fingers' speed counts, so only their position does."""
        time.sleep(0.1)

    def test_keys(self):
        self.expect(0, 1, what="one workspace at the start")
        self.window(RED)
        self.step(KEY_RIGHT)
        self.expect(1, 2, what="a new workspace on the right")
        assert self.see("empty", RED) is None
        self.step(KEY_RIGHT)
        time.sleep(0.2)
        self.expect(1, 2, what="no second empty workspace")
        self.step(KEY_LEFT)
        self.expect(0, 1, what="the empty workspace to disappear when left")
        self.step(KEY_LEFT)
        self.expect(0, 2, what="a new workspace on the left")
        self.window(GREEN)
        self.close_focused()
        self.expect(0, 1, what="the workspace to disappear with its last window")
        assert self.see("back", RED) is not None
        print("keys and empty workspaces: ok")

    def test_swipe(self):
        self.step(KEY_RIGHT)
        self.window(GREEN)
        self.expect(1, 2, what="two workspaces")
        home = self.see("green", GREEN)

        def offset(name):
            """How far the green window is from its place, in workspaces."""
            seen = self.see(name, GREEN)
            return (seen[0] - home[0]) / 1920
        self.begin()
        self.move(dx=SLOP)
        self.move(dx=WORKSPACE / 4)
        self.rest()
        quarter = offset("quarter")
        assert abs(quarter - 0.25) < 0.03, quarter
        time.sleep(0.4)
        assert offset("held") == quarter, "the desktop moved while the fingers rested"
        assert self.compositor.snapshot()["workspace"] is not None and self.state()[0] == 1
        self.move(dx=WORKSPACE / 8)
        self.frame()
        further = offset("further")
        assert abs(further - quarter - 0.125) < 0.02, (quarter, further)
        both = self.see("both", RED)
        assert both is not None, "the neighbour isn't beside the current workspace"
        # Reaches past the right edge of its output by now, where the other output begins.
        assert self.see("both", GREEN)[2] == 1920
        beside = self.compositor.capture("Headless-2", "beside.png")
        assert bounds(beside, GREEN) is None, "the sliding window spills onto the other output"
        self.move(dx=-WORKSPACE * 3 / 8)
        self.rest()
        assert abs(offset("returned")) < 0.03, "the desktop didn't turn back with the fingers"
        self.lift()
        self.expect(1, 2, what="the same workspace after turning back")

        self.begin()
        self.move(dx=WORKSPACE * 0.4)
        self.rest()
        self.lift()
        self.expect(1, 2, what="less than half to spring back")
        assert self.see("sprung", GREEN) == home

        self.begin()
        self.move(dx=WORKSPACE * 0.7)
        self.rest()
        self.lift()
        self.expect(0, 2, what="more than half to switch")
        self.begin()
        self.move(dx=-WORKSPACE * 0.25, steps=4)
        self.lift()
        self.expect(1, 2, what="a flick to switch")

        # Caught while it settles, the view stays where the fingers caught it.
        self.step(KEY_LEFT)
        time.sleep(0.05)
        self.begin()
        self.rest()
        caught = self.see("caught", GREEN)
        time.sleep(0.4)
        assert self.see("caught-later", GREEN) == caught, "the caught view kept moving"
        self.lift(cancelled=True)
        self.expect(0, 2, what="the caught view to settle")

        self.begin()
        self.move(dx=WORKSPACE * 0.7)
        self.rest()
        self.lift()
        self.expect(0, 3, what="a swipe past the left end to create a workspace")
        self.begin()
        self.move(dx=WORKSPACE * 0.7)
        self.rest()
        self.lift()
        self.expect(0, 3, what="no second empty workspace from a swipe")
        self.begin()
        self.move(dx=-WORKSPACE * 0.7)
        self.rest()
        self.lift()
        self.expect(0, 2, what="the empty workspace to disappear when swiped away")
        print("touchpad swipes: ok")

    def test_overview_swipe(self):
        def top(name):
            """The top of the red window. Its miniature in the strip is always lower."""
            return self.see(name, RED)[1]
        home = top("red")
        self.begin()
        self.move(dy=-SLOP)
        self.move(dy=-OVERVIEW / 2)
        self.rest()
        half = top("overview-half")
        time.sleep(0.4)
        assert top("overview-held") == half != home, (half, home)
        self.move(dy=OVERVIEW / 4)
        self.frame()
        quarter = top("overview-quarter")
        self.move(dy=OVERVIEW / 4)
        self.rest()
        back = top("overview-back")
        assert abs(back - home) <= 3, (back, home)
        assert min(half, back) < quarter < max(half, back), (half, quarter, back)
        self.lift()
        self.expect(0, 2, what="the overview to stay closed")
        self.begin()
        self.move(dy=-OVERVIEW * 0.7)
        self.rest()
        self.lift()
        self.expect(0, 2, True, "the overview to open")
        self.begin()
        self.move(dx=-WORKSPACE * 0.7)
        self.rest()
        self.lift()
        self.expect(1, 2, True, "a swipe between workspaces in the overview")
        self.begin()
        self.move(dy=OVERVIEW * 0.7)
        self.rest()
        self.lift()
        self.expect(1, 2, what="the overview to close")
        print("overview swipes: ok")

    def fingers(self, kind, dx=0.0, dy=0.0):
        for slot in range(3):
            event = {"type": kind, "slot": slot}
            if kind != "touch_up":
                event.update(x=self.width / 2 - 60 + slot * 60 + dx, y=self.height / 2 + dy)
            self.compositor.test_input(event)
        self.compositor.test_input({"type": "touch_frame"})

    def swipe_touchscreen(self, dx=0.0, dy=0.0, check=None):
        self.fingers("touch_down")
        for step in range(1, 11):
            self.fingers("touch_motion", dx * step / 10, dy * step / 10)
            time.sleep(0.008)
        self.rest()
        if check:
            check()
        self.fingers("touch_up")

    def test_touchscreen(self):
        home = self.see("touch-home", GREEN)

        def under_fingers():
            moved = (self.see("touch-held", GREEN)[0] - home[0]) / self.scale
            # Less than the fingers by what they moved before the axis was clear.
            assert 0 <= 0.2 * self.width - moved <= 24, f"the desktop moved {moved} under the fingers"
        self.swipe_touchscreen(dx=0.2 * self.width, check=under_fingers)
        self.expect(1, 2, what="a short touchscreen swipe to spring back")
        touches = (self.artifacts / "python3.log").read_text().split()
        assert 0 < touches.count("touch-begin") == touches.count("touch-cancel"), touches
        self.swipe_touchscreen(dx=0.6 * self.width)
        self.expect(0, 2, what="a touchscreen swipe to switch")
        self.swipe_touchscreen(dy=-0.3 * self.height)
        self.expect(0, 2, True, "a touchscreen swipe up to open the overview")
        self.swipe_touchscreen(dy=0.3 * self.height)
        self.expect(0, 2, what="a touchscreen swipe down to close it")
        print("touchscreen swipes: ok")

    def strip(self):
        """The strip's miniature height and the centre line of its miniatures."""
        height = min(max(self.height * 0.13, 56), 160)
        return height, self.height - 7 - 24 - height / 2

    def add_button(self, count):
        height, y = self.strip()
        miniature = height * self.width / self.height
        total = count * (miniature + 16) + height
        return self.width / 2 + total / 2 - height / 2, y

    def test_overview(self):
        self.toggle_overview()
        self.expect(0, 2, True, "Super+Shift+Tab to open the overview")
        red = self.see("overview", RED)
        assert red is not None and self.see("overview", GREEN) is not None, "the strip shows no miniatures"
        centre = ((red[0] + red[2]) / 2 / self.scale, (red[1] + red[3]) / 3 / self.scale)
        self.compositor.click(*centre)
        self.expect(0, 2, what="a click on a card to close the overview")
        self.toggle_overview()
        self.expect(0, 2, True)
        self.compositor.click(*self.add_button(2))
        self.expect(2, 3, True, "the add button to create a workspace in the open overview")
        self.compositor.click(*self.add_button(3))
        time.sleep(0.2)
        self.expect(2, 3, True, "the add button to keep the overview next to an empty workspace")
        self.window(BLUE)
        self.expect(2, 3, True, "a new window to keep the overview")
        self.compositor.click(*self.miniature(1, 3))
        self.expect(1, 3, True, "a click on a miniature to switch in the open overview")
        self.compositor.click(*self.miniature(0, 3))
        self.expect(0, 3, True, "a second switch in the same overview")
        self.compositor.click(*self.miniature(0, 3))
        self.expect(0, 3, what="a click on the current miniature to close the overview")
        self.toggle_overview()
        self.expect(0, 3, True)
        self.step(KEY_RIGHT)
        self.expect(1, 3, True, "keys to switch inside the overview")
        self.keys(KEY_ENTER)
        self.expect(1, 3, what="Enter to close the overview")
        self.toggle_overview()
        self.expect(1, 3, True)
        self.keys(KEY_ESC)
        self.expect(1, 3, what="Escape to close the overview")
        print("overview: ok")

    def set_accent(self, colour):
        settings = self.compositor.config.with_name("shell.toml")
        settings.write_text('schema_version = 1\n[appearance]\naccent = "#{:02x}{:02x}{:02x}"\n'.format(*colour))

    def outline(self, name, accent):
        """The box around everything in `accent` above the taskbar, which uses the accent too."""
        image = self.compositor.capture("Headless-1", f"{name}.png")
        return bounds(image.crop((0, 0, image.width, round(image.height - 44 * self.scale))), accent)

    def test_overview_look(self):
        for accent in ACCENTS:
            self.set_accent(accent)
            self.toggle_overview()
            self.expect(1, 3, True)
            self.compositor.wait_for(lambda: self.outline("accent", accent), f"outlines in {accent}", 3)
            self.keys(KEY_ESC)
            self.expect(1, 3)
        self.step(KEY_LEFT)
        self.expect(0, 3)
        self.toggle_maximized()
        self.begin()
        self.move(dy=-SLOP)
        self.move(dy=-OVERVIEW / 5)
        self.rest()
        capture = self.compositor.capture("Headless-1", "windows-in-front.png")
        # The card's title and the top of the strip are behind the window by now.
        middle = capture.crop((480, 300, 1440, 850))
        assert middle.getcolors(1) == [(middle.width * middle.height, RED)], "something covers the window"
        self.lift(cancelled=True)
        self.expect(0, 3)
        self.toggle_maximized()
        self.step(KEY_RIGHT)
        self.expect(1, 3)
        print("overview layers and accent: ok")

    def toggle_maximized(self):
        response = self.compositor.request({"type": "action", "action": "maximize", "window": None})
        assert response["error"] is None, response
        self.compositor.wait_for(lambda: not self.compositor.snapshot()["animating"], "the window to resize")

    def miniature(self, index, count):
        """The centre of a workspace's miniature in a strip that doesn't scroll."""
        height, y = self.strip()
        step = height * self.width / self.height + 16
        return self.width / 2 - (count * step + height) / 2 + index * step + (step - 16) / 2, y

    def workspace_of(self, colour):
        """The place of the window's workspace."""
        snapshot = self.compositor.snapshot()
        name = ",".join(map(str, colour))
        workspace = next(window["workspace"] for window in snapshot["windows"] if window["title"] == name)
        return snapshot["workspaces"].index(workspace)

    def card_window(self, name, colour):
        """The window of `colour` on its card, without the miniatures below."""
        image = self.compositor.capture("Headless-1", f"{name}.png")
        return bounds(image.crop((0, 0, image.width, round(self.height * 0.8 * self.scale))), colour)

    def test_cards(self):
        """Starts and ends on the second of three workspaces with one window each."""
        self.toggle_overview()
        self.compositor.wait_for(lambda: self.outline("cards", ACCENTS[-1]), "the overview")
        time.sleep(0.4)
        rest = self.card_window("cards-rest", GREEN)
        grip = ((rest[0] + rest[2]) / 2 / self.scale, (rest[1] + rest[3]) / 2 / self.scale)
        send = self.compositor.test_input

        def button(pressed):
            send({"type": "button", "code": BTN_LEFT, "pressed": pressed})

        def carry(to, steps=8):
            for step in range(1, steps + 1):
                send({"type": "motion", "x": grip[0] + (to[0] - grip[0]) * step / steps,
                      "y": grip[1] + (to[1] - grip[1]) * step / steps})
                time.sleep(0.01)
        send({"type": "motion", "x": grip[0], "y": grip[1]})
        button(True)
        time.sleep(0.3)
        pushed = self.card_window("cards-pushed", GREEN)
        shrunk = (pushed[2] - pushed[0]) / (rest[2] - rest[0])
        assert abs(shrunk - 0.96) < 0.01, f"the pressed card is {shrunk} of its size"
        carry((self.width * 0.8, self.height * 0.3))
        time.sleep(0.3)
        held = self.card_window("cards-held", GREEN)
        middle = ((held[0] + held[2]) / 2 / self.scale, (held[1] + held[3]) / 2 / self.scale)
        assert abs(middle[0] - self.width * 0.8) < 3 and abs(middle[1] - self.height * 0.3) < 3, middle
        assert held[2] - held[0] < (rest[2] - rest[0]) / 2, "the carried window didn't shrink"
        button(False)
        self.compositor.wait_for(lambda: self.card_window("cards-back", GREEN) == rest, "the card to fly back", 3)
        self.expect(1, 3, True, "a drop beside the strip to change nothing")

        button_at = self.add_button(3)
        send({"type": "motion", "x": grip[0], "y": grip[1]})
        button(True)
        carry(self.miniature(0, 3))
        button(False)
        # Its own workspace lost its last window, so the view goes on to the neighbour it joined.
        self.expect(0, 2, True, "a window carried to another workspace")
        assert self.workspace_of(GREEN) == self.workspace_of(RED) == 0
        time.sleep(0.4)
        rest = self.card_window("cards-joined", GREEN)
        assert self.card_window("cards-joined", RED) is not None, "both windows have cards"
        grip = ((rest[0] + rest[2]) / 2 / self.scale, (rest[1] + rest[3]) / 2 / self.scale)
        fingers = [(grip[0] + (self.add_button(2)[0] - grip[0]) * step / 8,
                    grip[1] + (button_at[1] - grip[1]) * step / 8) for step in range(9)]
        send({"type": "touch_down", "slot": 0, "x": fingers[0][0], "y": fingers[0][1]})
        for x, y in fingers[1:]:
            send({"type": "touch_motion", "slot": 0, "x": x, "y": y})
            time.sleep(0.01)
        send({"type": "touch_up", "slot": 0})
        send({"type": "touch_frame"})
        self.expect(0, 3, True, "a window carried to the add button by a finger")
        assert self.workspace_of(GREEN) == 2
        self.compositor.click(*self.miniature(2, 3))
        self.expect(2, 3, True, "the new workspace")
        time.sleep(0.4)
        rest = self.card_window("cards-alone", GREEN)
        grip = ((rest[0] + rest[2]) / 2 / self.scale, (rest[1] + rest[3]) / 2 / self.scale)
        send({"type": "motion", "x": grip[0], "y": grip[1]})
        button(True)
        carry(self.add_button(3))
        button(False)
        self.expect(2, 4, True, "a lone window of the last workspace carried to the add button")
        time.sleep(0.4)
        self.expect(2, 4, True, "the emptied workspace to stay")
        assert self.workspace_of(GREEN) == 3
        self.compositor.click(*self.miniature(0, 4))
        self.expect(0, 3, True, "the emptied workspace to disappear when left")
        self.keys(KEY_ESC)
        self.expect(0, 3)
        self.step(KEY_RIGHT)
        self.expect(1, 3)
        print("pushing and carrying cards: ok")

    def order(self):
        return self.compositor.snapshot()["workspaces"]

    def test_carried_workspaces(self):
        """Starts and ends on the second of three workspaces with one window each."""
        send = self.compositor.test_input
        self.toggle_overview()
        self.expect(1, 3, True)
        first, second, third = self.order()
        step = self.miniature(1, 3)[0] - self.miniature(0, 3)[0]
        above = (self.width / 2, self.height * 0.4)

        def grab(at, to, steps=8):
            send({"type": "motion", "x": at[0], "y": at[1]})
            send({"type": "button", "code": BTN_LEFT, "pressed": True})
            for part in range(1, steps + 1):
                send({"type": "motion", "x": at[0] + (to[0] - at[0]) * part / steps,
                      "y": at[1] + (to[1] - at[1]) * part / steps})
                time.sleep(0.01)

        def drop():
            send({"type": "button", "code": BTN_LEFT, "pressed": False})

        def add_button_pixels(name, count):
            time.sleep(0.4)
            (x, y), reach = self.add_button(count), self.strip()[0] / 2 - 2
            image = self.compositor.capture("Headless-1", f"{name}.png")
            return image.crop([round(edge * self.scale) for edge in (x - reach, y - reach, x + reach, y + reach)])

        def middle(name, colour):
            """The middle of the miniature window of `colour` along the strip."""
            top = round((self.height - self.strip()[0] - 38) * self.scale)
            image = self.compositor.capture("Headless-1", f"{name}.png")
            box = bounds(image.crop((0, top, image.width, image.height)), colour)
            return (box[0] + box[2]) / 2 / self.scale
        send({"type": "motion", "x": above[0], "y": 5})
        button = add_button_pixels("strip-rest", 3)
        colour = next(colour for colour in (RED, GREEN, BLUE) if self.workspace_of(colour) == 1)
        rest = middle("strip-rest", colour)
        beyond = (self.miniature(1, 3)[0] + 10, self.miniature(1, 3)[1])
        grab(self.miniature(0, 3), beyond)
        assert add_button_pixels("workspace-held", 3).tobytes() == button.tobytes(), "the add button moved"
        assert self.order() == [first, second, third], "nothing changes before the drop"
        drop()
        self.expect(0, 3, True, "a workspace carried past its neighbour")
        assert self.order() == [second, first, third]
        moved = rest - middle("strip-moved", colour)
        assert abs(moved - step) < 3, f"the neighbour moved by {moved} instead of {step}"

        grab(self.miniature(2, 3), above)
        self.keys(KEY_ESC)
        self.expect(0, 3, True, "Escape to put the workspace back and keep the overview")
        drop()
        grab(self.miniature(2, 3), above)
        drop()
        self.expect(0, 3, True, "a drop outside the strip to put the workspace back")
        assert self.order() == [second, first, third]

        send({"type": "motion", "x": above[0], "y": 5})
        button = add_button_pixels("strip-again", 3)
        grab(self.add_button(3), above)
        assert add_button_pixels("new-held", 3).tobytes() == button.tobytes(), "the add button left its place"
        drop()
        self.expect(0, 3, True, "a new workspace dropped outside the strip to go back")
        # Coming from the button, the others have already moved over by one place.
        between = (self.miniature(0, 3)[0] - step / 2, self.add_button(3)[1])
        grab(self.add_button(3), between)
        assert add_button_pixels("new-between", 3).tobytes() == button.tobytes(), "the add button made room"
        drop()
        self.expect(1, 4, True, "a new workspace dropped between two others")
        new = self.order()[1]
        assert self.order() == [second, new, first, third]
        grab(self.add_button(4), (self.miniature(1, 4)[0] - step / 2, between[1]))
        drop()
        self.expect(1, 4, True, "no second empty workspace beside the first")
        assert self.order()[1] == new
        self.compositor.click(*self.miniature(2, 4))
        self.expect(1, 3, True, "the empty workspace to disappear when left")
        assert self.order() == [second, first, third]

        start, end = self.miniature(0, 3), (self.miniature(1, 3)[0] + 10, self.miniature(1, 3)[1])
        send({"type": "touch_down", "slot": 0, "x": start[0], "y": start[1]})
        for part in range(1, 9):
            send({"type": "touch_motion", "slot": 0, "x": start[0] + (end[0] - start[0]) * part / 8, "y": start[1]})
            time.sleep(0.01)
        send({"type": "touch_up", "slot": 0})
        send({"type": "touch_frame"})
        self.expect(0, 3, True, "a workspace carried by a finger")
        assert self.order() == [first, second, third]
        self.compositor.click(*self.miniature(1, 3))
        self.expect(1, 3, True)
        self.keys(KEY_ESC)
        self.expect(1, 3)
        print("carrying workspaces: ok")

    def test_strip_scrolls(self):
        self.step(KEY_RIGHT)
        self.expect(2, 3)
        count = 3
        while self.add_button(count)[0] < self.width + self.strip()[0]:
            self.step(KEY_RIGHT)
            count += 1
            self.expect(count - 1, count)
            self.window(BLUE)
        for _ in range(count - 1):
            self.step(KEY_LEFT)
        self.expect(0, count, what="the first of many workspaces")
        self.toggle_overview()
        self.expect(0, count, True)
        _, y = self.strip()
        self.compositor.test_input({"type": "motion", "x": self.width / 2, "y": y})
        before = self.compositor.capture("Headless-1", "strip.png")
        for _ in range(60):
            self.compositor.test_input({"type": "wheel", "v120": 120})
        self.expect(0, count, True, "scrolling to stay in the overview")
        self.compositor.wait_for(
            lambda: self.compositor.capture("Headless-1", "strip-scrolled.png").tobytes() != before.tobytes(),
            "the strip to scroll")
        time.sleep(0.4)
        self.compositor.click(self.width - self.strip()[0] / 2 - 20, y)
        self.expect(count, count + 1, True, "the add button at the end of the strip")
        self.keys(KEY_ESC)
        self.expect(count, count + 1)
        for remaining in range(count, 1, -1):
            self.step(KEY_LEFT)
            self.expect(remaining - 1, remaining)
            self.close_focused()
        self.expect(0, 1, what="every emptied workspace to disappear")
        print("strip scrolling: ok")

    def run(self):
        compositor = self.compositor
        compositor.wait_for(lambda: len(compositor.shell_layers()) == 4, "the shell", 20)
        if self.scale != 1:
            identities = [output["identity"] for output in compositor.outputs()["outputs"]]
            Settings(compositor).confirm(
                [dict(rule(identities[0]), scale=self.scale), rule(identities[1], position=(round(self.width), 0))])
        compositor.test_input({"type": "motion", "x": self.width / 2, "y": self.height / 2})
        self.test_keys()
        self.test_swipe()
        self.test_overview_swipe()
        self.test_touchscreen()
        self.test_overview()
        self.test_overview_look()
        self.test_cards()
        self.test_carried_workspaces()
        self.test_strip_scrolls()


def main():
    parser = arguments.parser(__doc__)
    parser.add_argument("--scale", type=float, default=1.0, help="scale of the first output, such as 1.5")
    args = parser.parse_args()
    artifacts = arguments.artifacts(args, "floaters-workspaces-")
    test = Test(arguments.binaries(args), artifacts, args.scale)
    try:
        test.run()
    finally:
        test.compositor.close()
    logs.check(artifacts)
    print(f"PASS workspaces. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
