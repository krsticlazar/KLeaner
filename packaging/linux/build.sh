#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."
export LC_ALL=C
[ "$(uname -m)" = x86_64 ]
[ "$(podman info --format '{{.Host.Security.Rootless}}')" = true ]
git diff --exit-code HEAD -- Cargo.lock
git ls-files --error-unmatch Cargo.lock >/dev/null
version=$(awk -F '"' '/^version = / {print $2; exit}' Cargo.toml)
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[a-zA-Z0-9.-]+)?$'
asset=kleaner-$version-linux-x86_64
mkdir -p dist
[ ! -e "dist/$version" ] || { echo "dist/$version already exists" >&2; exit 1; }
work=$(mktemp -d "$PWD/dist/.build.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
# Only relabel disposable copies for SELinux. Keep the checkout and home private.
mkdir -p "$work/source/docs" "$work/out"
cp docs/GUIDE.md "$work/source/docs/"
cp THIRD-PARTY-NOTICES.txt "$work/source/"
cp -R Cargo.toml Cargo.lock build.rs src assets "$work/source/"
nice -n 19 podman run --rm -i -e CARGO_BUILD_JOBS=4 \
    -v "$work/source:/source:ro,Z" -v "$work/out:/out:Z" \
    -w /source docker.io/library/almalinux:8 sh -es <<'BUILD'
test "$(getconf GNU_LIBC_VERSION)" = 'glibc 2.28'
# aws-lc and bundled SQLite need a C toolchain.
dnf -y install curl binutils gcc gcc-c++ make cmake perl-core pkgconf-pkg-config
curl -fsSL --proto '=https' https://sh.rustup.rs -o /tmp/rustup.sh
sh /tmp/rustup.sh -y --profile minimal --default-toolchain stable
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
cp assets/icon.png "$work/out/kleaner.png"
# A tagged pre-release must fetch its own files even when latest points elsewhere.
sed "s|/releases/latest/download$|/releases/download/v$version|" packaging/linux/install.sh > "$work/out/install.sh"
chmod 755 "$work/out/install.sh"
(cd "$work/out" && sha256sum "$asset" kleaner.png install.sh > SHA256SUMS.txt)
mkdir "dist/$version"
mv "$work/out/"* "dist/$version/"
echo 'Stripped release with LTO, bundled SQLite, fonts, GUI and TLS (bytes):'
wc -c "dist/$version/$asset"
