#!/bin/sh
# Run with sh tests/install-linux.sh or dash tests/install-linux.sh dash.
set -eu
shell=${1:-sh}
cd "$(dirname "$0")/.."
repo=$PWD
root=$(mktemp -d "${TMPDIR:-/tmp}/kleaner-install.XXXXXXXX")
trap 'rm -rf -- "$root"' EXIT
trap 'exit 1' HUP INT TERM
export HOME="$root/test home [x]*?" TMPDIR="$root"
mkdir "$HOME" "$root/release"
cd "$root"
# New minisign versions default to SLH-DSA. Older versions only support Ed25519.
ed=
if minisign -h 2>&1 | grep -q '^-E '; then ed=-E; fi
minisign -G $ed -W -p trusted.pub -s trusted.key >/dev/null
minisign -G $ed -W -p other.pub -s other.key >/dev/null
key=$(tail -1 trusted.pub)
sed -e 's|^base=.*|base=file://$TMPDIR/release|' -e "s|^key=.*|key='$key'|" \
    -e "s/'=https'/'=file'/" "$repo/packaging/linux/install.sh" > install.sh

asset=kleaner-1.2.3-linux-x86_64
sums=release/SHA256SUMS.txt
program=$HOME/.local/bin/kleaner
desktop=$HOME/.local/share/applications/kleaner.desktop
icon=$HOME/.local/share/icons/hicolor/256x256/apps/kleaner.png
cp "$repo/assets/icon.png" release/kleaner.png

sign() {
    minisign -Sm "$sums" -s "$1.key" -x "$sums.minisig"
}
release() {
    printf '#!/bin/sh\necho %s\n' "$1" > "release/$asset"
    (cd release && sha256sum "$asset" kleaner.png) > "$sums"
    sign trusted
}
reject() {
    if "$shell" "${2:-install.sh}" >log 2>&1; then
        echo "Unexpected success for $1" >&2
        exit 1
    fi
    diff -r before "$HOME"
    test -x "$program"
    echo "PASS $1"
}
reject_signature() {
    (cd release && sha256sum -c SHA256SUMS.txt)
    reject "$1"
}

# Omit each required command in turn, before even .local exists.
shell_path=$(command -v "$shell")
mkdir tools
for tool in grep rm uname getconf awk mkdir mktemp curl sha256sum chmod sed cat mv; do
    ln -s "$(command -v "$tool")" "tools/$tool"
done
for tool in tools/*; do
    mv "$tool" omitted
    if PATH="$root/tools" "$shell_path" install.sh >log 2>&1; then exit 1; fi
    grep -Fx "KLeaner: Missing required command: ${tool##*/}" log
    if grep -q glibc log; then exit 1; fi
    test ! -e "$HOME/.local"
    mv omitted "$tool"
done
echo "PASS missing install commands"

release first
"$shell" < install.sh
test -x "$program"
cmp "$program" "release/$asset"
cmp "$icon" release/kleaner.png
grep -Fx "Exec=\"$program\"" "$desktop"
if command -v desktop-file-validate >/dev/null; then desktop-file-validate "$desktop"; fi
cp "$sums.minisig" first.sig
cp -a "$HOME" before

# The replacement differs from the installed program and has correct hashes.
release second
cp "$sums.minisig" second.sig
sign other
reject_signature wrong-key
cp first.sig "$sums.minisig"
reject_signature stale-signature
rm "$sums.minisig"
reject_signature missing-signature
cp second.sig "$sums.minisig"
cp "release/$asset" good
echo damaged >> "release/$asset"
reject checksum
mv good "release/$asset"
mv release/kleaner.png saved.png
reject download
mv saved.png release/kleaner.png
sed 's/$(uname -m)/aarch64/' install.sh > unsupported.sh
reject architecture unsupported.sh
sed 's/getconf GNU_LIBC_VERSION/echo glibc 2.27/' install.sh > old.sh
reject glibc old.sh
sed '$d' install.sh > partial.sh
reject truncated partial.sh

# Positive control using the same replacement and its matching signature.
"$shell" install.sh
cmp "$program" "release/$asset"
test -x "$program"
touch "$program.update-old" "$program.update-new-abc123ABC456"
touch "$program.update-old.bak" "$program.update-new-notes" "$program.update-new-abc123ABC45_"
ln -s "$program.update-old.bak" "$program.update-new-abc123ABC457"
touch "$program.update-new-abc123ABC45" "$program.update-new-abc123ABC4567"
touch "$program.update-new-abc123ABC45-"
mkdir "$program.update-new-abc123ABC458" uninstall-tools
mv tools/grep tools/rm uninstall-tools/
PATH="$root/uninstall-tools" "$shell_path" install.sh --uninstall
test -d "$program.update-new-abc123ABC458"
test -f "$program.update-new-abc123ABC45"
test -f "$program.update-new-abc123ABC4567"
test -f "$program.update-new-abc123ABC45-"
test ! -e "$program" && test ! -e "$desktop" && test ! -e "$icon" || exit 1
test ! -e "$program.update-old"
test ! -e "$program.update-new-abc123ABC456"
test -f "$program.update-old.bak"
test -f "$program.update-new-notes"
test -f "$program.update-new-abc123ABC45_"
test -L "$program.update-new-abc123ABC457"
cp "release/$asset" "$program"
if "$shell" install.sh >log 2>&1; then exit 1; fi
grep -F 'backup location' log
"$shell" install.sh --uninstall
cmp "$program" "release/$asset"
echo "PASS install, reinstall, uninstall and manual copy ($shell)"
