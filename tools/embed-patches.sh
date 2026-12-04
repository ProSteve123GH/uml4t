#!/bin/sh
# Embed patches/guest/* into src/guest_files.inc as C++ raw string literals.
# Single source of truth: edit the files in patches/guest/, never the .inc.
set -eu
cd "$(dirname "$0")/.."

out=src/guest_files.inc.tmp
: >"$out"

emit() {
    var=$1
    file=$2
    delim=$3
    test -f "$file" || { echo "missing $file" >&2; exit 1; }
    if grep -qF ")$delim\"" "$file"; then
        echo "delimiter $delim occurs in $file" >&2
        exit 1
    fi
    printf 'static const char* %s = R"%s(' "$var" "$delim" >>"$out"
    cat "$file" >>"$out"
    printf ')%s";\n\n' "$delim" >>"$out"
}

emit INIT_SCRIPT     patches/guest/init     __UML4T_INIT__
emit POWEROFF_SCRIPT patches/guest/poweroff __UML4T_POFF__
emit REBOOT_SCRIPT   patches/guest/reboot   __UML4T_RBT__
emit BASHRC_SCRIPT   patches/guest/bashrc   __UML4T_RC__
emit NET_SCRIPT      patches/guest/u4t-net  __U4T_NET__
emit NET_UNIT        patches/guest/u4t-net.service       __U4T_NU__
emit DROPBEAR_UNIT   patches/guest/u4t-dropbear.service  __U4T_DB__
emit DOCKER_UNIT     patches/guest/u4t-docker.service    __U4T_DK__

mv "$out" src/guest_files.inc
echo "generated src/guest_files.inc"
