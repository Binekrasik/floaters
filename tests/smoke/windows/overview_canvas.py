#!/usr/bin/env python3
"""Check the plane with the overview's cards on headless Floaters.

Asserts that the cards are around the one used last; that the middle mouse button, two fingers on a
touchpad and a finger on a touchscreen drag the plane, which stays under them, holds still with them
and glides on when it is thrown; that the workspace strip gives way as far as the plane is dragged,
keeps its top in view and comes back; that the wheel and pinches on a touchpad and a touchscreen zoom around the pointer or the fingers, with cards as
sharp on the way as at rest; that
three fingers switch workspaces in the overview, also from a plane that is held; that a click and a tap
focus a window wherever the plane is; that the left button and a finger that rests on a card first carry
its window to a workspace, to a new one and to the other output, that it flies back from anywhere else,
and that this disturbs none of the gestures; and that dragging the plane moves no window. Positions are measured in captures.

It never touches the running desktop.
"""
from pathlib import Path
import sys
import time

from PIL import Image, ImageChops

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from harness import arguments, logs
from harness.headless import Compositor
from harness.keys import BTN_LEFT, BTN_MIDDLE, KEY_ESC, KEY_LEFT, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_RIGHT, KEY_TAB

sys.dont_write_bytecode = True
WIDTH, HEIGHT = 1920, 1080
FIRST, SECOND = "Headless-1", "Headless-2"
CARDS = (200, 40, 40), (40, 160, 80), (40, 80, 200), (200, 160, 40), (40, 180, 190)
NEIGHBOUR, ELSEWHERE = (180, 60, 200), (240, 120, 30)
# The top of the strip in view and tucked away, and how far a drag goes until it is.
STRIP, TUCKED, TUCK_DISTANCE = 894.6, 1058, 120
# One notch of the wheel.
NOTCH = 1.2
# A finger drags the plane once it can't be a tap any more, so the plane trails it by that much.
SLOP = 14
# Longer than a finger has to rest on a card to pick it up.
HOLD = 0.6

WINDOW = '''
import sys
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
colour = [int(part) / 255 for part in sys.argv[1].split(",")]
window = Gtk.Window(title=sys.argv[1])
window.set_default_size(960, 540)
area = Gtk.DrawingArea()
def draw(_, context):
    context.set_source_rgb(*colour)
    context.paint()
area.connect("draw", draw)
window.add(area)
window.connect("destroy", Gtk.main_quit)
window.show_all()
Gtk.main()
'''


def title(colour):
    return ",".join(map(str, colour))


def bounds(image, colour):
    """The box around the pixels of `colour`, or None when there are none."""
    difference = ImageChops.difference(image, Image.new("RGB", image.size, colour)).split()
    furthest = ImageChops.lighter(ImageChops.lighter(difference[0], difference[1]), difference[2])
    return furthest.point(lambda value: 255 if value < 6 else 0).getbbox()


def middle(box):
    return (box[0] + box[2]) / 2, (box[1] + box[3]) / 2


def close_to(measured, expected, tolerance=2.0):
    return all(abs(a - b) <= tolerance for a, b in zip(measured, expected, strict=True))


class Button:
    """The middle mouse button."""
    name, slop = "middle button", 0

    def __init__(self, compositor):
        self.send = compositor.test_input

    def begin(self, at):
        self.at = at
        self.send({"type": "motion", "x": at[0], "y": at[1]})
        self.send({"type": "button", "code": BTN_MIDDLE, "pressed": True})

    def move(self, dx, dy):
        self.at = self.at[0] + dx, self.at[1] + dy
        self.send({"type": "motion", "x": self.at[0], "y": self.at[1]})

    def end(self):
        self.send({"type": "button", "code": BTN_MIDDLE, "pressed": False})


class Touchpad:
    """Two fingers on a touchpad, which scroll content along with them."""
    name, slop = "touchpad", 0

    def __init__(self, compositor):
        self.send = compositor.test_input

    def begin(self, at):
        self.send({"type": "motion", "x": at[0], "y": at[1]})

    def move(self, dx, dy):
        self.send({"type": "touchpad_scroll", "dx": -dx, "dy": -dy})

    def end(self):
        self.send({"type": "touchpad_scroll", "dx": 0, "dy": 0})


class Finger:
    """One finger on a touchscreen."""
    name, slop = "finger", SLOP

    def __init__(self, compositor):
        self.send = compositor.test_input

    def touch(self, kind, **position):
        self.send({"type": kind, "slot": 0, **position})
        self.send({"type": "touch_frame"})

    def begin(self, at):
        self.at = at
        self.touch("touch_down", x=at[0], y=at[1])

    def move(self, dx, dy):
        self.at = self.at[0] + dx, self.at[1] + dy
        self.touch("touch_motion", x=self.at[0], y=self.at[1])

    def end(self):
        self.touch("touch_up")


class Test:
    def __init__(self, binaries, artifacts):
        self.artifacts = artifacts
        self.compositor = Compositor(binaries, artifacts, outputs=("1920x1080@60", "1280x1024@60"))
        self.send = self.compositor.test_input
        self.captures = 0

    def capture(self, output=FIRST):
        self.captures += 1
        return self.compositor.capture(output, f"{self.captures:03}.png")

    def card(self, colour):
        """Where the window of `colour` is on the plane, without the miniatures in the strip."""
        return bounds(self.capture().crop((0, 0, WIDTH, int(STRIP))), colour)

    def other_cards(self, window):
        """Everything above the strip but the card of `window`, which is only highlighted at rest."""
        image = self.capture().crop((0, 0, WIDTH, int(STRIP) - 2))
        left, top, right, bottom = window
        image.paste((0, 0, 0), (left - 40, top - 80, right + 40, bottom + 40))
        return image

    def strip_top(self):
        """The first row of the strip, measured beside the miniatures and the cards."""
        column = self.capture().crop((4, 700, 5, HEIGHT))
        background = column.getpixel((0, 0))
        return next((700 + y for y in range(column.height)
                     if max(abs(a - b) for a, b in zip(column.getpixel((0, y)), background)) > 3), HEIGHT)

    def keys(self, *codes):
        for pressed, order in ((True, codes), (False, codes[::-1])):
            for code in order:
                self.send({"type": "key", "code": code, "pressed": pressed})

    def settle(self, what):
        self.compositor.wait_for(lambda: not self.compositor.snapshot()["animating"], f"{what} to settle", 6)

    def expect(self, workspace, overview, what):
        def state():
            snapshot = self.compositor.snapshot()
            return snapshot["workspaces"].index(snapshot["workspace"]), snapshot["overview"]
        try:
            self.compositor.wait_for(lambda: state() == (workspace, overview), what, 5)
        except TimeoutError:
            raise AssertionError(f"{what}: {state()} instead of {(workspace, overview)}") from None
        self.settle(what)

    def toggle(self, overview, workspace=0):
        self.keys(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_TAB)
        self.expect(workspace, overview, "the overview")

    def reopen(self):
        """Every overview starts with the plane at its place."""
        self.toggle(False)
        self.toggle(True)

    def open_windows(self, colours):
        known = len(self.compositor.snapshot()["windows"])
        for colour in colours:
            self.compositor.launch(["python3", "-c", WINDOW, title(colour)])
        self.compositor.wait_for(
            lambda: len(self.compositor.snapshot()["windows"]) == known + len(colours), "the windows")
        self.settle("the windows")

    def focused(self):
        snapshot = self.compositor.snapshot()
        return next((window["title"] for window in snapshot["windows"] if window["id"] == snapshot["focused"]), None)

    def arrangement(self):
        """What dragging the plane must not change."""
        snapshot = self.compositor.snapshot()
        return snapshot["focused"], sorted(
            (window["id"], window["workspace"], str(window["geometry"])) for window in snapshot["windows"])

    def drag(self, mover, dx, dy, steps=10):
        for _ in range(steps):
            mover.move(dx / steps, dy / steps)
            time.sleep(0.008)

    def rest(self):
        """Longer than a movement's speed counts, so that only its place does."""
        time.sleep(0.12)

    def test_pan(self, mover):
        before = self.arrangement()
        elsewhere = self.capture(SECOND)
        home, strip = self.card(self.central), self.strip_top()
        assert abs(strip - STRIP) <= 2, f"the strip starts at {strip}"
        # A quarter of the way the strip has given way a bit, and only as far as the fingers moved.
        mover.begin(middle(home))
        self.drag(mover, TUCK_DISTANCE / 4 + mover.slop, 0, steps=4)
        self.rest()
        giving_way = self.strip_top()
        assert STRIP + 10 < giving_way < TUCKED - 40, f"{mover.name}: the strip is at {giving_way}"
        self.drag(mover, 120 - TUCK_DISTANCE / 4, -60)
        self.rest()
        held = self.card(self.central)
        short = home[0] + 120 + mover.slop - held[0], home[1] - 60 - held[1]
        assert -2 <= short[0] <= mover.slop + 2 and abs(short[1]) <= 2, f"{mover.name}: {short} short of its place"
        assert abs(held[2] - held[0] - (home[2] - home[0])) <= 1, "dragging changed the size"
        assert abs(self.strip_top() - TUCKED) <= 2, f"{mover.name}: the strip is at {self.strip_top()}"
        time.sleep(0.4)
        assert self.card(self.central) == held, f"{mover.name}: the plane moved while it was held"
        assert abs(self.strip_top() - TUCKED) <= 2, f"{mover.name}: the strip came back while the plane is held"
        assert bounds(self.capture(SECOND), self.central) is None, "a card spills onto the other output"
        assert not ImageChops.difference(self.capture(SECOND), elsewhere).point(
            lambda value: 255 if value > 1 else 0).getbbox(), "the other output changed"
        mover.end()
        self.expect(0, True, f"the plane let go by the {mover.name}")
        assert close_to(self.card(self.central), held), f"{mover.name}: the plane left its place"
        assert abs(self.strip_top() - strip) <= 1, f"{mover.name}: the strip didn't come back"

        # Thrown, it goes on in the same direction and comes to rest.
        mover.begin(middle(held))
        self.drag(mover, -60, 0, steps=8)
        mover.end()
        thrown = self.card(self.central)
        self.expect(0, True, f"the plane thrown by the {mover.name}")
        rested = self.card(self.central)
        assert held[0] - rested[0] > 60 + 60, f"{mover.name}: thrown from {held} over {thrown} to {rested}"
        assert abs(rested[1] - held[1]) <= 2, f"{mover.name}: thrown sideways from {held} to {rested}"
        assert self.arrangement() == before, f"the {mover.name} changed a window"
        self.reopen()
        assert close_to(self.card(self.central), home, 1), "the overview doesn't start at its place"
        print(f"dragging and throwing with the {mover.name}: ok")

    def test_limits(self):
        """However far it is dragged, the plane comes back to the cards."""
        mover = Button(self.compositor)
        for dx, dy in ((900, 0), (-900, 0), (0, 500), (0, -500)):
            for _ in range(3):
                mover.begin((WIDTH / 2 - dx / 2, 440 - dy / 2))
                self.drag(mover, dx, dy)
                mover.end()
            self.expect(0, True, "the plane to come back")
            image = self.capture().crop((0, 0, WIDTH, int(STRIP)))
            assert any(bounds(image, colour) for colour in CARDS), f"every card is lost beyond {(dx, dy)}"
        self.reopen()
        print("coming back to the cards: ok")

    def expect_zoomed(self, before, factor, moved, what):
        """The card grew by `factor`, and its middle moved by `moved`."""
        now = self.card(self.central)
        grown = (now[2] - now[0]) / (before[2] - before[0])
        assert abs(grown / factor - 1) < 0.02, f"{what}: {grown} instead of {factor} times the size"
        there = middle(before)[0] + moved[0], middle(before)[1] + moved[1]
        assert close_to(middle(now), there), f"{what}: around {middle(now)} instead of {there}"
        return now

    def test_wheel(self):
        home = self.card(self.central)
        at = middle(home)
        self.send({"type": "motion", "x": at[0], "y": at[1]})

        def turn(notches):
            for _ in range(abs(notches)):
                self.send({"type": "wheel", "v120": 120 if notches < 0 else -120})
                time.sleep(0.03)
            self.expect(0, True, "zooming with the wheel")
        self.send({"type": "wheel", "v120": -120})
        time.sleep(0.06)
        between = self.card(self.central)
        assert home[2] - home[0] < between[2] - between[0], "zooming doesn't start at once"
        self.expect(0, True, "one notch")
        self.expect_zoomed(home, NOTCH, (0, 0), "one notch")
        turn(-1)
        self.expect_zoomed(home, 1, (0, 0), "one notch back")
        assert abs(self.strip_top() - STRIP) <= 2, "zooming moved the strip"
        turn(-20)
        image = self.capture().crop((0, 0, WIDTH, int(STRIP)))
        seen = [bounds(image, colour) for colour in CARDS]
        assert all(seen), "zoomed out all the way, some cards are out of view"
        smallest = min((box[2] - box[0]) / (home[2] - home[0]) for box in seen)
        assert smallest > 0.5, f"zoomed out to {smallest}, further than there is anything to see"
        turn(40)
        # Nothing but the window under the pointer is left to see up close.
        close = self.capture()
        assert max(abs(a - b) for a, b in zip(close.getpixel((WIDTH // 2, 440)), self.central)) < 6
        self.reopen()
        print("zooming with the wheel: ok")

    def test_pinches(self):
        home = self.card(self.central)
        at = middle(home)
        self.send({"type": "motion", "x": at[0], "y": at[1]})
        self.send({"type": "pinch_begin"})
        scale, moved = 1, (0, 0)
        for step in range(1, 11):
            # The fingers take the plane along and zoom it around the pointer, which stays.
            factor, scale = (1 + 0.05 * step) / scale, 1 + 0.05 * step
            moved = moved[0] * factor + 3, moved[1] * factor - 2
            self.send({"type": "pinch_update", "dx": 3, "dy": -2, "scale": scale})
            time.sleep(0.008)
        self.rest()
        held = self.expect_zoomed(home, 1.5, moved, "a held pinch on the touchpad")
        time.sleep(0.3)
        assert self.card(self.central) == held, "the plane moved while the pinch was held"
        zooming = self.other_cards(held)
        self.send({"type": "pinch_end"})
        self.expect(0, True, "a pinch on the touchpad")
        self.expect_zoomed(home, 1.5, moved, "a pinch on the touchpad")
        # Stretched pictures would be blurred until the zoom rests.
        different = ImageChops.difference(zooming, self.other_cards(held)).convert("L")
        assert different.getextrema()[1] <= 8, f"cards look different while they zoom, by {different.getextrema()[1]}"
        self.reopen()

        def fingers(kind, apart=0.0, dx=0.0, dy=0.0):
            for slot, side in enumerate((-1, 1)):
                event = {"type": kind, "slot": slot}
                if kind != "touch_up":
                    event.update(x=at[0] + side * apart / 2 + dx, y=at[1] + dy)
                self.send(event)
            self.send({"type": "touch_frame"})
        fingers("touch_down", 200)
        for step in range(1, 11):
            fingers("touch_motion", 200 - 8 * step, 4 * step, -2 * step)
            time.sleep(0.008)
        self.rest()
        self.expect_zoomed(home, 0.6, (40, -20), "two fingers on the touchscreen")
        # The one that stays goes on dragging from where it is, without a jump.
        self.send({"type": "touch_up", "slot": 1})
        self.send({"type": "touch_motion", "slot": 0, "x": at[0] - 60 + 40, "y": at[1] - 20 + 25})
        self.send({"type": "touch_frame"})
        self.rest()
        self.expect_zoomed(home, 0.6, (40, 5), "the finger that stays")
        self.send({"type": "touch_up", "slot": 0})
        self.send({"type": "touch_frame"})
        self.expect(0, True, "a pinch on the touchscreen")
        self.reopen()
        print("pinching: ok")

    def test_swipes(self):
        """Three fingers switch workspaces, also where two of them drag the plane already."""
        def swipe(dx):
            self.send({"type": "swipe_begin", "fingers": 3})
            for _ in range(8):
                self.send({"type": "swipe_update", "dx": dx / 8, "dy": 0})
                time.sleep(0.008)
            self.rest()
            self.send({"type": "swipe_end", "cancelled": False})
        pad = Touchpad(self.compositor)
        pad.begin((WIDTH / 2, 440))
        self.drag(pad, 60, 0)
        swipe(-300)
        self.expect(1, True, "a swipe on the touchpad to switch in the overview")
        assert bounds(self.capture().crop((0, 0, WIDTH, int(STRIP))), NEIGHBOUR), "the neighbour's card isn't there"
        swipe(300)
        self.expect(0, True, "a swipe back")

        # The plane may already follow the first finger by the time the others touch.
        places = [(WIDTH * 0.8 + offset, 440) for offset in (-80, 0, 80)]

        def touch(kind, slots, dx=0.0):
            for slot in slots:
                event = {"type": kind, "slot": slot}
                if kind != "touch_up":
                    event.update(x=places[slot][0] + dx, y=places[slot][1])
                self.send(event)
            self.send({"type": "touch_frame"})
        touch("touch_down", [0])
        touch("touch_motion", [0], -30)
        touch("touch_down", [1])
        touch("touch_down", [2])
        for step in range(1, 11):
            touch("touch_motion", range(3), -30 - 0.06 * WIDTH * step)
            time.sleep(0.008)
        self.rest()
        touch("touch_up", range(3))
        self.expect(1, True, "a swipe on the touchscreen to switch in the overview")
        swipe(300)
        self.expect(0, True, "the way back")
        assert abs(self.strip_top() - STRIP) <= 2, "a swipe left the strip tucked away"
        self.reopen()
        print("three fingers in the overview: ok")

    def miniature(self, index, count):
        """The centre of a workspace's miniature, or of the add button after the last one."""
        height = HEIGHT * 0.13
        step = height * WIDTH / HEIGHT + 16
        start = WIDTH / 2 - (count * step + height) / 2
        y = HEIGHT - 7 - 24 - height / 2
        return start + index * step + ((height if index == count else step - 16) / 2), y

    def workspace_of(self, colour):
        """The place of the window's workspace, and the output it is on."""
        snapshot = self.compositor.snapshot()
        window = next(window for window in snapshot["windows"] if window["title"] == title(colour))
        return snapshot["workspaces"].index(window["workspace"]), window["output"]

    def card_centre(self, colour):
        return middle(self.card(colour))

    def carry(self, at, to, by_finger, steps=10):
        """Picks up what is at `at` and brings it to `to`, still held. Returns what lets go of it."""
        if by_finger:
            finger = Finger(self.compositor)
            finger.begin(at)
            time.sleep(HOLD)
            move, let_go = lambda x, y: finger.touch("touch_motion", x=x, y=y), finger.end
        else:
            self.send({"type": "motion", "x": at[0], "y": at[1]})
            self.send({"type": "button", "code": BTN_LEFT, "pressed": True})

            def move(x, y):
                self.send({"type": "motion", "x": x, "y": y})

            def let_go():
                self.send({"type": "button", "code": BTN_LEFT, "pressed": False})
        for step in range(1, steps + 1):
            move(*(start + (end - start) * step / steps for start, end in zip(at, to, strict=True)))
            time.sleep(0.008)
        return let_go

    def expect_at(self, colour, workspace, output, what):
        try:
            self.compositor.wait_for(lambda: self.workspace_of(colour) == (workspace, output), what, 3)
        except TimeoutError:
            raise AssertionError(f"{what}: {self.workspace_of(colour)}") from None

    def test_carrying(self, by_finger):
        """Leaves everything as it was."""
        how = "finger" if by_finger else "left button"
        home, before = self.card(self.central), self.arrangement()
        here = self.workspace_of(self.central)
        aside = (WIDTH * 0.25, HEIGHT * 0.7)
        let_go = self.carry(middle(home), aside, by_finger)
        time.sleep(0.4)
        held = self.card(self.central)
        assert close_to(middle(held), aside, 3), f"{how}: the window is at {middle(held)} instead of {aside}"
        assert held[2] - held[0] < (home[2] - home[0]) * 0.8, f"{how}: the carried window didn't shrink"
        others = [colour for colour in CARDS if colour != self.central]
        assert abs(self.strip_top() - STRIP) <= 2, f"{how}: the strip isn't there to drop the window on"
        # The wheel still zooms the plane beneath it.
        self.send({"type": "wheel", "v120": 120})
        time.sleep(0.4)
        assert close_to(middle(self.card(self.central)), aside, 3), f"{how}: zooming took the window along"
        let_go()
        self.expect(0, True, f"{how}: a window dropped beside the strip")
        assert self.arrangement() == before, f"{how}: a drop beside the strip changed something"
        assert all(self.card(colour) for colour in others)
        self.reopen()
        assert close_to(self.card(self.central), home, 1), f"{how}: the card didn't fly back"

        # To the other workspace and back.
        let_go = self.carry(middle(home), self.miniature(1, 2), by_finger)
        # In front of the strip, which would blur it.
        time.sleep(0.3)
        x, y = self.miniature(1, 2)
        # Beside the pointer.
        pixel = self.capture().getpixel((round(x) + 45, round(y)))
        assert max(abs(a - b) for a, b in zip(pixel, self.central)) < 6, f"{how}: the strip covers the window"
        let_go()
        self.expect(0, True, f"{how}: a window dropped on a workspace")
        self.expect_at(self.central, 1, here[1], f"{how}: the window to move")
        self.compositor.click(*self.miniature(1, 2))
        self.expect(1, True, "the other workspace")
        let_go = self.carry(self.card_centre(self.central), self.miniature(0, 2), by_finger)
        let_go()
        self.expect(1, True, f"{how}: a window dropped on the first workspace")
        self.expect_at(self.central, 0, here[1], f"{how}: the window to come back")
        self.compositor.click(*self.miniature(0, 2))
        self.expect(0, True, "the first workspace")
        self.reopen()

        # To a new one, which goes away with its last window.
        self.carry(self.card_centre(self.central), self.miniature(2, 2), by_finger)()
        self.expect(0, True, f"{how}: a window dropped on the add button")
        self.expect_at(self.central, 2, here[1], f"{how}: a new workspace")
        self.compositor.click(*self.miniature(2, 3))
        self.expect(2, True, "the new workspace")
        self.carry(self.card_centre(self.central), self.miniature(0, 3), by_finger)()
        self.expect_at(self.central, 0, here[1], f"{how}: the window to come back from the new workspace")
        self.compositor.wait_for(lambda: len(self.compositor.snapshot()["workspaces"]) == 2, "the empty one to go")
        self.settle("the workspaces")
        if self.workspace():
            self.compositor.click(*self.miniature(0, 2))
        self.expect(0, True, "the first workspace")
        self.reopen()
        print(f"carrying windows with the {how}: ok")

    def workspace(self):
        snapshot = self.compositor.snapshot()
        return snapshot["workspaces"].index(snapshot["workspace"])

    def test_other_output(self):
        """A window dropped on the strip of the other output moves there, and is drawn on the way."""
        height = 1024 * 0.13
        step = height * 1280 / 1024 + 16
        start = WIDTH + 640 - (2 * step + height) / 2
        there = start + (step - 16) / 2, 1024 - 7 - 24 - height / 2
        here = self.workspace_of(self.central)
        let_go = self.carry(self.card_centre(self.central), there, False)
        time.sleep(0.4)
        seen = bounds(self.capture(SECOND), self.central)
        assert seen and close_to(middle(seen), (there[0] - WIDTH, there[1]), 12), f"on the other output at {seen}"
        let_go()
        self.expect(0, True, "a window dropped on the other output")
        self.compositor.wait_for(lambda: self.workspace_of(self.central)[1] != here[1], "the window to move over", 3)
        assert self.workspace_of(self.central)[0] == 0
        card = bounds(self.capture(SECOND).crop((0, 0, 1280, 830)), self.central)
        at = middle(card)
        self.carry((at[0] + WIDTH, at[1]), self.miniature(0, 2), False)()
        self.expect_at(self.central, *here, "the window to come back from the other output")
        self.settle("the cards")
        self.reopen()
        print("carrying a window to the other output: ok")

    def test_no_collisions(self):
        """What picks a card up and what doesn't."""
        before, home = self.arrangement(), self.card(self.central)
        start = middle(home)
        # A finger that moves at once drags the plane, however long it stays afterwards.
        finger = Finger(self.compositor)
        finger.begin(start)
        self.drag(finger, 60, 30)
        time.sleep(HOLD)
        now = self.card(self.central)
        assert abs(now[2] - now[0] - (home[2] - home[0])) <= 1, "a finger that drags the plane picked up a card"
        assert now[0] - home[0] > 30, "the finger didn't drag the plane"
        finger.end()
        self.reopen()
        # A finger that rests and lifts chooses nothing, and the card goes back.
        finger.begin(start)
        time.sleep(HOLD)
        finger.end()
        self.expect(0, True, "a finger that rested on a card")
        assert close_to(self.card(self.central), home, 1) and self.arrangement() == before
        # Two fingers that rest on a card still zoom.
        for slot, side in enumerate((-1, 1)):
            self.send({"type": "touch_down", "slot": slot, "x": start[0] + side * 60, "y": start[1]})
        time.sleep(HOLD)
        for step in range(1, 9):
            for slot, side in enumerate((-1, 1)):
                self.send({"type": "touch_motion", "slot": slot, "x": start[0] + side * (60 + 3 * step), "y": start[1]})
            time.sleep(0.008)
        self.rest()
        self.expect_zoomed(home, 84 / 60, (0, 0), "two fingers that rested")
        for slot in range(2):
            self.send({"type": "touch_up", "slot": slot})
        self.expect(0, True, "a pinch")
        self.reopen()
        # Two more fingers turn a carried card into a swipe, which lets it fly back.
        finger.begin((start[0], start[1]))
        time.sleep(HOLD)
        for slot, offset in ((1, 80), (2, 160)):
            self.send({"type": "touch_down", "slot": slot, "x": start[0] + offset, "y": start[1]})
        for step in range(1, 11):
            for slot in range(3):
                self.send({"type": "touch_motion", "slot": slot, "x": start[0] + 80 * slot - 60 * step, "y": start[1]})
            time.sleep(0.008)
        for slot in range(3):
            self.send({"type": "touch_up", "slot": slot})
        self.send({"type": "touch_frame"})
        self.expect(1, True, "a swipe with a card in hand")
        assert self.arrangement()[1] == before[1], "the swipe took a window along"
        self.compositor.click(*self.miniature(0, 2))
        self.expect(0, True, "the first workspace")
        # Escape puts a carried card back and leaves the overview open.
        let_go = self.carry(self.card_centre(self.central), (300, 600), False)
        self.keys(KEY_ESC)
        self.expect(0, True, "Escape with a card in hand")
        let_go()
        self.expect(0, True, "letting go after Escape")
        assert self.arrangement()[1] == before[1]
        # The middle button never picks up anything.
        button = Button(self.compositor)
        button.begin(start)
        button.end()
        self.expect(0, True, "a click with the middle button")
        self.reopen()
        print("carrying beside the other gestures: ok")

    def test_activation(self):
        """A click and a tap focus the window under them after the plane moved and grew."""
        def tap(at):
            finger = Finger(self.compositor)
            finger.begin(at)
            finger.end()
        for colour, activate in ((CARDS[0], self.compositor.click), (CARDS[-1], lambda *at: tap(at))) * 2:
            button = Button(self.compositor)
            button.begin((WIDTH / 2, 440))
            self.drag(button, 150, 40)
            self.rest()
            button.end()
            self.send({"type": "wheel", "v120": 120})
            self.expect(0, True, "a plane moved and zoomed")
            activate(*middle(self.card(colour)))
            self.expect(0, False, "a window chosen on the plane")
            assert self.focused() == title(colour), f"{self.focused()} has the focus instead of {title(colour)}"
            self.toggle(True)
        # Closing in the middle of a drag lets go of the plane.
        home = self.card(self.central)
        button = Button(self.compositor)
        button.begin(middle(home))
        self.drag(button, 90, 0)
        self.keys(KEY_ESC)
        self.expect(0, False, "Escape in the middle of a drag")
        button.move(50, 0)
        button.end()
        self.toggle(True)
        assert close_to(self.card(self.central), home, 1), "the plane is still held"
        self.toggle(False)
        print("choosing windows: ok")

    def run(self):
        self.open_windows([ELSEWHERE])
        x, y, width, _ = next(window["geometry"] for window in self.compositor.snapshot()["windows"])
        first = self.workspace_of(ELSEWHERE)[1]
        self.compositor.drag((x + width / 2, y + 100), (WIDTH + 640, 500))
        self.settle("the window on the other output")
        assert self.workspace_of(ELSEWHERE)[1] != first, "the window didn't move to the other output"
        self.send({"type": "motion", "x": WIDTH / 2, "y": 440})
        self.keys(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_RIGHT)
        self.expect(1, False, "a second workspace")
        self.open_windows([NEIGHBOUR])
        self.keys(KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_LEFT)
        self.expect(0, False, "the first workspace")
        self.open_windows(CARDS)
        self.toggle(True)
        image = self.capture().crop((0, 0, WIDTH, int(STRIP)))
        cards = {colour: bounds(image, colour) for colour in CARDS}
        assert all(cards.values()), f"some cards are missing: {cards}"
        # The one used last is in the middle of the others, which are all around it.
        self.central = CARDS[[title(colour) for colour in CARDS].index(self.focused())]
        centre = middle(cards[self.central])
        others = [middle(cards[colour]) for colour in CARDS if colour != self.central]
        for axis in (0, 1):
            assert min(at[axis] for at in others) < centre[axis] < max(at[axis] for at in others), cards
        for mover in (Button, Touchpad, Finger):
            self.test_pan(mover(self.compositor))
        self.test_limits()
        self.test_wheel()
        self.test_pinches()
        self.test_swipes()
        self.test_carrying(by_finger=False)
        self.test_carrying(by_finger=True)
        self.test_other_output()
        self.test_no_collisions()
        self.test_activation()


def main():
    args = arguments.parser(__doc__).parse_args()
    artifacts = arguments.artifacts(args, "floaters-overview-canvas-")
    test = Test(arguments.binaries(args), artifacts)
    try:
        test.run()
    finally:
        test.compositor.close()
    logs.check(artifacts)
    print(f"PASS overview canvas. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
