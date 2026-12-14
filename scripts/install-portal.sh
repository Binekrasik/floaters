#!/usr/bin/env bash
set -euo pipefail

# Installs Floaters' xdg-desktop-portal descriptor and routing config so
# xdg-desktop-portal routes Access and ScreenCast requests to floaters-warden.
#
# Environment overrides:
#   PREFIX   Installation prefix (default: /usr)
#   DESTDIR  Staging root for packaging/testing (default: empty)

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

PREFIX="${PREFIX:-/usr}"
DESTDIR="${DESTDIR:-}"

PORTAL_DIR="${DESTDIR}${PREFIX}/share/xdg-desktop-portal/portals"
CONF_DIR="${DESTDIR}${PREFIX}/share/xdg-desktop-portal"

PORTAL_SRC="${REPO_ROOT}/data/floaters.portal"
CONF_SRC="${REPO_ROOT}/data/floaters-portals.conf"

if [[ ! -f "$PORTAL_SRC" || ! -f "$CONF_SRC" ]]; then
    echo "error: portal data files not found under ${REPO_ROOT}/data" >&2
    exit 1
fi

install -Dm644 "$PORTAL_SRC" "${PORTAL_DIR}/floaters.portal"
install -Dm644 "$CONF_SRC" "${CONF_DIR}/floaters-portals.conf"

echo "Installed:"
echo "  ${PORTAL_DIR}/floaters.portal"
echo "  ${CONF_DIR}/floaters-portals.conf"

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
