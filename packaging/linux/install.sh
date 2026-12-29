#!/bin/sh
# Keep the closing brace last. A partial download piped to sh must do nothing.
{
set -eu
export LC_ALL=C
base=https://github.com/krsticlazar/KLeaner/releases/latest/download
key='RWQ/bVJ5HI7oe6XkZR2U4UUv1tknoyayc5GSJPnbisxI0O+IyLmfXMFT'

fail() {
    echo "KLeaner: $*" >&2
    exit 1
}

case ${HOME-} in /*) ;; *) fail 'Set HOME to an absolute path.' ;; esac
prefix=$HOME/.local
program=$prefix/bin/kleaner
desktop=$prefix/share/applications/kleaner.desktop
icon=$prefix/share/icons/hicolor/256x256/apps/kleaner.png
marker='# Installed by KLeaner install.sh'

managed=false
if [ -f "$desktop" ] && [ ! -L "$desktop" ] && grep -Fxq "$marker" "$desktop"; then
    managed=true
fi
case "$#:${1-}" in
    1:--uninstall)
        if "$managed"; then
            # Match clean_staging in src/update/linux.rs, including the 12-byte suffix.
            if [ -d "${program%/*}" ]; then
                find "${program%/*}/" -maxdepth 1 -regextype posix-extended -type f \
                    -regex '.*/kleaner\.update-new-[A-Za-z0-9]{12}' -delete
            fi
            rm -f -- "$program.update-old" "$program" "$icon" "$desktop"
            echo 'KLeaner removed.'
        else
            echo 'No installer-managed KLeaner found.'
        fi
        exit 0 ;;
    0:) ;;
    *) fail 'Usage: install.sh [--uninstall]' ;;
esac

[ "$(uname -s)" = Linux ] && [ "$(uname -m)" = x86_64 ] &&
    [ "$(getconf LONG_BIT)" = 64 ] &&
    getconf GNU_LIBC_VERSION | awk '
        $1 == "glibc" && $2 ~ /^[0-9]+\.[0-9]+$/ {
            split($2, v, /[.]/)
            ok = v[1] > 2 || (v[1] == 2 && v[2] >= 28)
        }
        END { exit !ok }
    ' || fail 'Requires x86-64 Linux with glibc 2.28 or newer.'

check_target() {
    if [ -e "$1" ] || [ -L "$1" ]; then
        "$managed" && [ -f "$1" ] && [ ! -L "$1" ] || fail "Refusing to replace $1. Move it to a backup location and run the installer again."
    fi
}
check_target "$program"
check_target "$desktop"
check_target "$icon"

mkdir -p "${program%/*}"
stage=$(mktemp -d "${program%/*}/.kleaner.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
cd "$stage"
fetch() {
    curl -q -fsSL --proto '=https' -o "$1" "$base/$1"
}
fetch SHA256SUMS.txt
if command -v minisign >/dev/null 2>&1; then
    fetch SHA256SUMS.txt.minisig
    minisign -Vm SHA256SUMS.txt -x SHA256SUMS.txt.minisig -P "$key"
else
    echo 'minisign unavailable. Checking SHA-256 only, without signature verification.' >&2
fi

# Never pass arbitrary paths from a downloaded manifest to sha256sum.
asset=$(awk '$2 ~ /^kleaner-[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?-linux-x86_64$/ {
    name = $2; count++
} END { if (count != 1) exit 1; print name }' SHA256SUMS.txt) ||
    fail 'Expected exactly one Linux executable in SHA256SUMS.txt.'
awk -v asset="$asset" '
    $2 == asset || $2 == "kleaner.png" {
        if (NF != 2 || length($1) != 64 || $1 !~ /^[a-fA-F0-9]+$/) exit 1
        seen[$2]++
        print $1 "  " $2
    }
    END { if (seen[asset] != 1 || seen["kleaner.png"] != 1) exit 1 }
' SHA256SUMS.txt > checks || fail 'Invalid or missing checksums.'
fetch "$asset"
fetch kleaner.png
sha256sum -c checks
chmod 755 "$asset"

# Desktop entries expand percent codes and have their own quoting rules.
case $program in *[[:cntrl:]]*) fail 'Unsupported control character in HOME.' ;; esac
exec_path=$(printf '%s\n' "$program" | sed 's/\\/\\\\\\\\/g; s/%/%%/g; s/["`$]/\\\\&/g')
cat > kleaner.desktop <<DESKTOP
$marker
[Desktop Entry]
Type=Application
Name=KLeaner
Exec="$exec_path"
Icon=kleaner
Terminal=false
Categories=Utility;
DESKTOP
chmod 644 kleaner.desktop kleaner.png
mkdir -p "${desktop%/*}" "${icon%/*}"
mv -fT kleaner.desktop "$desktop"
mv -fT kleaner.png "$icon"
mv -fT "$asset" "$program"
echo "Installed $program"
case :${PATH-}: in
    *:"$prefix/bin":*) ;;
    *) echo "Add $prefix/bin to PATH to launch kleaner from a terminal." ;;
esac
}
