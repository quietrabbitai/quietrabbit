#!/usr/bin/env bash
# The Linux release workflow's last word (items.id=1010): every leg passed and
# all three formats exist, the .deb and .rpm from debian:12 and the AppImage
# from ubuntu:24.04. It reads job results and report files only, never a
# package.
#
#   release-gate.sh check <reports dir>   needs PACKAGES_RESULT, the result of
#                                         the matrix job; <reports dir> holds one
#                                         folder per leg, named as its artifact
#   release-gate.sh self-test
#
# How "all three formats exist" is known: each package leg writes SHA256SUMS.<leg>
# from the package files it built, and release-checksums.sh verify, in that leg,
# required exactly its own kinds and none other. Here the fragments' names must
# be one .deb and one .rpm (deb-rpm), one .AppImage (appimage), and each leg's
# verification report must end in PASS.
set -euo pipefail
export LC_ALL=C

check() {
  local root=$1 failed=0 leg dir sums ends names
  problem() {
    echo "::error::$*"
    failed=1
  }

  [ "${PACKAGES_RESULT:-}" = success ] ||
    problem "not every leg passed: the matrix job's result is '${PACKAGES_RESULT:-}'"

  for leg in deb-rpm:'.deb .rpm' appimage:'.AppImage'; do
    ends=${leg#*:}
    leg=${leg%%:*}
    dir=$root/linux-release-reports-$leg
    sums=$dir/SHA256SUMS.$leg
    if [ ! -f "$sums" ]; then
      problem "$leg: no SHA256SUMS.$leg"
      continue
    fi
    names=$(sed -n 's/^[0-9a-f]\{64\}  .*\(\.[A-Za-z]*\)$/\1/p' "$sums" | sort -f | tr '\n' ' ')
    [ "$names" = "$ends " ] && [ "$(grep -c '' "$sums")" -eq "$(wc -w <<<"$ends")" ] ||
      problem "$leg: SHA256SUMS.$leg must list exactly $ends, lists: ${names:-nothing}"
    [ "$(tail -n 1 "$dir/check-sha256sums.txt" 2>/dev/null)" = PASS ] ||
      problem "$leg: the checksum verification did not pass"
  done

  # The evidence that the AppImage was built on ubuntu:24.04: the WebKitGTK
  # inside it is that release's (the line is written only when the build ids of
  # the bundled and the installed library agree).
  grep -qE '^bundled-webkit 2\.[0-9.]+-0ubuntu0\.24\.04\.[0-9]+ build-id [0-9a-f]+$' \
    "$root/linux-release-reports-appimage/versions.txt" 2>/dev/null ||
    problem "appimage: no ubuntu:24.04 WebKitGTK recorded in versions.txt"

  dir=$root/linux-release-reports-tests
  local report
  for report in release-tests release-sqlcipher_linkage release-migration_on_disk_encrypted; do
    grep -qE '^test result: ok\. [1-9][0-9]* passed' "$dir/$report.txt" 2>/dev/null ||
      problem "tests: no passing run in $report.txt"
  done

  [ "$failed" -eq 0 ] || return 1
  echo "all legs passed: .deb and .rpm from debian:12, AppImage from ubuntu:24.04"
}

self_test() {
  local script root failures=0 cases=0 dir hash
  script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
  root=$(mktemp -d)
  # shellcheck disable=SC2064 # expanded now, while root is in scope
  trap "rm -rf '${root:?}'" EXIT
  hash=$(printf '0%.0s' {1..64})

  fresh() {
    dir=$(mktemp -d "$root/case.XXXXXX")
    local leg r
    for leg in deb-rpm appimage tests; do
      mkdir "$dir/linux-release-reports-$leg"
    done
    printf '%s  %s\n' "$hash" "Quiet Rabbit_1_amd64.deb" "$hash" "Quiet Rabbit-1.x86_64.rpm" \
      >"$dir/linux-release-reports-deb-rpm/SHA256SUMS.deb-rpm"
    printf '%s  %s\n' "$hash" "Quiet Rabbit_1_amd64.AppImage" \
      >"$dir/linux-release-reports-appimage/SHA256SUMS.appimage"
    for leg in deb-rpm appimage; do
      echo PASS >"$dir/linux-release-reports-$leg/check-sha256sums.txt"
    done
    echo "bundled-webkit 2.52.6-0ubuntu0.24.04.2 build-id abc123" \
      >"$dir/linux-release-reports-appimage/versions.txt"
    for r in release-tests release-sqlcipher_linkage release-migration_on_disk_encrypted; do
      echo "test result: ok. 4 passed; 0 failed" >"$dir/linux-release-reports-tests/$r.txt"
    done
  }
  # expect <label> <text wanted, or "" to pass> [job result]
  expect() {
    local label=$1 wanted=$2 said status=0
    said=$(PACKAGES_RESULT=${3-success} bash "$script" check "$dir" 2>&1) || status=$?
    cases=$((cases + 1))
    if { [ -z "$wanted" ] && [ "$status" -eq 0 ]; } ||
      { [ -n "$wanted" ] && [ "$status" -ne 0 ] && [[ $said == *"$wanted"* ]]; }; then
      echo "ok   $label"
    else
      echo "FAIL $label (exit $status): $said"
      failures=$((failures + 1))
    fi
  }

  fresh
  expect "complete reports pass" ""
  expect "a failed leg fails" "not every leg passed" failure
  expect "a skipped matrix job fails" "not every leg passed" skipped
  expect "no result fails" "not every leg passed" ""
  fresh
  rm -r "${dir:?}/linux-release-reports-appimage"
  expect "no AppImage reports" "appimage: no SHA256SUMS.appimage"
  fresh
  sed -i '/\.rpm$/d' "$dir/linux-release-reports-deb-rpm/SHA256SUMS.deb-rpm"
  expect "no .rpm" "must list exactly .deb .rpm"
  fresh
  printf '%s  x.AppImage\n' "$hash" >>"$dir/linux-release-reports-deb-rpm/SHA256SUMS.deb-rpm"
  expect "an AppImage from the debian job" "must list exactly .deb .rpm"
  fresh
  echo "not a line" >>"$dir/linux-release-reports-appimage/SHA256SUMS.appimage"
  expect "an extra line" "must list exactly .AppImage"
  fresh
  echo FAIL >>"$dir/linux-release-reports-appimage/check-sha256sums.txt"
  expect "a failed checksum verification" "appimage: the checksum verification"
  fresh
  echo "bundled-webkit 2.50.6-1~deb12u2 build-id abc123" \
    >"$dir/linux-release-reports-appimage/versions.txt"
  expect "Debian's WebKitGTK in the AppImage" "no ubuntu:24.04 WebKitGTK"
  fresh
  echo "test result: ok. 0 passed; 0 failed" >"$dir/linux-release-reports-tests/release-tests.txt"
  expect "release tests that ran nothing" "no passing run in release-tests.txt"
  fresh
  rm "$dir/linux-release-reports-tests/release-sqlcipher_linkage.txt"
  expect "a missing test report" "release-sqlcipher_linkage.txt"

  echo "self-test: $cases cases, $failures failure(s)"
  [ "$failures" -eq 0 ]
}

case "${1:-}" in
check)
  [ $# -eq 2 ] || exit 2
  check "$2"
  ;;
self-test) self_test ;;
*)
  echo "usage: $0 check <reports dir> | self-test" >&2
  exit 2
  ;;
esac
