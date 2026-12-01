#!/usr/bin/env bash
# items.id=1002: the .deb's AppArmor profile and maintainer scripts, exercised
# on a throwaway Debian-family system with AppArmor 4 (CI: ubuntu-24.04).
#
# It builds a stub package named quiet-rabbit around the REAL postinst, postrm
# and profile, and installs, upgrades, removes and purges it with dpkg. It
# CHANGES THE SYSTEM: it writes under /etc/apparmor.d and, for the failure
# cases, puts stand-ins where apparmor_parser is. So it runs only with
# QR_THROWAWAY_HOST=1, and refuses where quiet-rabbit or its profile is already
# there. Needs sudo and dpkg-deb. No network.
#
# apparmor_parser missing is a FAILURE, never a skip. Whether a profile is
# loaded is asserted only where the host's AppArmor is live; the script prints
# which it found.
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
profile_source="$repo/packaging/linux/apparmor/quietrabbit"
postinst="$repo/packaging/linux/deb/postinst"
postrm="$repo/packaging/linux/deb/postrm"
target=/etc/apparmor.d/quietrabbit
local_file=/etc/apparmor.d/local/quietrabbit
disable_link=/etc/apparmor.d/disable/quietrabbit
profiles=/sys/kernel/security/apparmor/profiles

die() {
  echo "::error::$*"
  exit 1
}

[ "${QR_THROWAWAY_HOST:-}" = 1 ] ||
  die "this changes the system; set QR_THROWAWAY_HOST=1 on a throwaway host only"
parser=$(PATH="$PATH:/usr/sbin:/sbin" command -v apparmor_parser) ||
  die "apparmor_parser is missing: the profile cannot be checked"
dpkg-query -W -f='${Status}' quiet-rabbit >/dev/null 2>&1 &&
  die "a quiet-rabbit package is already known to dpkg here"
for path in "$target" "$local_file" "$disable_link" /usr/bin/quietrabbit; do
  [ ! -e "$path" ] || die "$path already exists"
done

sh -n "$postinst"
sh -n "$postrm"
# Without root, loading nothing: the same dry run postinst makes.
"$parser" -QTK "$profile_source" || die "apparmor_parser does not accept the profile"
echo "ok   the profile parses ($("$parser" --version | sed -n 1p))"

live=no
if [ "$(cat /sys/module/apparmor/parameters/enabled 2>/dev/null)" = Y ] && sudo test -r "$profiles"; then
  live=yes
  echo "AppArmor is LIVE on this host: loaded state is asserted"
else
  echo "AppArmor is NOT live on this host: loaded state is NOT asserted"
fi

work=$(mktemp -d)
cleanup() {
  [ ! -e "$parser.qr-real" ] || sudo mv -f "$parser.qr-real" "$parser"
  sudo dpkg --purge quiet-rabbit >/dev/null 2>&1 || true
  sudo rm -f "$local_file" "$disable_link" "$target"
  rm -rf "$work"
}
trap cleanup EXIT

# build <version> <profile file>
build() {
  local tree="$work/pkg-$1"
  mkdir -p "$tree/DEBIAN" "$tree/usr/bin" "$tree/usr/lib/Quiet Rabbit/apparmor"
  printf '#!/bin/sh\nexit 0\n' >"$tree/usr/bin/quietrabbit"
  chmod 755 "$tree/usr/bin/quietrabbit"
  install -m 644 "$2" "$tree/usr/lib/Quiet Rabbit/apparmor/quietrabbit"
  printf 'Package: quiet-rabbit\nVersion: %s\nArchitecture: all\nMaintainer: ci <ci@example.invalid>\nDescription: stub\n' \
    "$1" >"$tree/DEBIAN/control"
  install -m 755 "$postinst" "$postrm" "$tree/DEBIAN/"
  dpkg-deb --root-owner-group --build "$tree" "$work/$1.deb" >/dev/null
}

sed 's/^  userns,$/  userns_qr_broken,,/' "$profile_source" >"$work/broken"
cmp -s "$work/broken" "$profile_source" && die "the broken profile was not made"
build 1.0 "$profile_source"
build 2.0 "$profile_source"
build 3.0 "$work/broken"

said=""
cases=0
# dpkg_ok <label> <dpkg arguments...>: must succeed; its output is kept.
dpkg_ok() {
  local label=$1
  shift
  said=$(sudo dpkg "$@" 2>&1) || die "$label: dpkg $1 failed: $said"
  cases=$((cases + 1))
  echo "ok   $label"
}

# lines <text>...: exactly these quiet-rabbit lines, one per argument, in order,
# each holding its text.
lines() {
  local found
  mapfile -t found < <(grep '^quiet-rabbit: ' <<<"$said" || true)
  [ "${#found[@]}" -eq "$#" ] || die "expected $# quiet-rabbit line(s), got ${#found[@]}: $said"
  local i=0 wanted
  for wanted in "$@"; do
    [[ ${found[$i]} == *"$wanted"* ]] || die "line $((i + 1)) lacks '$wanted': ${found[$i]}"
    echo "     ${found[$i]}"
    i=$((i + 1))
  done
}

# loaded <0|1>
loaded() {
  [ "$live" = yes ] || return 0
  local count
  count=$(sudo grep -c '^quietrabbit (' "$profiles" || true)
  [ "$count" = "$1" ] || die "expected $1 loaded profile(s), found $count"
}

installed_file() {
  cmp -s "$target" "$profile_source" || die "$target is not the profile"
}

no_file() {
  [ ! -e "$target" ] || die "$target should not exist"
}

nothing_left() {
  local found
  found=$(sudo find /etc/apparmor.d /var/cache/apparmor -name quietrabbit ! -path "$local_file" 2>/dev/null || true)
  [ -z "$found" ] || die "left behind: $found"
  [ ! -e "/usr/lib/Quiet Rabbit" ] || die "/usr/lib/Quiet Rabbit is left"
  loaded 0
}

if [ "$live" = yes ]; then
  good="installed and loaded"
  want=1
else
  good="installed, not loaded: AppArmor is not active here"
  want=0
fi

dpkg_ok "install" -i "$work/1.0.deb"
lines "$good"
installed_file
loaded "$want"

dpkg_ok "upgrade" -i "$work/2.0.deb"
lines "$good"
installed_file
loaded "$want"

dpkg_ok "reinstall" -i "$work/2.0.deb"
lines "$good"
loaded "$want"

sudo mkdir -p "${local_file%/*}"
echo "# kept" | sudo tee "$local_file" >/dev/null
dpkg_ok "remove" -r quiet-rabbit
lines "AppArmor profile removed"
nothing_left
dpkg_ok "purge after remove" --purge quiet-rabbit
lines "no AppArmor profile to remove"
[ "$(cat "$local_file")" = "# kept" ] || die "the administrator's local file was touched"
sudo rm -f "$local_file"

dpkg_ok "install again" -i "$work/1.0.deb"
dpkg_ok "purge of an installed package" --purge quiet-rabbit
lines "AppArmor profile removed" "no AppArmor profile to remove"
nothing_left

sudo mkdir -p "${disable_link%/*}"
sudo ln -s "$target" "$disable_link"
dpkg_ok "install, disabled by the administrator" -i "$work/1.0.deb"
lines "installed, not loaded: disabled by the administrator"
loaded 0
dpkg_ok "purge, disabled" --purge quiet-rabbit
lines "AppArmor profile removed" "no AppArmor profile to remove"
[ -L "$disable_link" ] || die "the administrator's disable link was removed"
sudo rm -f "$disable_link"

dpkg_ok "a profile the parser rejects does not fail the install" -i "$work/3.0.deb"
lines "not installed: this AppArmor does not accept it"
no_file
loaded 0
[ "$(dpkg-query -W -f='${Status}' quiet-rabbit)" = "install ok installed" ] || die "not installed"
dpkg_ok "purge after a rejected profile" --purge quiet-rabbit
nothing_left

dpkg_ok "install before a bad upgrade" -i "$work/1.0.deb"
dpkg_ok "an upgrade whose profile is rejected drops the old one" -i "$work/3.0.deb"
lines "not installed: this AppArmor does not accept it"
no_file
loaded 0
dpkg_ok "purge after the bad upgrade" --purge quiet-rabbit
nothing_left

# stand_in <body>: puts a script where the parser is; $real runs the real one.
stand_in() {
  sudo mv "$parser" "$parser.qr-real"
  printf '#!/bin/sh\nreal="%s.qr-real"\n%s\n' "$parser" "$1" | sudo tee "$parser" >/dev/null
  sudo chmod 755 "$parser"
}
restore() {
  sudo mv -f "$parser.qr-real" "$parser"
}

if [ "$live" = yes ]; then
  stand_in 'case "$1" in -r) echo "no kernel today"; exit 1 ;; esac; exec "$real" "$@"'
  dpkg_ok "a failed load does not fail the install" -i "$work/1.0.deb"
  lines "loading failed, so Cloud Chat may be unavailable: no kernel today"
  installed_file
  restore
  dpkg_ok "reinstall with the real parser" -i "$work/1.0.deb"
  loaded 1
  stand_in 'case "$1" in -R) echo "cannot unload"; exit 1 ;; esac; exec "$real" "$@"'
  dpkg_ok "a failed unload does not fail the removal" -r quiet-rabbit
  lines "it could not be unloaded and is gone after a reboot: cannot unload"
  no_file
  restore
  sudo "$parser" -R "$profile_source"
  dpkg_ok "purge after the failed unload" --purge quiet-rabbit
  nothing_left
else
  echo "note: the failed-load and failed-unload cases need a live AppArmor: NOT run"
fi

# No parser at all: only hidden, never uninstalled.
sudo mv "$parser" "$parser.qr-real"
if PATH="$PATH:/usr/sbin:/sbin" command -v apparmor_parser >/dev/null; then
  restore
  die "a second apparmor_parser is on the path; the missing-parser case cannot be made"
fi
dpkg_ok "no parser: the install succeeds" -i "$work/1.0.deb"
lines "not installed: no apparmor_parser on this system"
no_file
dpkg_ok "no parser: the purge succeeds" --purge quiet-rabbit
restore
nothing_left

echo "package scripts: $cases dpkg runs passed; AppArmor live: $live"
