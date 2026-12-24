#!/usr/bin/env bash
# The mirror of deploy/stormstar.toml against Fedora itself:
# `sc-build --wait deploy/test-fedora.sh`. It fetches the base set, then
# installs from it with dnf, and with stormdnf as StormCOS Lite's images are
# composed, where there is no network at all.
set -euo pipefail
cd "$(dirname "$0")/.."
STORMDNF=b19a9fd701939457678ba953be2384a39f08fb98
if [ "${1:-}" != inside ]; then
  test/build.sh >/dev/null
  rm -rf tmp/stormdnf
  git clone --quiet https://github.com/glennswest/stormdnf.git tmp/stormdnf
  git -C tmp/stormdnf checkout --quiet --detach "$STORMDNF"
  (cd tmp/stormdnf && CARGO_TARGET_DIR="$PWD/target" deploy/build-static.sh "$PWD/out")
  if [ "$(id -u)" = 0 ]; then exec unshare --mount "$0" inside; fi
  exec unshare --map-root-user --map-auto --mount "$0" inside
fi

work=$(mktemp -d)
trap 'kill "${server:-}" 2>/dev/null || true; rm -rf "$work"' EXIT
python3 - "$work" <<'PY'
import sys, pathlib, tomllib
work = pathlib.Path(sys.argv[1])
text = pathlib.Path("deploy/stormstar.toml").read_text()
# The mirror alone: the channels' keys take minutes and are not used here.
start = text.index("[[mirrors]]")
text = f'listen = "127.0.0.1:8585"\ndata_dir = "{work}/data"\ndownload_concurrency = 8\n' + text[start:]
assert [m["name"] for m in tomllib.loads(text)["mirrors"]] == ["fedora-43"]
(work / "stormstar.toml").write_text(text)
PY
url=http://127.0.0.1:8585

serve() {
  "$@" test/out/stormstar --config "$work/stormstar.toml" serve >>"$work/log" 2>&1 &
  server=$!
}

state() { curl -sf "$url/api/v1/mirrors" | python3 -c "import json,sys; a=json.load(sys.stdin)[0]['arches'][0]; print($1)"; }

echo "== sync"
start=$SECONDS
serve
until [ "$(state 'bool(a["synced_at"])' 2>/dev/null)" = True ]; do
  kill -0 "$server" || { cat "$work/log"; exit 1; }
  [ -z "$(state 'a["error"] or ""' 2>/dev/null)" ] || { state 'a["error"]'; exit 1; }
  [ $((SECONDS - start)) -lt 3000 ] || { tail "$work/log"; echo "no sync in 50 minutes"; exit 1; }
  sleep 5
done
echo "synced in $((SECONDS - start)) s"
curl -sf "$url/api/v1/mirrors"; echo
grep VmHWM "/proc/$server/status"
du -sh "$work/data/mirrors/fedora-43"/*

# `NAME PACKAGE...`: installed into an empty root, with dnf's own defaults.
install() {
  local root="$work/root-$1"
  shift
  mkdir -p "$root/etc/yum.repos.d"
  curl -sf "$url/mirrors/fedora-43.repo" -o "$root/etc/yum.repos.d/fedora.repo"
  dnf5 -y --installroot="$root" --releasever=43 --forcearch=x86_64 \
    --setopt=cachedir="$root/var/cache/libdnf5" install "$@" >"$work/dnf" 2>&1 || { tail -30 "$work/dnf"; return 1; }
  echo "installed: $(rpm --root "$root" -qa | wc -l) packages for $*"
}
export -f install state
export work url

echo "== on demand"
install htop htop

echo "== no network"
kill "$server"; wait "$server" || true
cat >"$work/offline" <<'SH'
set -euo pipefail
ip link set lo up
if curl -s -m 5 -o /dev/null https://dl.fedoraproject.org/; then echo "there is a network"; exit 1; fi
test/out/stormstar --config "$work/stormstar.toml" serve >>"$work/log" 2>&1 &
server=$!
trap 'kill $server' EXIT
until curl -sf "$url/healthz" >/dev/null; do sleep 0.5; done
install again htop
install minimal @custom-environment
install base @core @standard
install compat $(python3 -c 'import tomllib,os; print(*tomllib.load(open(os.environ["work"]+"/stormstar.toml","rb"))["mirrors"][0]["packages"])')
if install never gimp; then echo "gimp was never fetched"; exit 1; fi
echo "gimp, never asked for, does not install: right"

echo "== stormdnf, no network"
# A container's /sys, as in stormdnf's own tests: it stops at Fedora's signed
# files if /sys has an IMA policy that this user may not read.
mount -t sysfs sysfs /sys
config="$work/images/channels"
mkdir -p "$config/etc/yum.repos.d" "$config/etc/pki/rpm-gpg"
key=etc/pki/rpm-gpg/RPM-GPG-KEY-fedora-43
curl -sf "$url/mirrors/fedora-43/RPM-GPG-KEY-fedora-43" -o "$config/$key"
curl -sf "$url/mirrors/fedora-43.repo" | sed "s#^gpgkey=.*#gpgkey=file:///$key#" >"$config/etc/yum.repos.d/fedora.repo"
# Lite's own list, and htop on it. By itself htop would get
# glibc-all-langpacks, whose script stormdnf does not run.
packages=$(python3 -c 'import tomllib,os,json; print(json.dumps(tomllib.load(open(os.environ["work"]+"/stormstar.toml","rb"))["mirrors"][0]["packages"] + ["coreutils", "htop"]))')
cat >"$work/images/demo.toml" <<B
name = "demo"
config = "channels"
repositories = ["fedora", "updates"]
packages = $packages
releasever = "43"
arch = "x86_64"
B
tmp/stormdnf/out/stormdnf lock "$work/images/demo.toml"
mkdir "$work/composed"
if ! tmp/stormdnf/out/stormdnf --installroot "$work/composed" compose "$work/images/demo.toml"; then
  echo "== the calls that failed (strace is the mirror's)"
  id; grep -h . /proc/self/uid_map; getenforce || true
  mkdir "$work/traced"
  "$work/root-compat/usr/lib64/ld-linux-x86-64.so.2" --library-path "$work/root-compat/usr/lib64" \
    "$work/root-compat/usr/bin/strace" -f -y -o "$work/trace" \
    tmp/stormdnf/out/stormdnf --installroot "$work/traced" compose "$work/images/demo.toml" || true
  grep -nE 'EACCES|EPERM' "$work/trace" | tail -15
  tail -25 "$work/trace"
  exit 1
fi
chroot "$work/composed" /usr/bin/htop --version
SH
unshare --net bash "$work/offline"
echo "== passed"
