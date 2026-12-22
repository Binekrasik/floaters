"""Reading the programs' logs."""
import re

ERRORS = ("Validation Error", "VUID-", "panicked")


def read(path):
    """The log's text without colours."""
    return re.sub(r"\x1b\[[0-9;]*m", "", path.read_text(errors="replace"))


def check(path, *markers):
    """Fails when the log at `path`, or any log directly inside that directory, holds a Vulkan
    validation error, a panic or one of `markers`."""
    for log in sorted(path.glob("*.log")) if path.is_dir() else [path]:
        text = read(log)
        for marker in ERRORS + markers:
            assert marker not in text, f"{marker} in {log}"


def xwayland_display(path):
    """The display Xwayland serves according to the compositor's log, or None before it is ready."""
    match = re.search(r"Xwayland ready.*?:(\d+)", read(path))
    return match and f":{match.group(1)}"
