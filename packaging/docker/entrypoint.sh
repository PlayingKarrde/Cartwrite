#!/bin/sh
# Runs the server as PUID:PGID (99:100 is nobody:users on Unraid) with the given umask, so the
# files it writes belong to the same user as the rest of the share.
set -e
umask "${UMASK:-002}"
if [ "$(id -u)" = "0" ]; then
    chown "${PUID}:${PGID}" "${CARTWRITE_CONFIG:-/config}" 2>/dev/null || true
    exec setpriv --reuid="${PUID}" --regid="${PGID}" --clear-groups /usr/local/bin/cartwrite-server "$@"
fi
exec /usr/local/bin/cartwrite-server "$@"
