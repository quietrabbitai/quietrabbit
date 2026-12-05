#!/usr/bin/env bash
# The Linux release job's SHA256SUMS: writes it and verifies it
# (items.id=1003, decisions.id=980 point 4).
#
#   release-checksums.sh write <bundle dir> <output file>
#   release-checksums.sh verify <bundle dir> <SHA256SUMS> <empty work dir> <kind>...
#   release-checksums.sh self-test   runs both on stub packages
#
# <kind> is deb, rpm or AppImage: the set this job builds (items.id=1010: the
# Debian job builds .deb and .rpm, the Ubuntu job the AppImage). verify wants
# exactly one package of each named kind and none of another, so each job's
# SHA256SUMS covers its own packages and no others.
#
# The packages are <bundle dir>/{deb,rpm,appimage}/*, found here and not taken
# from a list. Lines carry plain file names, so a user can verify in the
# download directory. `sha256sum -c` alone passes with a line missing from the
# file, so verify also compares the names.
set -euo pipefail
export LC_ALL=C
shopt -s nullglob

# The command .claude/rules/build-and-ci.md documents. verify runs it as is.
DOCUMENTED=(sha256sum -c --ignore-missing SHA256SUMS)

coreutils_version() {
  sha256sum --version | sed -n 1p
}

# Sets `packages` to every package under the bundle directory.
find_packages() {
  packages=("$1"/deb/*.deb "$1"/rpm/*.rpm "$1"/appimage/*.AppImage)
}

write() {
  local bundle=$1 out=$2 package name
  local -a packages
  find_packages "$bundle"
  [ "${#packages[@]}" -gt 0 ] || {
    echo "::error::no package under $bundle"
    return 1
  }
  : >"$out"
  for package in "${packages[@]}"; do
    name=${package##*/}
    # sha256sum escapes these, and the line would not hold the plain name.
    case $name in
    *\\* | *$'\n'*)
      echo "::error::a package name holds a backslash or newline: $name"
      return 1
      ;;
    esac
    (cd "${package%/*}" && sha256sum -- "$name") >>"$out"
  done
  cat "$out"
}

verify() {
  local bundle=$1 sums=$2 work=$3 failed=0
  shift 3
  local -a wanted_kinds=("$@")
  local -a packages found
  local -A present=() listed=()
  local package name line kind said index=0

  problem() {
    echo "PROBLEM: $*"
    failed=1
  }

  coreutils_version
  if [ "${#wanted_kinds[@]}" -eq 0 ]; then
    problem "no package kind was named"
    echo FAIL
    return 1
  fi
  for kind in "${wanted_kinds[@]}"; do
    case $kind in
    deb | rpm | AppImage) ;;
    *)
      problem "not a package kind: $kind"
      echo FAIL
      return 1
      ;;
    esac
  done
  if [ -n "$(ls -A "$work" 2>/dev/null)" ]; then
    problem "the work directory is not empty: $work"
    echo FAIL
    return 1
  fi
  if [ ! -f "$sums" ]; then
    problem "no SHA256SUMS file: $sums"
    echo FAIL
    return 1
  fi

  find_packages "$bundle"
  for kind in deb rpm AppImage; do
    found=()
    for package in "${packages[@]}"; do
      [[ $package != *."$kind" ]] || found+=("$package")
    done
    if [[ " ${wanted_kinds[*]} " == *" $kind "* ]]; then
      [ "${#found[@]}" -eq 1 ] || problem "expected one .$kind, found ${#found[@]}"
    else
      [ "${#found[@]}" -eq 0 ] || problem "unexpected .$kind in this job"
    fi
  done

  # Only the packages and SHA256SUMS, as in a download directory.
  mkdir -p "$work/all"
  cp -- "$sums" "$work/all/SHA256SUMS"
  for package in "${packages[@]}"; do
    cp -- "$package" "$work/all/"
    present[${package##*/}]=1
  done

  while IFS= read -r line || [ -n "$line" ]; do
    if [[ ! $line =~ ^[0-9a-f]{64}"  "(.+)$ ]]; then
      problem "not a checksum line: $line"
      continue
    fi
    name=${BASH_REMATCH[1]}
    [[ $name != */* ]] || problem "not a plain file name: $name"
    [ -z "${listed[$name]:-}" ] || problem "listed twice: $name"
    [ -n "${present[$name]:-}" ] || problem "listed but not a package: $name"
    listed[$name]=1
  done <"$work/all/SHA256SUMS"
  for name in "${!present[@]}"; do
    [ -n "${listed[$name]:-}" ] || problem "no line for the package: $name"
  done

  echo "== sha256sum -c --strict SHA256SUMS (all packages)"
  (cd "$work/all" && sha256sum -c --strict SHA256SUMS) 2>&1 ||
    problem "sha256sum -c failed on all packages"
  rm -rf "$work/all"

  # One download at a time: each package alone with SHA256SUMS.
  for package in "${packages[@]}"; do
    name=${package##*/}
    index=$((index + 1))
    mkdir "$work/one-$index"
    cp -- "$sums" "$work/one-$index/SHA256SUMS"
    cp -- "$package" "$work/one-$index/"
    echo "== ${DOCUMENTED[*]} (only $name)"
    if said=$(cd "$work/one-$index" && "${DOCUMENTED[@]}" 2>&1); then
      echo "$said"
      # Newer coreutils quote a name with spaces.
      grep -F -- "$name" <<<"$said" | grep -q ': OK$' ||
        problem "the documented command printed no OK line for $name"
    else
      echo "$said"
      problem "the documented command failed for $name"
    fi
    rm -rf "$work/one-$index"
  done

  if [ "$failed" -ne 0 ]; then
    echo FAIL
    return 1
  fi
  echo PASS
}

self_test() {
  local script root failures=0 cases=0
  script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
  root=$(mktemp -d)
  # shellcheck disable=SC2064 # expanded now, while root is in scope
  trap "rm -rf '$root'" EXIT
  coreutils_version

  # The names linux-dryrun-5 built.
  local deb="Quiet Rabbit_0.1.0_amd64.deb" rpm="Quiet Rabbit-0.1.0-1.x86_64.rpm"
  local image="Quiet Rabbit_0.1.0_amd64.AppImage"
  local bundle sums hash

  # fresh: a new stub bundle and its SHA256SUMS, written by `write`.
  fresh() {
    local dir
    dir=$(mktemp -d "$root/case.XXXXXX")
    bundle="$dir/bundle"
    sums="$dir/SHA256SUMS"
    mkdir -p "$bundle/deb" "$bundle/rpm" "$bundle/appimage"
    echo "deb stub" >"$bundle/deb/$deb"
    echo "rpm stub" >"$bundle/rpm/$rpm"
    echo "appimage stub" >"$bundle/appimage/$image"
    bash "$script" write "$bundle" "$sums" >/dev/null
  }

  # expect <label> <text wanted, or "" to pass> <command...>
  expect() {
    local label=$1 wanted=$2 said status=0
    shift 2
    said=$("$@" 2>&1) || status=$?
    cases=$((cases + 1))
    if { [ -z "$wanted" ] && [ "$status" -eq 0 ]; } ||
      { [ -n "$wanted" ] && [ "$status" -ne 0 ] && [[ $said == *"$wanted"* ]]; }; then
      echo "ok   $label"
    else
      echo "FAIL $label (exit $status): $said"
      failures=$((failures + 1))
    fi
  }
  # checked [kind...]: verify of the current stubs, for all three by default.
  checked() {
    [ $# -gt 0 ] || set -- deb rpm AppImage
    bash "$script" verify "$bundle" "$sums" "${sums%/*}/work" "$@"
  }
  # refused <label> <text wanted>: verify of the current stubs must fail.
  refused() {
    expect "$1" "$2" checked
  }

  fresh
  expect "three good packages pass" "" checked
  said=$(checked 2>&1) || true
  expect "the documented command ran on each package alone" "" \
    test "$(grep -c "^== ${DOCUMENTED[*]} (only " <<<"$said")" -eq 3
  expect "the lines hold plain names" "" \
    test "$(cut -c67- "$sums")" = "$(printf '%s\n' "$deb" "$rpm" "$image")"

  fresh
  printf x >>"$bundle/deb/$deb"
  refused "a byte appended" "sha256sum -c failed"
  fresh
  printf X | dd of="$bundle/rpm/$rpm" bs=1 count=1 conv=notrunc status=none
  refused "a byte changed, same size" "sha256sum -c failed"
  fresh
  printf x >>"$bundle/appimage/$image"
  refused "the documented command catches a corrupt package" \
    "the documented command failed for $image"
  fresh
  mv "$bundle/deb/$deb" "$bundle/deb/Quiet.Rabbit_0.1.0_amd64.deb"
  refused "a renamed package" "no line for the package: Quiet.Rabbit_0.1.0_amd64.deb"
  fresh
  sed -i '/\.rpm$/d' "$sums"
  refused "a line removed" "no line for the package: $rpm"
  fresh
  hash=$(cut -c1-64 "$sums" | sed -n 1p)
  echo "$hash  other.deb" >>"$sums"
  refused "an extra line" "listed but not a package: other.deb"
  fresh
  sed -i '1p' "$sums"
  refused "a duplicate line" "listed twice: $deb"
  fresh
  sed -i "s|  $deb\$|  deb/$deb|" "$sums"
  refused "a path in a name" "not a plain file name: deb/$deb"
  fresh
  rm "$bundle/appimage/$image"
  sed -i '/\.AppImage$/d' "$sums"
  refused "a package kind absent" "expected one .AppImage, found 0"
  fresh
  echo "second" >"$bundle/deb/second.deb"
  bash "$script" write "$bundle" "$sums" >/dev/null
  refused "two of one kind" "expected one .deb, found 2"
  fresh
  echo "not a checksum" >>"$sums"
  refused "a malformed line" "not a checksum line"
  fresh
  : >"$sums"
  refused "an empty file" "no line for the package"
  fresh
  rm "$bundle/appimage/$image"
  bash "$script" write "$bundle" "$sums" >/dev/null
  expect "a .deb and .rpm job passes" "" checked deb rpm
  expect "and its packages are not an AppImage job's" "unexpected .deb" checked AppImage
  fresh
  expect "an AppImage in the .deb and .rpm job fails" "unexpected .AppImage" checked deb rpm
  expect "an unknown kind is refused" "not a package kind" checked deb tar
  expect "no kind is refused" "no package kind" \
    bash "$script" verify "$bundle" "$sums" "${sums%/*}/work"
  fresh
  rm "$sums"
  refused "no file" "no SHA256SUMS file"
  fresh
  mkdir "${sums%/*}/work"
  touch "${sums%/*}/work/left-over"
  refused "a work directory that is not empty" "not empty"
  fresh
  echo "slash" >"$bundle/deb/a\\b.deb"
  expect "write refuses a backslash in a name" "backslash or newline" \
    bash "$script" write "$bundle" "$sums"
  expect "write refuses an empty bundle" "no package under" \
    bash "$script" write "$root/nothing" "$root/sums"

  echo "self-test: $cases cases, $failures failure(s)"
  [ "$failures" -eq 0 ]
}

usage() {
  echo "usage: $0 write <bundle> <out> | verify <bundle> <sums> <work> <kind>... | self-test" >&2
  exit 2
}

case "${1:-}" in
write)
  [ $# -eq 3 ] || usage
  write "$2" "$3"
  ;;
verify)
  [ $# -ge 4 ] || usage
  shift
  verify "$@"
  ;;
self-test) self_test ;;
*) usage ;;
esac
