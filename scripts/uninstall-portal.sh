#!/usr/bin/env bash
set -euo pipefail

# Removes Floaters' xdg-desktop-portal descriptor and routing config.
#
# Environment overrides:
#   PREFIX   Installation prefix (default: /usr)
#   DESTDIR  Staging root for packaging/testing (default: empty)

PREFIX="${PREFIX:-/usr}"
DESTDIR="${DESTDIR:-}"

PORTAL_FILE="${DESTDIR}${PREFIX}/share/xdg-desktop-portal/portals/floaters.portal"
CONF_FILE="${DESTDIR}${PREFIX}/share/xdg-desktop-portal/floaters-portals.conf"

removed=0
for path in "$PORTAL_FILE" "$CONF_FILE"; do
    if [[ -e "$path" || -L "$path" ]]; then
        rm -f "$path"
        echo "Removed: $path"
        removed=1
    fi
done

if [[ "$removed" -eq 0 ]]; then
    echo "Nothing to remove (portal files not present)."
fi

if [[ -z "$DESTDIR" ]]; then
    if [[ -n "${SUDO_USER:-}" && "$SUDO_USER" != "root" ]]; then
        uid="$(id -u "$SUDO_USER")"
        if [[ -S "/run/user/${uid}/bus" ]]; then
            sudo -u "$SUDO_USER" \
                XDG_RUNTIME_DIR="/run/user/${uid}" \
                DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/${uid}/bus" \
                systemctl --user try-restart xdg-desktop-portal.service || true
        else
            echo "Note: run 'systemctl --user try-restart xdg-desktop-portal.service' inside your desktop session."
        fi
    elif command -v systemctl >/dev/null 2>&1 && [[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" || -S "/run/user/$(id -u)/bus" ]]; then
        systemctl --user try-restart xdg-desktop-portal.service || true
    fi
fi
