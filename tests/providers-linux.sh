#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(podman info --format '{{.Host.Security.Rootless}}') == true && $EUID != 0 ]]
claude=$(realpath "$(type -P claude)")
codex=$(realpath "$(type -P codex)")
if [[ $codex == */@openai/codex/bin/codex.js ]]; then
    codex=${codex%/bin/codex.js}/node_modules/@openai/codex-linux-x64/vendor/x86_64-unknown-linux-musl/bin/codex
fi
for program in "$claude" "$codex"; do
    [[ -x $program && $(head -c4 "$program") == $'\177ELF' ]]
done
export CARGO_BUILD_JOBS=1
testbin=$(nice -n 19 cargo test --locked --offline --test provider --no-run --message-format=json-render-diagnostics |
    python3 -c 'import sys,json
for line in sys.stdin:
    msg=json.loads(line)
    if msg.get("executable") and msg["target"]["name"]=="provider":
        print(msg["executable"])')
[[ -x $testbin ]]
root=$(mktemp -d)
trap 'rm -rf -- "$root"' EXIT
chmod 755 "$root"
# A rebuild during the suite must not replace /provider or change later cases.
cp --reflink=auto "$testbin" "$root/testbin"
testbin="$root/testbin"
mkdir "$root"/{bin,etc,tmp,home,run,lib64}
printf 'tester:x:1000:1000::/home:/bin/bash\n' > "$root/etc/passwd"
printf 'tester:x:1000:\n' > "$root/etc/group"
programs=(/bin/{bash,git,env,cat,ls,pwd,dirname,uname,sed,tr,mkdir,grep,stty,which,realpath,head,sleep})
cp -L "${programs[@]}" "$root/bin/"
ln -s bash "$root/bin/sh"
# Never use ldd on either provider.
ldd "$testbin" "${programs[@]}" | awk '/=> \// {print $3} /^\s*\// && !/:$/ {print $1}' |
    sort -u | xargs cp -L --parents -t "$root"
cp -L --parents /lib64/{libpthread.so.0,libdl.so.2,librt.so.1,libm.so.6} "$root"
cases=(claude_version codex_version claude_creates_session codex_creates_session
       linux::codex_lifecycle linux::codex_busy linux::claude_case linux::claude_slash linux::executor_case_and_slash)
if (( $# )); then
    cases=("$@")
else
    mapfile -t shared < <("$testbin" --ignored --list | sed -n 's/^\(common::\(claude_.*\|codex_.*\)\): test$/\1/p')
    (( ${#shared[@]} ))
    cases+=("${shared[@]}")
fi
failed=()
for case in "${cases[@]}"; do
    echo "Running $case"
    nice -n 19 podman run --cpus=2 --rm --network=none --pid=private --user=1000:1000 --cap-drop=all \
        --security-opt=no-new-privileges --security-opt=label=disable --http-proxy=false \
        --read-only --tmpfs /tmp:rw,exec,mode=1777 --tmpfs /home:rw,mode=1777 \
        --env RUST_TEST_THREADS=1 --env HOME=/home --env PATH=/bin --volume "$testbin:/provider:ro" \
        --volume "$claude:/bin/claude:ro" --volume "$codex:/bin/codex:ro" \
        --rootfs "$root" /provider --ignored --exact --test-threads=1 --nocapture "$case" |
        awk '{print} /^test result: ok\. 1 passed;/ {passed=1} END {exit !passed}' || failed+=("$case")
done
if (( ${#failed[@]} )); then printf 'Failed %s\n' "${failed[@]}"; exit 1; fi
