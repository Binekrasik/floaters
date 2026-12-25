# Shell settings

`floaters-shell` reads `$XDG_CONFIG_HOME/floaters/shell.toml` (or `~/.config/floaters/shell.toml`). It writes changes atomically when you edit pins, tiles, or taskbar options, and reloads valid external edits live. Unreadable or invalid files are ignored while keeping the last valid settings.

For compositor-side blur tuning, see [configuration.md](configuration.md#layer-blur).

## Example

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
tiles = [
  { desktop_id = "firefox", size = "wide" },
  { desktop_id = "org.gnome.Calculator", size = "small" },
]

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

[network]
check_servers = ["1.1.1.1", "1.0.0.1", "8.8.8.8", "8.8.4.4", "9.9.9.9"]
check_interval = 30
check_timeout = 5

[experimental]
compact_taskbar = false
```

## Reference

| Key | Values | Meaning |
| --- | --- | --- |
| `schema_version` | `1` | Required. Other versions are rejected. |
| `taskbar.pins` | Up to 128 desktop-entry IDs | Pinned applications in order. |
| `taskbar.scope` | `output`, `all` | Show windows from this output or all outputs. Pins appear on every taskbar. |
| `tray.pins` | Up to 128 tray keys | Tray icons pinned to the taskbar beside the drawer chevron, in order. |
| `tray.order` | Up to 128 tray keys | Display order inside the tray drawer; unlisted icons follow in arrival order. |
| `start.groups` | Up to 32 groups, 128 tiles each | Named Start tile groups. Tile sizes: `small`, `medium`, `wide`. |
| `appearance.transparency` | `translucent`, `strong`, `opaque` | Panel material. `opaque` disables compositor blur for shell panels. |
| `appearance.high_contrast` | Boolean | Opaque fills and high-contrast outlines. |
| `appearance.reduced_motion` | Boolean | Removes popup transitions and snaps taskbar icon animations. |
| `appearance.large_targets` | Boolean | Taller controls and rows for touch input. |
| `appearance.text_percent` | `100`..`200` | Text scale. Above ~120%, the clock shows time only (date moves to tooltip and accessible name). |
| `appearance.accent` | `#rrggbb` | Accent color for active indicators and selection highlights, in the workspace overview and in dialogs too. |
| `appearance.language` | `auto` or locale tag (`cs`, `ar_EG`) | UI language and reading direction. Bundled: English, Czech, German, French, Arabic (RTL), Hebrew (RTL). `auto` follows `LC_MESSAGES`. |
| `clock.format` | `locale`, `twelve`, `twenty_four` | Hour cycle. `locale` follows `LC_TIME` (or the selected language's locale). |
| `clock.seconds` | Boolean | Show seconds and redraw every second. |
| `wallpaper.color` | `#rrggbb` | Solid background and fallback when `image` is missing. |
| `wallpaper.image` | Absolute path | Static PNG or JPEG wallpaper. |
| `wallpaper.fit` | `fill`, `fit` | Crop to cover the output (`fill`) or letterbox over `color` (`fit`). |
| `wallpaper.outputs.<connector>` | Same keys as `wallpaper` | Per-output wallpaper override by connector name (`DP-1`, `HDMI-A-1`). |
| `network.check_servers` | 1 to 32 IPv4 or IPv6 addresses | Servers the [network indicators](desktop.md#network-hotspot-and-bluetooth) ping to check for internet access, picked at random. Host names aren't accepted. Default: the five in the example. |
| `network.check_interval` | `5`..`86400` | Seconds from the end of one check to the next. Default `30`. |
| `network.check_timeout` | `1`..`60` | Seconds a check waits for an answer before it gives up. Default `5`. |
| `experimental.compact_taskbar` | Boolean | 32 px taskbar with 22 px icons and single-line locale date/time. Also toggled via the taskbar context menu. |

## Notes

- **Dialogs.** The compositor's prompts, the display confirmation card, `floaters-warden`'s dialogs and its screen sharing picker follow every `appearance` key but `language`.
- **Limits.** Files are capped at 256 KiB. Unknown keys reject the document.
- **Tray keys.** Uses the icon's `StatusNotifierItem` `Id`. Chromium/Electron icons (`chrome_status_icon_*`) and icons without an `Id` use their title instead.
- **Blur fallback.** `translucent` and `strong` materials fall back to opaque fills whenever blur is disabled or excluded on an output, and restore automatically once blur is available again.
- **Accessibility.** Control roles, names, selection, and actions are exported over AT-SPI on the session accessibility bus.
