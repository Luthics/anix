#!/bin/sh
# Install the Rust guest on a copy of the period 0.01 disk.
set -eu

if [ "$#" -lt 5 ] || [ "$#" -gt 6 ]; then
    echo 'Usage: stage.sh SOURCE_DISK NEW_DISK ANIX_AOUT AGENT PROMPT [TOOLS_JSON]' >&2
    exit 2
fi
source=$1
disk=$2
binary=$3
agent=$4
prompt=$5
tools=${6:-$(dirname "$0")/tools.json}
if [ -e "$disk" ] || [ -L "$disk" ]; then
    echo 'Destination disk already exists' >&2
    exit 2
fi
cp --reflink=auto -- "$source" "$disk"
root=$(mktemp -d)
trap 'rmdir "$root"' EXIT
sudo -n mount -o loop,rw,offset=63086592 "$disk" "$root"
trap 'sudo -n umount "$root" && rmdir "$root"' EXIT
sudo -n install -d "$root/etc"
sudo -n install -m 755 "$binary" "$root/bin/anix"
if [ -e "$root/bin/sh" ]; then sudo -n mv "$root/bin/sh" "$root/bin/sh.orig"; fi
sudo -n ln "$root/bin/anix" "$root/bin/sh"
if [ ! -e "$root/dev/anixser" ]; then sudo -n mknod -m 600 "$root/dev/anixser" c 4 1; fi
sudo -n install -m 644 "$agent" "$root/etc/anix.agent"
sudo -n install -m 644 "$prompt" "$root/etc/anix.ask"
sudo -n install -m 644 "$tools" "$root/etc/anix.tools"
printf '%s\n' /bin/sh.orig | sudo -n tee "$root/etc/anix-shell" >/dev/null
