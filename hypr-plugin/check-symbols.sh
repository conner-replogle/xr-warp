#!/bin/sh
# check-symbols.sh PLUGIN HYPRLAND: every undefined symbol of PLUGIN that isn't from libc, libstdc++
# or the like must be exported by HYPRLAND or a library HYPRLAND links. Prints the missing ones.
set -eu
plugin=${1:?usage: check-symbols.sh PLUGIN [HYPRLAND]}
hypr=${2:-$(command -v Hyprland || true)}
if [ -z "$hypr" ] || [ ! -x "$hypr" ]; then
    echo "check-symbols.sh: Hyprland binary not found" >&2
    exit 1
fi
defs=$(mktemp)
trap 'rm -f "$defs"' EXIT
{
    nm -D --defined-only "$hypr"
    ldd "$hypr" | awk '/=> \//{print $3}' | while read -r lib; do nm -D --defined-only "$lib" 2>/dev/null; done
} | awk '{print $3}' | sed 's/@.*//' | sort -u >"$defs"
missing=$(nm -D --undefined-only "$plugin" | awk '{print $2}' | sed 's/@.*//' | grep -v '^_ITM_\|^__gmon_start__' | sort -u | comm -23 - "$defs")
if [ -n "$missing" ]; then
    echo "$plugin needs what $hypr doesn't export (it would crash Hyprland when first called):"
    echo "$missing" | c++filt | sed 's/^/  /'
    exit 1
fi
echo "check: everything $plugin needs is in $hypr"
