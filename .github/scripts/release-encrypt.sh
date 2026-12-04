#!/usr/bin/env bash
# Encrypts a dry run's three packages for upload (items.id=985, decisions.id=980
# addenda (i) and (ii)). The repo is public and its workflow artifacts can be
# downloaded by any signed-in GitHub user, so no plaintext package leaves the
# job. age hides the content; it does NOT show who made a file, so whoever
# decrypts still checks SHA256SUMS from the run itself.
#
#   release-encrypt.sh encrypt <bundle dir> <SHA256SUMS> <recipient file> <out dir>
#   release-encrypt.sh self-test   round trip with a key made for the test
#
# <out dir> must not exist. It appears only when all three packages are
# encrypted, holding *.age and SHA256SUMS; any failure leaves nothing.
#
# Removed when items.id=987 publishes real release artifacts.
set -euo pipefail
export LC_ALL=C
shopt -s nullglob

# A classic X25519 recipient: Debian 12's age 1.1.1 knows no other native kind.
RECIPIENT_PATTERN='^age1[023456789acdefghjklmnpqrstuvwxyz]{58}$'

refuse() {
  echo "::error::$*"
  exit 1
}

# A subshell, so that the trap removes the staging directory on every exit.
encrypt() (
  bundle=$1 sums=$2 recipient_file=$3 out=$4
  command -v age >/dev/null || refuse "age is not installed"
  [ -f "$recipient_file" ] || refuse "no recipient file: $recipient_file"
  mapfile -t lines <"$recipient_file"
  [ "${#lines[@]}" -eq 1 ] || refuse "the recipient file must hold exactly one line"
  [[ ${lines[0]} =~ $RECIPIENT_PATTERN ]] || refuse "not a classic age recipient"
  [ -f "$sums" ] || refuse "no SHA256SUMS file: $sums"
  [ ! -e "$out" ] || refuse "the output directory exists: $out"

  packages=()
  for kind in deb:deb rpm:rpm appimage:AppImage; do
    found=("$bundle/${kind%:*}"/*."${kind#*:}")
    [ "${#found[@]}" -eq 1 ] || refuse "expected one .${kind#*:}, found ${#found[@]}"
    packages+=("${found[0]}")
  done

  staging=$(mktemp -d "$out.staging.XXXXXX")
  trap 'rm -rf "${staging:?}"' EXIT
  age --version
  for package in "${packages[@]}"; do
    name=${package##*/}
    target=$staging/$name.age
    age -r "${lines[0]}" -o "$target" "$package" || refuse "age failed on $name"
    # What is uploaded must be an age file for one X25519 recipient.
    header=$(head -c 4096 "$target" | tr -d '\0' | sed -n '/^--- /q;p')
    [ "${header%%$'\n'*}" = "age-encryption.org/v1" ] || refuse "not an age file: $name.age"
    { [ "$(grep -c '^-> ' <<<"$header")" -eq 1 ] && grep -q '^-> X25519 ' <<<"$header"; } ||
      refuse "not encrypted to one X25519 recipient: $name.age"
    echo "encrypted $name.age"
  done
  cp -- "$sums" "$staging/SHA256SUMS"
  mv -T -- "$staging" "$out"
)

# The paths linux-release.yml uploads, one per line.
upload_paths() {
  awk '
    function indent(s) { match(s, /^ */); return RLENGTH }
    /uses: actions\/upload-artifact@/ { upload = 1; next }
    block && NF && indent($0) > depth { sub(/^ +/, ""); print; next }
    { block = 0 }
    upload && /^ +path:/ {
      depth = indent($0); value = $0; sub(/^ +path: */, "", value)
      if (value == "|") block = 1; else print value
      upload = 0
    }
  ' "$1"
}

self_test() {
  local script repo root failures=0 cases=0
  script=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
  repo=$(cd "$(dirname "$0")/../.." && pwd)
  root=$(mktemp -d)
  # shellcheck disable=SC2064 # expanded now, while root is in scope
  trap "rm -rf '${root:?}'" EXIT
  age --version

  # A key made here and thrown away with $root. Newer age may default to
  # another key kind; 1.1.1 has no -pq flag.
  throwaway_key() {
    age-keygen -pq=false -o "$1" 2>/dev/null || age-keygen -o "$1" 2>/dev/null
  }
  throwaway_key "$root/key"
  throwaway_key "$root/other-key"
  age-keygen -y "$root/key" >"$root/recipient"

  local deb="Quiet Rabbit_0.1.0_amd64.deb" rpm="Quiet Rabbit-0.1.0-1.x86_64.rpm"
  local image="Quiet Rabbit_0.1.0_amd64.AppImage"
  local marker="plaintext-package-marker"
  local dir bundle sums out

  # fresh: new stub packages, their SHA256SUMS and an unused output path.
  fresh() {
    dir=$(mktemp -d "$root/case.XXXXXX")
    bundle="$dir/bundle" sums="$dir/SHA256SUMS" out="$dir/encrypted"
    mkdir -p "$bundle/deb" "$bundle/rpm" "$bundle/appimage"
    echo "$marker deb" >"$bundle/deb/$deb"
    echo "$marker rpm" >"$bundle/rpm/$rpm"
    echo "$marker appimage" >"$bundle/appimage/$image"
    bash "$repo/.github/scripts/release-checksums.sh" write "$bundle" "$sums" >/dev/null
  }

  # expect <label> <command...>
  expect() {
    local label=$1 said status=0
    shift
    said=$("$@" 2>&1) || status=$?
    cases=$((cases + 1))
    if [ "$status" -eq 0 ]; then
      echo "ok   $label"
    else
      echo "FAIL $label (exit $status): $said"
      failures=$((failures + 1))
    fi
  }
  # refused <label> <text wanted> [recipient file]: encrypt must fail with that
  # text and leave neither the output directory nor a staging directory.
  refused() {
    local label=$1 wanted=$2 recipient=${3:-$root/recipient} said status=0
    local -a left
    said=$(bash "$script" encrypt "$bundle" "$sums" "$recipient" "$out" 2>&1) || status=$?
    cases=$((cases + 1))
    left=("$dir"/encrypted*)
    if [ "$status" -ne 0 ] && [[ $said == *"$wanted"* ]] && [ "${#left[@]}" -eq 0 ]; then
      echo "ok   $label"
    else
      echo "FAIL $label (exit $status, left: ${left[*]}): $said"
      failures=$((failures + 1))
    fi
  }

  round_trip() {
    local name
    bash "$script" encrypt "$bundle" "$sums" "$root/recipient" "$out" || return 1
    [ "$(ls -A "$out")" = "$(printf '%s\n' "$rpm.age" "$image.age" "$deb.age" SHA256SUMS | sort)" ] ||
      return 1
    ! grep -r -a -q -- "$marker" "$out" || return 1
    mkdir "$dir/plain"
    for name in "$deb" "$rpm" "$image"; do
      age -d -i "$root/key" -o "$dir/plain/$name" "$out/$name.age" || return 1
    done
    cp -- "$out/SHA256SUMS" "$dir/plain/"
    (cd "$dir/plain" && sha256sum -c --strict SHA256SUMS)
  }
  other_key_fails() {
    ! age -d -i "$root/other-key" -o "$dir/other" "$out/$deb.age"
  }
  existing_output_refused() {
    ! bash "$script" encrypt "$bundle" "$sums" "$root/recipient" "$out"
  }
  fresh
  expect "round trip: only ciphertext and SHA256SUMS, and the sums verify" round_trip
  expect "another key cannot decrypt" other_key_fails
  expect "an existing output directory is refused" existing_output_refused

  fresh
  refused "no recipient file" "no recipient file" "$dir/absent"
  : >"$dir/recipient"
  refused "an empty recipient file" "exactly one line" "$dir/recipient"
  cat "$root/recipient" "$root/recipient" >"$dir/recipient"
  refused "two recipients" "exactly one line" "$dir/recipient"
  grep '^AGE-SECRET-KEY-' "$root/key" >"$dir/recipient"
  refused "a secret key as the recipient" "not a classic age recipient" "$dir/recipient"
  printf 'age1pq1%s\n' "$(printf 'q%.0s' {1..1900})" >"$dir/recipient"
  refused "a post-quantum recipient" "not a classic age recipient" "$dir/recipient"
  printf 'age1%s\n' "$(printf 'q%.0s' {1..58})" >"$dir/recipient"
  refused "a recipient with a bad checksum" "age failed" "$dir/recipient"
  local kind
  for kind in "deb/$deb" "rpm/$rpm" "appimage/$image"; do
    fresh
    rm "${bundle:?}/${kind:?}"
    refused "no ${kind%/*} package" "found 0"
  done
  fresh
  rm "${sums:?}"
  refused "no SHA256SUMS" "no SHA256SUMS"

  # Stand-ins for age on PATH: one dies part way, one writes plaintext. Both
  # are called as: age -r <recipient> -o <target> <package>
  local real_path=$PATH
  fresh
  mkdir "$dir/bin"
  cat >"$dir/bin/age" <<'STUB'
#!/usr/bin/env bash
[ "$1" = --version ] && exit 0
case $5 in *.rpm) echo partial >"$4"; exit 1 ;; esac
printf 'age-encryption.org/v1\n-> X25519 stub\nstub\n--- stub\n' >"$4"
STUB
  chmod +x "$dir/bin/age"
  PATH="$dir/bin:$real_path"
  refused "age fails on the second package" "age failed"
  printf '#!/usr/bin/env bash\n[ "$1" = --version ] || cp "$5" "$4"\n' >"$dir/bin/age"
  refused "age writes plaintext" "not an age file"
  PATH=$real_path

  # The committed recipient: this script and age both accept it. It is public,
  # so encrypting a stub to it needs no secret.
  fresh
  expect "the committed recipient is accepted" \
    bash "$script" encrypt "$bundle" "$sums" "$repo/.github/pass-b-recipient.txt" "$out"

  # No package path may ever be added to an upload.
  local wanted workflow="$repo/.github/workflows/linux-release.yml"
  wanted=$(printf '%s\n' '${{ env.REPORTS }}' '${{ env.WORK }}/encrypted/*.age' \
    '${{ env.WORK }}/encrypted/SHA256SUMS')
  expect "linux-release.yml uploads only reports and ciphertext" \
    test "$(upload_paths "$workflow")" = "$wanted"
  sed 's|encrypted/\*\.age|encrypted/*|' "$workflow" >"$dir/wider.yml"
  expect "a wider upload path would be seen" \
    test "$(upload_paths "$dir/wider.yml")" != "$wanted"

  echo "self-test: $cases cases, $failures failure(s)"
  [ "$failures" -eq 0 ]
}

usage() {
  echo "usage: $0 encrypt <bundle> <sums> <recipient file> <out dir> | self-test" >&2
  exit 2
}

case "${1:-}" in
encrypt)
  [ $# -eq 5 ] || usage
  encrypt "$2" "$3" "$4" "$5"
  ;;
self-test) self_test ;;
*) usage ;;
esac
