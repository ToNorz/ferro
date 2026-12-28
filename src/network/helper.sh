# Embedded in Ferro. Invoked only by the Start/Stop helper buttons through the
# macOS authorization dialog. No paths, commands or plists come from VM files.
set -eu
export PATH=/usr/bin:/bin:/usr/sbin:/sbin LC_ALL=C
umask 077
action=$1
owner=$2
network=$3
case "$owner" in ''|*[!0-9]*) exit 2 ;; esac
case "$network" in
    shared) options='<string>--vmnet-mode=shared</string>' ;;
    bridged.*)
        interface=${network#bridged.}
        case "$interface" in ''|*[!a-zA-Z0-9]*) exit 2 ;; esac
        options="<string>--vmnet-mode=bridged</string><string>--vmnet-interface=$interface</string>"
        ;;
    *) exit 2 ;;
esac
label=local.ferro.vmnet.$owner.$network
socket=/private/var/run/$label.sock
job=system/$label

if [ "$action" = stop ]; then
    if launchctl print "$job" >/dev/null 2>&1; then
        launchctl bootout "$job"
    fi
    rm -f "$socket"
    exit 0
fi
[ "$action" = start ] || exit 2
if launchctl print "$job" >/dev/null 2>&1; then
    echo "This network helper is already loaded. Stop it before starting it again." >&2
    exit 1
fi

# Decode only into a fresh root-private directory. The app may be in a
# user-writable location, so never execute a binary directly from it.
stage=$(mktemp -d /private/var/run/ferro.XXXXXXXX)
loaded=no
cleanup() {
    if [ "$loaded" = yes ]; then
        launchctl bootout "$job" || true
        rm -f "$socket"
    fi
    rm -f "$stage/socket_vmnet" "$stage/job.plist" "$stage/log"
    rmdir "$stage"
}
trap cleanup EXIT
printf '%s' "$5" | base64 -D > "$stage/socket_vmnet"
printf '%s  %s\n' "$4" "$stage/socket_vmnet" | shasum -a 256 -c --status || {
    echo "The bundled network helper failed verification. Reinstall Ferro." >&2
    exit 1
}
chmod 700 "$stage/socket_vmnet"
codesign --verify --strict "$stage/socket_vmnet"
cat > "$stage/job.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
    <key>Label</key><string>$label</string>
    <key>ProgramArguments</key><array>
        <string>$stage/socket_vmnet</string>
        <string>--socket-group=wheel</string>
        $options
        <string>$socket</string>
    </array>
    <key>StandardErrorPath</key><string>$stage/log</string>
    <key>RunAtLoad</key><true/>
    <key>LaunchOnlyOnce</key><true/>
</dict></plist>
PLIST
launchctl bootstrap system "$stage/job.plist"
loaded=yes
# The socket is bound before vmnet finishes starting. Wait for the pinned
# helper's successful vmnet callback before giving the user access.
tries=0
while [ "$tries" -lt 100 ]; do
    if [ -S "$socket" ] && grep -q '^INFO | \* ' "$stage/log" 2>/dev/null; then
        chmod 600 "$socket"
        chown "$owner" "$socket"
        loaded=no
        exit 0
    fi
    if grep -q '^ERROR' "$stage/log" 2>/dev/null; then
        tail -n 2 "$stage/log" >&2
        exit 1
    fi
    sleep 0.1
    tries=$((tries + 1))
done
echo "Timed out starting the network helper. Check the selected network and try again." >&2
exit 1
