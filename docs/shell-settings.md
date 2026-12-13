# Shell settings

`floaters-shell` stores its settings in `$XDG_CONFIG_HOME/floaters/shell.toml`, or `~/.config/floaters/shell.toml` when `XDG_CONFIG_HOME` is unset. The shell writes this file atomically when you change pins or tiles, and picks up valid outside edits while it runs. A file that cannot be read or fails validation is ignored, and the last valid settings stay in effect. Compositor blur tuning lives in the [compositor configuration](configuration-usage.md).

```toml
schema_version = 1

[taskbar]
pins = ["org.gnome.Calculator", "firefox"]
scope = "output"

[tray]
pins = ["steam", "Discord"]
order = ["nm-applet"]

[[start.groups]]
name = "Tools"
tiles = [{ desktop_id = "firefox", size = "wide" }, { desktop_id = "org.gnome.Calculator", size = "small" }]

[appearance]
transparency = "translucent"
high_contrast = false
reduced_motion = false
large_targets = false
text_percent = 100
accent = "#e1a042"
language = "auto"

[clock]
format = "locale"
seconds = false

[wallpaper]
color = "#101820"
image = "/home/me/wallpaper.png"
fit = "fill"

[wallpaper.outputs.DP-1]
color = "#203040"

[experimental]
compact_taskbar = false
```

| Key | Values | Meaning |
| --- | --- | --- |
| `schema_version` | `1` | Required. Other versions are rejected. |
| `taskbar.pins` | Desktop-entry IDs, at most 128 | Pinned applications in order. |
| `taskbar.scope` | `output`, `all` | Show windows from this output or all outputs. Pins appear on every taskbar. |
| `tray.pins` | Tray keys, at most 128 | Tray icons shown on the taskbar beside the drawer's chevron, in order. The shell sets it when you pin, unpin or drag icons. |
| `tray.order` | Tray keys, at most 128 | The order of icons in the tray drawer. Icons not listed follow in the order they appeared. |
| `start.groups` | At most 32 groups of at most 128 tiles | Named tile groups. Tile sizes are `small`, `medium` and `wide`. |
| `appearance.transparency` | `translucent`, `strong`, `opaque` | Panel material. `opaque` also turns off compositor blur for shell panels. |
| `appearance.high_contrast` | Boolean | Opaque fills and clear outlines. |
| `appearance.reduced_motion` | Boolean | Popups appear and disappear immediately, and taskbar icon animations snap. |
| `appearance.large_targets` | Boolean | Taller controls and rows for touch. |
| `appearance.text_percent` | 100 to 200 | Text scale. Controls and rows grow to fit. Above about 120% the clock shows only the time, with the date in its tooltip and accessible name. |
| `appearance.accent` | `#rrggbb` | Active indicators and selected emphasis. |
| `appearance.language` | `auto` or a tag such as `cs`, `ar_EG` | Shell language and reading direction. `auto` follows `LC_MESSAGES`, and dates follow `LC_TIME`. Bundled translations are English, Czech, German, French, Arabic and Hebrew; other languages show English. Arabic and Hebrew mirror the taskbar, Start and menus. |
| `clock.format` | `locale`, `twelve`, `twenty_four` | Hour cycle. `locale` follows `LC_TIME` in automatic language mode, or the selected language's locale. |
| `clock.seconds` | Boolean | Show seconds and update every second. |
| `wallpaper.color` | `#rrggbb` | Solid background, and the fallback when an image is missing. |
| `wallpaper.image` | Absolute path | Static PNG or JPEG image. |
| `wallpaper.fit` | `fill`, `fit` | Cover the output, cropping, or fit inside it over the solid color. |
| `wallpaper.outputs.<connector>` | Same keys as `wallpaper` | Per-output override, by connector name. |
| `experimental.compact_taskbar` | Boolean | Shortens the taskbar to 32 px with 22 px icons and a single-line locale date and time (`date, time`). The **Compact taskbar** switch in the taskbar's right-click menu sets it. |

A tray key is the icon's `StatusNotifierItem` `Id`. Chromium and Electron applications number their icons (`chrome_status_icon_1`), so those, and icons without an `Id`, use their title instead.

Files are limited to 256 KiB. Unknown keys are rejected. Translucent and strong materials use an opaque fallback while blur is unavailable on a panel's output or namespace. A configuration reload or load recovery restores the chosen material.

The accessibility bridge publishes control names, roles, selection and actions through AT-SPI. It uses the session's accessibility bus. The automated accessibility smoke checks libatspi tree inspection and actions; pronunciation and navigation in a particular screen reader need testing with that screen reader.
