#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."
export LC_ALL=C
[ "$(uname -m)" = x86_64 ]
[ "$(podman info --format '{{.Host.Security.Rootless}}')" = true ]
commit=$(git rev-parse --verify HEAD)
echo "Building KLeaner from $commit"
mkdir -p dist
work=$(mktemp -d "$PWD/dist/.build.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
# Archive once so the executable, lockfile, installer and icon share one commit.
mkdir "$work/source" "$work/out"
git archive --format=tar --output="$work/source.tar" "$commit"
tar -xf "$work/source.tar" -C "$work/source"
version=$(awk -F '"' '/^version = / {print $2; exit}' "$work/source/Cargo.toml")
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$'
asset=kleaner-$version-linux-x86_64
[ ! -e "dist/$version" ] || { echo "dist/$version already exists" >&2; exit 1; }
# AlmaLinux 8 manifest index
image=docker.io/library/almalinux@sha256:768bedc30fe0a536adb0a65d2eddb7caad364e514fbddd0ae9e026975f590342
nice -n 19 podman run --rm -i -e CARGO_BUILD_JOBS=4 \
    -v "$work/source:/source:ro,Z" -v "$work/out:/out:Z" \
    -w /source "$image" sh -es <<'BUILD'
test "$(getconf GNU_LIBC_VERSION)" = 'glibc 2.28'
# aws-lc and bundled SQLite need a C toolchain.
dnf -y install curl binutils gcc gcc-c++ make cmake perl-core pkgconf-pkg-config
curl -fsSL --proto '=https' https://sh.rustup.rs -o /tmp/rustup.sh
sh /tmp/rustup.sh -y --profile minimal --default-toolchain 1.101.0
export CARGO_TARGET_DIR=/tmp/target
nice -n 19 "$HOME/.cargo/bin/cargo" build --release --locked --bin kleaner
install -m 755 /tmp/target/release/kleaner /out/kleaner
BUILD

readelf --version-info "$work/out/kleaner" > "$work/versions"
grep -oE 'GLIBC_[0-9.]+' "$work/versions" > "$work/glibc"
printf 'GLIBC_2.28\n' >> "$work/glibc"
sort -V "$work/glibc" > "$work/sorted"
[ "$(tail -1 "$work/sorted")" = GLIBC_2.28 ] || { echo 'Requires newer glibc' >&2; exit 1; }
readelf -d "$work/out/kleaner" > "$work/dynamic"
if grep -Ei 'NEEDED.*lib(ssl|crypto|gtk|gdk)' "$work/dynamic"; then
    echo 'Unexpected OpenSSL or GTK dependency' >&2
    exit 1
fi

mv "$work/out/kleaner" "$work/out/$asset"
cp "$work/source/assets/icon.png" "$work/out/kleaner.png"
# A tagged pre-release must fetch its own files even when latest points elsewhere.
sed "s|/releases/latest/download$|/releases/download/v$version|" "$work/source/packaging/linux/install.sh" > "$work/out/install.sh"
chmod 755 "$work/out/install.sh"
(cd "$work/out" && sha256sum "$asset" kleaner.png install.sh > SHA256SUMS.txt)
mkdir "dist/$version"
mv "$work/out/"* "dist/$version/"
echo 'Stripped release with LTO, bundled SQLite, fonts, GUI and TLS (bytes):'
wc -c "dist/$version/$asset"
