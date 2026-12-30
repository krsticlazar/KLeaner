#!/usr/bin/env bash
# Build a private Fedora/GNOME test container without pulling an image.
set -euo pipefail
cd "$(dirname "$0")/.."

headless=false
for arg in "$@"; do
    case $arg in
        --headless) headless=true ;;
        --reset) ;; # Every run seeds a fresh disposable HOME.
        *) echo "Usage: $0 [--reset] [--headless]" >&2; exit 2 ;;
    esac
done

fail() { echo "$*" >&2; exit 1; }
[[ $EUID != 0 && $(podman info --format '{{.Host.Security.Rootless}}') == true ]] ||
    fail "Run with rootless Podman as your regular user."
claude=$(realpath "$(type -P claude)")
codex=$(realpath "$(type -P codex)")
if [[ $codex == */@openai/codex/bin/codex.js ]]; then
    codex=${codex%/bin/codex.js}/node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex
fi
for program in "$claude" "$codex"; do
    [[ -x $program && $(head -c4 "$program") == $'\177ELF' ]] ||
        fail "The kit needs the native Claude Code 2.1.358 and Codex 0.180.0 executables."
done

display=()
if ! $headless; then
    [[ ${XDG_RUNTIME_DIR:-} == /* && ${WAYLAND_DISPLAY:-} =~ ^wayland-[0-9]+$ &&
       -S $XDG_RUNTIME_DIR/$WAYLAND_DISPLAY ]] ||
        fail "Run from a GNOME Wayland terminal, or use --headless."
    display=(--volume "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY:/display/$WAYLAND_DISPLAY:ro"
        --env XDG_RUNTIME_DIR=/display --env "WAYLAND_DISPLAY=$WAYLAND_DISPLAY"
        --env LIBGL_ALWAYS_SOFTWARE=1 --env GALLIUM_DRIVER=llvmpipe --env LIBGL_DRIVERS_PATH=/lib64/dri)
fi

work=$(mktemp -d /tmp/kleaner-hand-test.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work"/{build-home,root/{app,bin,dev,display,etc,home,lib64,proc,run,sys,tmp,var/tmp}}
root="$work/root"
chmod 700 "$root/display"
# Only copy the toolchain cache paths into the build environment. The container gets neither.
export CARGO_HOME=${CARGO_HOME:-"$HOME/.cargo"} RUSTUP_HOME=${RUSTUP_HOME:-"$HOME/.rustup"}
build() {
    HOME="$work/build-home" CARGO_BUILD_JOBS=2 nice -n 19 cargo "$@" --locked --offline \
        --message-format=json-render-diagnostics |
        python3 -c 'import json,sys
name = sys.argv[1]
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("executable") and msg["target"]["name"] == name:
        print(msg["executable"])' "$target_name"
}
target_name=kleaner
app=$(build build --bin kleaner)
target_name=provider
testbin=$(build test --test provider --no-run)
[[ -x $app && -x $testbin ]] || fail "The branch binaries were not built."
cp --reflink=auto "$app" "$root/app/kleaner"
cp --reflink=auto "$testbin" "$root/provider"
printf 'tester:x:%s:%s::/home:/bin/bash\n' "$EUID" "$(id -g)" > "$root/etc/passwd"
printf 'tester:x:%s:\n' "$(id -g)" > "$root/etc/group"

programs=(/bin/{bash,git,env,cat,ls,pwd,dirname,uname,sed,tr,mkdir,grep,stty,which,realpath,head,sleep})
cp -L "${programs[@]}" "$root/bin/"
ln -s bash "$root/bin/sh"
libs=(/lib64/{libpthread.so.0,libdl.so.2,librt.so.1,libm.so.6})
if ! $headless; then
    # eframe and Mesa load these at runtime. Software rendering needs no GPU device.
    libs+=(/lib64/{libEGL.so.1,libEGL_mesa.so.0,libGL.so.1,libwayland-client.so.0,libwayland-cursor.so.0,libwayland-egl.so.1,libxkbcommon.so.0}
        /lib64/dri/{swrast_dri.so,libdril_dri.so})
    cp --parents -t "$root" /usr/share/glvnd/egl_vendor.d/50_mesa.json
fi
cp -L --reflink=auto --parents -t "$root" "${libs[@]}"
# Never invoke ldd on the provider programs.
ldd "$app" "$testbin" "${programs[@]}" "${libs[@]}" |
    awk '/=> \/.*\(/ {print $3} /^\s*\// && !/:$/ {print $1}' |
    sort -u | xargs cp -L --reflink=auto --parents -t "$root"

mode=window
if $headless; then mode=headless; fi
echo "Starting a fresh synthetic profile with MCP approvals and project memory. Close the window or press Ctrl+C here to stop."
echo "Provider commands control shared changes. Typed prompts and other shared records can stay after Delete or Purge."
nice -n 19 podman run --rm --cpus=2 --network=none --pid=private --userns=keep-id \
    --user "$EUID:$(id -g)" --cap-drop=all --security-opt=no-new-privileges \
    --security-opt=label=disable --http-proxy=false --read-only \
    --tmpfs /tmp:rw,exec,mode=1777 --tmpfs /home:rw,mode=1777 \
    --env HOME=/home --env PATH=/bin --env TMPDIR=/tmp --env LANG=C.UTF-8 \
    --volume "$root/provider:/provider:ro" \
    --volume "$claude:/bin/claude:ro" --volume "$codex:/bin/codex:ro" \
    "${display[@]}" --rootfs "$root" /bin/bash -eu -c '
        /provider --ignored --exact kit::seed_and_check --test-threads=1 --nocapture
        if [[ $1 == headless ]]; then
            /app/kleaner --dump
        else
            exec /app/kleaner --updated
        fi
    ' hand-test "$mode"
