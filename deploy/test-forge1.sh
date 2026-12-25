#!/usr/bin/env bash
# The channels that StormStar serves on forge1, from another machine:
# `sc-build --wait deploy/test-forge1.sh`. It reads only. The CA, the keys and
# the repository file are the ones Lite's storm-repos has. dnf reads every
# channel; from baseos, appstream, stormkernel, stormdesk and the Fedora mirror,
# dnf and stormdnf install. sqlair (sqlair#318) and
# benchmark (stormcos-lite#62) have no packages yet.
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
for channel in stormkernel stormdesk sqlair baseos appstream benchmark; do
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

echo "== the Fedora mirror: dnf"
root=$(mktemp -d -p "$work")
mkdir -p "$root/etc/yum.repos.d"
curl -fsS --cacert "$ca" "$url/mirrors/fedora-43/RPM-GPG-KEY-fedora-43" -o "$work/fedora.asc"
fedora_repo() { # fedora_repo KEY CA
  curl -fsS --cacert "$ca" "$url/mirrors/fedora-43.repo" | sed "s#^gpgkey=.*#gpgkey=file://$1\nsslcacert=$2#"
}
fedora_repo "$work/fedora.asc" "$ca" >"$root/etc/yum.repos.d/fedora.repo"
dnf_in "$root" install htop @core >"$work/log" 2>&1 || { tail -30 "$work/log"; exit 1; }
echo "installed: $(rpm --root "$root" -qa | wc -l) packages for htop @core"

echo "== the Fedora mirror: stormdnf composes Lite's list and htop"
# A container's /sys: see deploy/test-fedora.sh. That takes a network of its
# own, which this test cannot have, so an empty one hides the IMA policy.
mount -t tmpfs tmpfs /sys
config=$work/channels
mkdir -p "$config/etc/yum.repos.d" "$config/etc/pki"
cp "$work/fedora.asc" "$ca" "$config/etc/pki/"
fedora_repo /etc/pki/fedora.asc "/etc/pki/${ca##*/}" >"$config/etc/yum.repos.d/fedora.repo"
packages=$(python3 -c 'import tomllib,json; print(json.dumps(tomllib.load(open("deploy/stormstar.toml","rb"))["mirrors"][0]["packages"] + ["coreutils", "htop"]))')
cat >"$work/image.toml" <<B
name = "image"
config = "channels"
repositories = ["fedora", "updates"]
packages = $packages
releasever = "43"
arch = "x86_64"
B
"$stormdnf" lock "$work/image.toml" >/dev/null
mkdir "$work/image"
"$stormdnf" --installroot "$work/image" compose "$work/image.toml" 2>/dev/null | tail -1
chroot "$work/image" /usr/bin/htop --version

# What the two channels need of Fedora's comes from the mirror.
installed() { # installed ROOT PACKAGE...: they are there, signed
  local root=$1; shift
  rpm --root "$root" -q --qf '%{NAME} %{VERSION}-%{RELEASE} %{VCS} %{RSAHEADER:pgpsig}\n' "$@"
}
kernel=(stormkernel stormkernel-module-rtl8139)
echo "== stormkernel and stormdesk: dnf"
root=$(dnf_root stormkernel stormdesk)
fedora_repo "$work/fedora.asc" "$ca" >"$root/etc/yum.repos.d/fedora.repo"
dnf_in "$root" install "${kernel[@]}" stormdesk >"$work/log" 2>&1 || { tail -30 "$work/log"; exit 1; }
installed "$root" "${kernel[@]}" stormdesk
test -x "$root/usr/bin/stormdesk-shell"

for channel in stormkernel stormdesk; do
  cp "$work/$channel.asc" "$config/etc/pki/"
  curl -fsS --cacert "$ca" "$url/channels/$channel/dev.repo" |
    sed "s#^gpgkey=.*#gpgkey=file:///etc/pki/$channel.asc\nsslcacert=/etc/pki/${ca##*/}#" >"$config/etc/yum.repos.d/$channel.repo"
done
compose() { # compose CHANNEL PACKAGE...: Lite's list and these, in $work/CHANNEL
  local channel=$1 names; shift
  names=$(printf '"%s", ' "$@")
  sed -e "s/^name = .*/name = \"$channel\"/" -e "s/^packages = \[/&$names/" \
    -e "s/^repositories = .*/repositories = [\"fedora\", \"updates\", \"$channel-dev\"]/" "$work/image.toml" >"$work/$channel.toml"
  mkdir "$work/$channel"
  "$stormdnf" lock "$work/$channel.toml" >"$work/log" 2>&1 &&
    "$stormdnf" --installroot "$work/$channel" compose "$work/$channel.toml" >"$work/log" 2>&1
}
composed() { # composed ROOT PACKAGE...: they are in stormdnf's record (it has no rpmdb)
  local root=$1 name; shift
  "$stormdnf" --root "$root" --arch x86_64 list installed >"$work/list"
  for name in "$@"; do grep "^$name-0:" "$work/list" || { echo "$name is not installed"; return 1; }; done
}
echo "== stormkernel: stormdnf"
compose stormkernel "${kernel[@]}" || { tail -30 "$work/log"; exit 1; }
composed "$work/stormkernel" "${kernel[@]}"
find "$work/stormkernel" -name '*rtl8139*' -type f -size +0 | sed "s#^$work/stormkernel##" | grep .

# stormdesk needs xkeyboard-config, whose script stormdnf does not know yet
# (stormdnf#24). Only that refusal is let through, and it is said.
echo "== stormdesk: stormdnf"
unknown=f9c4f6d8dc8431085af4b926b82afa2e24f5ff3f609c1530760d0025430b7c70
if compose stormdesk stormdesk; then
  composed "$work/stormdesk" stormdesk
  test -x "$work/stormdesk/usr/bin/stormdesk-shell"
elif grep -q "RPM Lua script $unknown has no reviewed translation" "$work/log"; then
  echo "NOT INSTALLED: stormdnf refuses xkeyboard-config's script (stormdnf#24)"
else
  tail -30 "$work/log"; exit 1
fi
echo "== passed"
