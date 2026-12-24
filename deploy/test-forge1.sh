#!/usr/bin/env bash
# The channels that StormStar serves on forge1, from another machine:
# `sc-build --wait deploy/test-forge1.sh`. It reads only. The CA, the keys and
# the repository file are the ones Lite's storm-repos has. dnf reads every
# channel; from each that has packages, dnf and stormdnf install.
set -euo pipefail
cd "$(dirname "$0")/.."
url=https://stormstar.storm1.g8.lo
if [ "${1:-}" != inside ]; then
  mkdir -p test/out
  test/stormdnf.sh test/out >/dev/null
  if [ "$(id -u)" = 0 ]; then exec unshare --mount "$0" inside; fi
  exec unshare --map-root-user --map-auto --mount "$0" inside
fi
live=$PWD/tmp/stormdnf/live
ca=$live/keys/forge1-ca.crt
stormdnf=$PWD/test/out/stormdnf
work=$(mktemp -d)
mkdir "$work"/{lower,upper,inner,storm}
# stormdnf installs only on ext4 and on an overlay.
mount -t overlay overlay -o "userxattr,lowerdir=$work/lower,upperdir=$work/upper,workdir=$work/inner" "$work/storm"
trap 'umount "$work/storm"; rm -rf "$work"' EXIT
curl -fsS --cacert "$ca" "$url/api/v1/health"; echo

# The names of the packages in a channel's dev.
packages() {
  curl -fsS --cacert "$ca" "$url/api/v1/channels/$1/packages/dev/x86_64" |
    python3 -c 'import json,sys; print(*(p["name"] for p in json.load(sys.stdin)))'
}

dnf_root() { # dnf_root CHANNEL...: a root with the dev of each
  local root channel
  root=$(mktemp -d -p "$work")
  mkdir -p "$root/etc/yum.repos.d"
  for channel in "$@"; do
    curl -fsS --cacert "$ca" "$url/channels/$channel/RPM-GPG-KEY-$channel" -o "$work/$channel.asc"
    curl -fsS --cacert "$ca" "$url/channels/$channel/dev.repo" |
      sed "s#^gpgkey=.*#gpgkey=file://$work/$channel.asc\nsslcacert=$ca#" >"$root/etc/yum.repos.d/$channel.repo"
  done
  echo "$root"
}
dnf_in() {
  local root=$1; shift
  dnf5 -y --installroot="$root" --releasever=43 --forcearch=x86_64 --setopt=cachedir="$root/var/cache/libdnf5" "$@"
}

echo "== dnf reads every channel, its signature checked"
for channel in stormkernel stormdesk sqlair baseos appstream; do
  root=$(dnf_root "$channel")
  dnf_in "$root" makecache >"$work/log" 2>&1 || { cat "$work/log"; exit 1; }
  echo "$channel: $(packages "$channel" | wc -w) packages: $(packages "$channel")"
done

echo "== dnf installs"
root=$(dnf_root baseos appstream)
dnf_in "$root" install lite-filesystem lite-release lite-early-init stormcos-install 2>&1 | tail -25
rpm --root "$root" -qa --qf '%{NAME} %{VERSION}-%{RELEASE} %{VCS} %{RSAHEADER:pgpsig}\n'
test -x "$root/usr/bin/stormcos-install"

echo "== stormdnf installs, with Lite's repository file"
root=$work/storm/root
mkdir -p "$root/etc/yum.repos.d" "$root/etc/pki/rpm-gpg" "$root/etc/pki/stormstar"
cp "$live/storm.repo" "$root/etc/yum.repos.d/"
cp "$live"/keys/RPM-GPG-KEY-* "$root/etc/pki/rpm-gpg/"
cp "$ca" "$root/etc/pki/stormstar/"
storm() { "$stormdnf" --root "$root" --releasever 43 --arch x86_64 "$@"; }
storm repolist
storm list available
storm install lite-filesystem lite-release lite-early-init stormcos-install
storm list installed
test -x "$root/usr/bin/stormcos-install"
echo "== passed"
