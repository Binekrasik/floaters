#!/usr/bin/env python3
"""Check session cursor defaults with GTK, SDL and Xlib clients in headless Cage, and the size of
X11 cursors on a headless output scaled to 1.2."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile

from PIL import Image


THEME = "FloatersCursorDefaults"
OVERRIDE = "FloatersCursorOverride"
COLORS = {THEME: (33, 199, 227), OVERRIDE: (227, 67, 113)}
CUSTOM = (231, 193, 27)

CLIENT = r'''
import ctypes as C
from ctypes.util import find_library
import json
import os
from pathlib import Path
import struct
import sys
import time

mode, title = sys.argv[1:]
if mode == "report":
    Path(title).write_text(json.dumps({key: os.environ.get(key) for key in
        ["XCURSOR_THEME", "XCURSOR_SIZE", "XCURSOR_PATH", "DISPLAY", "WAYLAND_DISPLAY"]}))
    sys.exit()

def function(library, name, result, *arguments):
    call = getattr(library, name)
    call.restype = result
    call.argtypes = list(arguments)
    return call

if mode.startswith("xlib"):
    x = C.CDLL(find_library("X11"))
    xc = C.CDLL(find_library("Xcursor"))
    display = function(x, "XOpenDisplay", C.c_void_p, C.c_char_p)(None)
    assert display
    root = function(x, "XDefaultRootWindow", C.c_ulong, C.c_void_p)(display)
    window = function(x, "XCreateSimpleWindow", C.c_ulong, C.c_void_p, C.c_ulong,
        C.c_int, C.c_int, C.c_uint, C.c_uint, C.c_uint, C.c_ulong, C.c_ulong)(display, root, 0, 0, 440, 260, 0, 0, 0x24303d)
    function(x, "XStoreName", C.c_int, C.c_void_p, C.c_ulong, C.c_char_p)(display, window, title.encode())
    print(json.dumps({"theme": function(xc, "XcursorGetTheme", C.c_char_p, C.c_void_p)(display).decode(),
        "size": function(xc, "XcursorGetDefaultSize", C.c_int, C.c_void_p)(display)}), flush=True)
    if mode != "xlib-inherited":
        if mode == "xlib-font":
            cursor = function(x, "XCreateFontCursor", C.c_ulong, C.c_void_p, C.c_uint)(display, 68)
        else:
            cursor = function(xc, "XcursorLibraryLoadCursor", C.c_ulong, C.c_void_p, C.c_char_p)(display, b"left_ptr")
        assert cursor
        function(x, "XDefineCursor", C.c_int, C.c_void_p, C.c_ulong, C.c_ulong)(display, window, cursor)
    function(x, "XMapWindow", C.c_int, C.c_void_p, C.c_ulong)(display, window)
    function(x, "XFlush", C.c_int, C.c_void_p)(display)
    event = (C.c_long * 24)()
    while True:
        function(x, "XNextEvent", C.c_int, C.c_void_p, C.c_void_p)(display, C.byref(event))
elif mode == "sdl":
    sdl = C.CDLL(find_library("SDL2-2.0"))
    assert function(sdl, "SDL_Init", C.c_int, C.c_uint32)(0x20) == 0
    window = function(sdl, "SDL_CreateWindow", C.c_void_p, C.c_char_p, C.c_int, C.c_int,
        C.c_int, C.c_int, C.c_uint32)(title.encode(), 0x2fff0000, 0x2fff0000, 440, 260, 4)
    assert window
    renderer = function(sdl, "SDL_CreateRenderer", C.c_void_p, C.c_void_p, C.c_int, C.c_uint32)(window, -1, 1)
    assert renderer
    function(sdl, "SDL_SetRenderDrawColor", C.c_int, C.c_void_p, C.c_uint8, C.c_uint8, C.c_uint8, C.c_uint8)(renderer, 36, 48, 61, 255)
    assert function(sdl, "SDL_RenderClear", C.c_int, C.c_void_p)(renderer) == 0
    function(sdl, "SDL_RenderPresent", None, C.c_void_p)(renderer)
    cursor = function(sdl, "SDL_CreateSystemCursor", C.c_void_p, C.c_int)(0)
    assert cursor
    function(sdl, "SDL_SetCursor", None, C.c_void_p)(cursor)
    event = (C.c_uint64 * 7)()
    poll = function(sdl, "SDL_PollEvent", C.c_int, C.c_void_p)
    while True:
        while poll(C.byref(event)):
            if struct.unpack_from("=I", event)[0] == 0x100:
                sys.exit()
        time.sleep(0.01)
else:
    import gi
    gi.require_version("Gtk", "4.0" if mode == "gtk4" else "3.0")
    from gi.repository import Gtk
    Gtk.init()
    settings = Gtk.Settings.get_default()
    print(json.dumps({"theme": settings.get_property("gtk-cursor-theme-name"),
        "size": settings.get_property("gtk-cursor-theme-size")}), flush=True)
    if mode == "gtk4":
        app = Gtk.Application(application_id="org.floaters.CursorDefaults")
        app.register(None)
        window = Gtk.ApplicationWindow(application=app, title=title)
        window.set_default_size(440, 260)
        app.connect("activate", lambda *args: window.present())
        app.run([])
    else:
        from gi.repository import Gdk, GdkPixbuf
        window = Gtk.Window(title=title)
        window.set_default_size(440, 260)
        window.show_all()
        if mode == "custom":
            pixbuf = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, True, 8, 10, 10)
            pixbuf.fill(0xe7c11bff)
            cursor = Gdk.Cursor.new_from_pixbuf(Gdk.Display.get_default(), pixbuf, 2, 2)
        else:
            cursor = Gdk.Cursor.new_from_name(Gdk.Display.get_default(), "default")
        window.get_window().set_cursor(cursor)
        Gtk.main()
'''


def make_theme(home, name, color, images=((24, 8), (48, 16))):
    theme = home / ".local/share/icons" / name
    cursors = theme / "cursors"
    cursors.mkdir(parents=True)
    (theme / "index.theme").write_text(f"[Icon Theme]\nName={name}\nInherits=Adwaita\n")
    pixel = 0xff000000 | (color[0] << 16) | (color[1] << 8) | color[2]
    words, offset = [16, 0x10000, len(images)], 16 + 12 * len(images)
    for nominal, width in images:
        words += [0xfffd0002, nominal, offset]
        offset += 36 + width * width * 4
    for nominal, width in images:
        words += [36, 0xfffd0002, nominal, 1, width, width, 2, 2, 0] + [pixel] * (width * width)
    (cursors / "default").write_bytes(b"Xcur" + struct.pack(f"<{len(words)}I", *words))
    for alias in ["left_ptr", "arrow", "top_left_arrow"]:
        (cursors / alias).symlink_to("default")


def check_cursor(session, name, point, color, width):
    session.motion(*point)

    def presented():
        session.capture(name)
        with Image.open(session.artifacts / f"{name}.png").convert("RGB") as image:
            region = image.crop((point[0] - 24, point[1] - 24, point[0] + 48, point[1] + 48))
            pixels = region.load()
            points = [(x, y) for y in range(region.height) for x in range(region.width) if pixels[x, y] == color]
        if not points:
            return False
        bounds = (min(x for x, _ in points), min(y for _, y in points),
                  max(x for x, _ in points) + 1, max(y for _, y in points) + 1)
        return bounds == (22, 22, 22 + width, 22 + width) and len(points) == width * width

    session.wait_for(presented, name + " theme, size and hotspot")


def check_session(smoke, repository, artifacts, profile, override):
    artifacts.mkdir(parents=True)
    home, config = artifacts / "home", artifacts / "config"
    home.mkdir()
    config.mkdir()
    make_theme(home, THEME, COLORS[THEME])
    make_theme(home, OVERRIDE, COLORS[OVERRIDE])
    for version, theme, size in [("3", "Adwaita", 24), ("4", THEME, 48)]:
        gtk = config / f"gtk-{version}.0"
        gtk.mkdir()
        (gtk / "settings.ini").write_text(f"[Settings]\ngtk-cursor-theme-name={theme}\ngtk-cursor-theme-size={size}\n")
    selected, size = (OVERRIDE, 24) if override else (THEME, 48)
    client = artifacts / "client.py"
    client.write_text(CLIENT)
    applications = home / ".local/share/applications"
    applications.mkdir(parents=True)
    report = artifacts / "launch-env.json"
    (applications / "cursor-defaults.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=Cursor defaults probe\nKeywords=cursorprobe;\n"
        f'Exec=/usr/bin/python3 "{client}" report "{report}"\n')
    session = smoke.Session(repository, artifacts, private_bus=False)
    for variable in ["XCURSOR_THEME", "XCURSOR_SIZE", "XCURSOR_PATH", "XDG_DATA_HOME", "GTK_THEME"]:
        session.env.pop(variable, None)
    session.env.update(HOME=str(home), XDG_CONFIG_HOME=str(config), GSETTINGS_BACKEND="keyfile",
                       DBUS_SESSION_BUS_ADDRESS="unix:path=" + str(artifacts / "no-bus"))
    for key, value in [("cursor-theme", selected), ("cursor-size", str(size))]:
        subprocess.run(["gsettings", "set", "org.gnome.desktop.interface", key, value],
                       env=session.env, check=True, timeout=10)
    if override:
        session.env.update(XCURSOR_THEME=selected, XCURSOR_SIZE=str(size),
                           XCURSOR_PATH=f"{home}/.local/share/icons:/usr/share/icons:/usr/share/pixmaps")
    try:
        native = dict(WLR_BACKENDS="headless", WLR_RENDERER="vulkan", WLR_HEADLESS_OUTPUTS="1")
        nodes = sorted(Path("/dev/dri").glob("renderD*"))
        if nodes:
            native["WLR_RENDER_DRM_DEVICE"] = str(nodes[0])
        session.launch("compositor", ["cage", "--", str(repository / "target" / profile / "floaters"),
                       "--wayland", "--socket", "wayland-floaters-test", "--test-input", "--shell"], native)
        session.wait_for(lambda: session.snapshot(), "compositor IPC")
        log = artifacts / "compositor.log"
        match = session.wait_for(lambda: re.search(r"Xwayland ready.*?:(\d+)", log.read_text()), "Xwayland readiness")
        session.env["DISPLAY"] = ":" + match.group(1)
        check_cursor(session, "compositor", (100, 100), COLORS[selected], size // 3)
        bar = session.wait_for(lambda: session.layer("floaters-taskbar"), "taskbar")["geometry"]
        session.click(32, bar[1] + 22)
        session.wait_for(lambda: session.layer("floaters-launcher"), "launcher")
        for key in [46, 22, 19, 31, 24, 19, 25, 19, 24, 48, 18]:
            session.combination(key)
        session.combination(28)
        session.wait_for(report.exists, "launcher environment report")
        inherited = json.loads(report.read_text())
        assert inherited["XCURSOR_THEME"] == selected, inherited
        # X11 clients would take it over the size at the X11 scale in the X resources.
        assert inherited["XCURSOR_SIZE"] is None, inherited
        assert str(home / ".local/share/icons") in inherited["XCURSOR_PATH"].split(":"), inherited
        if override:
            assert inherited["XCURSOR_PATH"] == session.env["XCURSOR_PATH"], inherited
        assert inherited["DISPLAY"] == session.env["DISPLAY"], inherited
        session.env.pop("XCURSOR_SIZE", None)
        del inherited["XCURSOR_SIZE"]
        session.env.update(inherited)
        resources = subprocess.check_output(["xrdb", "-query"], env=session.env, text=True, timeout=10)
        (artifacts / "xresources.txt").write_text(resources)
        assert f"Xcursor.theme:\t{selected}" in resources, resources
        assert f"Xcursor.size:\t{size}" in resources, resources
        cases = [("gtk3", "wayland"), ("gtk3", "x11"), ("gtk4", "wayland"), ("gtk4", "x11"),
                 ("sdl", "wayland"), ("sdl", "x11"), ("xlib", "x11"), ("xlib-font", "x11"),
                 ("xlib-inherited", "x11"), ("custom", "wayland"), ("custom", "x11")]
        for mode, backend in cases:
            name = mode + "-" + backend
            # Xlib reads the X server's defaults without cursor theme or size environment variables.
            if mode.startswith("xlib"):
                command = ["env", "-u", "XCURSOR_THEME", "-u", "XCURSOR_SIZE", "/usr/bin/python3", str(client), mode, name]
            else:
                command = ["/usr/bin/python3", str(client), mode, name]
            process = session.launch(name, command, dict(GDK_BACKEND=backend, SDL_VIDEODRIVER=backend))
            window = session.wait_for(lambda: next((w for w in session.snapshot()["windows"] if w["title"] == name), None), name)
            x, y, width, height = window["geometry"]
            custom = mode == "custom"
            check_cursor(session, name, (x + width // 2, y + height // 2),
                         CUSTOM if custom else COLORS[selected], 10 if custom else size // 3)
            # GTK 4 Wayland can use cursor-shape-v1 while GtkSettings retains a different local preference.
            if mode == "gtk3" or mode.startswith("xlib") or (mode == "gtk4" and backend == "x11"):
                settings = json.loads((artifacts / f"{name}.log").read_text().splitlines()[0])
                assert settings == dict(theme=selected, size=size), (name, settings)
            process.terminate()
            process.wait(timeout=5)
            session.wait_for(lambda: not session.snapshot()["windows"], name + " disconnect")
    finally:
        session.close()
    for log in artifacts.glob("*.log"):
        content = log.read_text(errors="replace")
        assert not any(marker in content for marker in ["Validation Error", "VUID-", "panicked at", "publish X11 defaults"]), log


def check_scaled(repository, artifacts, profile):
    """On an output at 1.2, X11 clients draw the 29 pixel cursor, the size the compositor draws."""
    spec = importlib.util.spec_from_file_location("output_scale_smoke", repository / "tests/smoke/outputs/output_scale.py")
    scale_smoke = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(scale_smoke)
    smoke = scale_smoke.load("outputs/output_config")
    artifacts.mkdir(parents=True)
    theme_home = artifacts / "theme"
    make_theme(theme_home, THEME, COLORS[THEME], ((24, 8), (29, 13), (48, 16)))
    (artifacts / "client.py").write_text(CLIENT)
    os.environ.update(XCURSOR_THEME=THEME, XCURSOR_SIZE="24",
                      XCURSOR_PATH=f"{theme_home}/.local/share/icons:/usr/share/icons")
    compositor = smoke.Compositor(profile, artifacts, xwayland=True)
    try:
        log = artifacts / "floaters.log"
        compositor.env["DISPLAY"] = ":" + compositor.wait_for(
            lambda: re.search(r"Xwayland ready.*?:(\d+)", log.read_text(errors="replace")), "Xwayland ready").group(1)
        first, second = (output["identity"] for output in compositor.outputs()["outputs"])
        entry = smoke.rule(first)
        entry["scale"] = 1.2
        scale_smoke.apply_scale(compositor, smoke.Settings(compositor),
                                [entry, smoke.rule(second, position=(1600, 0))])
        # What the shell passes on to launched apps.
        del compositor.env["XCURSOR_SIZE"]
        compositor.env.update(GDK_BACKEND="x11", SDL_VIDEODRIVER="x11")

        def check(name, x, y):
            compositor.test_input({"type": "motion", "x": x, "y": y})
            path = artifacts / f"{name}.png"
            seen = []

            def drawn():
                subprocess.run(["grim", "-c", "-o", "Headless-1", str(path)], check=True, timeout=10,
                               env=dict(compositor.env, WAYLAND_DISPLAY="wl-smoke"))
                with Image.open(path).convert("RGB") as image:
                    region = image.crop((round(x * 1.2) - 24, round(y * 1.2) - 24,
                                         round(x * 1.2) + 48, round(y * 1.2) + 48))
                seen[:] = [sum(count for count, pixel in region.getcolors(72 * 72)
                                if all(abs(a - b) <= 1 for a, b in zip(pixel, COLORS[THEME])))]
                return seen[0] == 13 * 13

            try:
                compositor.wait_for(drawn, name)
            except TimeoutError as error:
                raise AssertionError(f"{name}: {seen[0]} cursor pixels, expected {13 * 13}") from error

        check("scaled-compositor", 100, 100)
        for mode in ["xlib", "xlib-font", "xlib-inherited", "gtk3", "gtk4", "sdl"]:
            name = "scaled-" + mode
            client = compositor.launch(["/usr/bin/python3", str(artifacts / "client.py"), mode, name])
            window = compositor.wait_for(
                lambda: next((w for w in compositor.snapshot()["windows"] if w["title"] == name), None), name)
            x, y, width, height = window["geometry"]
            check(name, x + width // 2, y + height // 2)
            client.terminate()
            client.wait(timeout=5)
            compositor.wait_for(lambda: not compositor.snapshot()["windows"], name + " disconnect")
    finally:
        compositor.close()
    content = log.read_text(errors="replace")
    assert not any(marker in content for marker in ["Validation Error", "VUID-", "panicked at", "publish X11 defaults"]), log


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--artifacts", type=Path)
    args = parser.parse_args()
    for tool in ["cage", "grim", "Xwayland", "xrdb", "gsettings", "/usr/bin/python3"]:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")
    repository = Path(__file__).resolve().parents[3]
    spec = importlib.util.spec_from_file_location("visual_smoke", repository / "tests/smoke/windows/visual.py")
    smoke = importlib.util.module_from_spec(spec)
    sys.dont_write_bytecode = True
    spec.loader.exec_module(smoke)
    artifacts = args.artifacts or Path(tempfile.mkdtemp(prefix="fcursors-"))
    for override in [False, True]:
        check_session(smoke, repository, artifacts / ("env" if override else "gtk"),
                      "release" if args.release else "debug", override)
    check_scaled(repository, artifacts / "scaled", "release" if args.release else "debug")
    print(f"PASS cursor defaults, search paths, X resources, GTK, SDL, Xlib and custom cursors. Artifacts: {artifacts}")


if __name__ == "__main__":
    main()
