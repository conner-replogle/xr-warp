#!/bin/sh
# Runtime EDID override for the XREAL glasses' connector, so Hyprland offers them for DRM lease
# (xr-warp then drives them through KMS) instead of using them as a monitor.
#
#   edid-override.sh apply [EDID.bin]   load the non-desktop (HMD) EDID, then replug   (root)
#   edid-override.sh reset              drop the override, then replug (a monitor again) (root)
#   edid-override.sh replug             simulate unplug + plug of the connector           (root)
#   edid-override.sh status             connector, override, non-desktop state
#
# Make the EDID first, as yourself: xr-warp edid-patch   (writes edid/xreal-1s-hmd.bin)
#
# Env: CONNECTOR (e.g. DP-2) and CARD (e.g. card1); found from the glasses' EDID in sysfs if unset.
# The override lives in the kernel until reset, reboot or module reload; nothing is written outside
# this repo.
#
# Why the replug: Hyprland (aquamarine) checks non-desktop only when a connector connects, so a
# re-probe alone isn't enough. trigger_hotplug (amdgpu): 0 = simulate unplug, 1 = plug.
set -eu

HERE=$(cd "$(dirname "$0")/.." && pwd)
EDID=${2:-$HERE/edid/xreal-1s-hmd.bin}

# The glasses: the connected connector whose EDID names XREAL (an applied override still does).
if [ -z "${CONNECTOR:-}" ] || [ -z "${CARD:-}" ]; then
    for e in /sys/class/drm/card*-*/edid; do
        d=$(dirname "$e")
        [ "$(cat "$d/status" 2>/dev/null)" = connected ] || continue
        if grep -aq XREAL "$e" 2>/dev/null; then
            n=$(basename "$d")
            CARD=${CARD:-${n%%-*}}
            CONNECTOR=${CONNECTOR:-${n#*-}}
            break
        fi
    done
fi
[ -n "${CONNECTOR:-}" ] && [ -n "${CARD:-}" ] || {
    echo "no connected XREAL glasses found in /sys/class/drm; set CONNECTOR=DP-n CARD=cardN" >&2
    exit 1
}
CONN=$CONNECTOR
MINOR=${CARD#card}

debugfs_dir() {
    for d in /sys/kernel/debug/dri/"$MINOR" /sys/kernel/debug/dri/*; do
        if [ -e "$d/$CONN/edid_override" ]; then echo "$d/$CONN"; return; fi
    done
    echo "no debugfs edid_override for $CONN (debugfs mounted? running as root?)" >&2
    exit 1
}

replug() {
    if [ -e "$dbg/trigger_hotplug" ]; then
        echo 0 > "$dbg/trigger_hotplug"
        sleep 1
        echo 1 > "$dbg/trigger_hotplug"
    else
        echo "no trigger_hotplug for $CONN: unplug and replug the glasses yourself" >&2
    fi
}

case "${1:-}" in
apply)
    dbg=$(debugfs_dir)
    [ -r "$EDID" ] || { echo "missing $EDID (make it as yourself first: xr-warp edid-patch)" >&2; exit 1; }
    cat "$EDID" > "$dbg/edid_override"
    replug
    echo "override applied to $CONN from $EDID"
    ;;
reset)
    dbg=$(debugfs_dir)
    # No trailing newline: "reset\n" is EINVAL.
    printf '%s' reset > "$dbg/edid_override"
    replug
    echo "override removed from $CONN"
    ;;
replug)
    dbg=$(debugfs_dir)
    replug
    echo "replugged $CONN"
    ;;
status)
    ;;
*)
    echo "usage: $0 apply [EDID.bin] | reset | replug | status" >&2
    exit 2
    ;;
esac

[ "${1:-}" = status ] || sleep 2
sysfs=/sys/class/drm/$CARD-$CONN
size=$(wc -c < "$sysfs/edid" 2>/dev/null || echo 0)
if [ "$size" -gt 256 ]; then marked="marked as a headset (override active)"; else marked="a plain monitor EDID"; fi
echo "$CARD-$CONN: $(cat "$sysfs/status"), EDID $size bytes: $marked"
if command -v modetest > /dev/null 2>&1; then
    drv=$(basename "$(readlink -f "/sys/class/drm/$CARD/device/driver" 2>/dev/null)" 2>/dev/null || true)
    modetest ${drv:+-M "$drv"} -c 2> /dev/null | awk -v c="$CONN" '
        $4 == c { hit = 1 } hit && /non-desktop:/ { getline; getline; getline; print "non-desktop" $0; exit }'
fi
echo "As yourself: xr-warp lease-offers   (shows whether Hyprland offers the glasses for lease)"
echo
echo "Note: to keep it across reboots (not done here), install the EDID as firmware and add a kernel"
echo "parameter: cp $EDID /usr/lib/firmware/edid/xreal-1s-hmd.bin, then"
echo "drm.edid_firmware=$CONN:edid/xreal-1s-hmd.bin (and add the file to the initramfs if amdgpu loads"
echo "early). The connector name can change between ports."
