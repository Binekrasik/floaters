"""The shell's taskbar and menu geometry."""

# 40 px Start and Search slots 2 px from the left edge, and 40 px application slots centred on the
# bar.
START_X = 22
SEARCH_X = 62
# Transparent space around a menu's panel for its shadow, inside the menu's surface.
MENU_SHADOW = 24


def app_x(slot, count, width):
    """The centre of application button `slot` among `count` groups on a bar `width` wide."""
    return (width - 40 * count) // 2 + 40 * slot + 20
