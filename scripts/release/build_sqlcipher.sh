#!/usr/bin/env bash
# THE ONLY HOME of the SQLCipher recipe and of the OpenSSL pin (items.id=1001,
# decisions.id=983). The test jobs (.github/workflows/tauri-ci.yml) and the
# release job (linux-release.yml) call it; change a version or a flag HERE.
# The CI caches are keyed on a hash of this file.
#
#   build_sqlcipher.sh --shared <new or empty prefix directory>
#       SQLCipher with FTS5 as a shared library against the system's libcrypto,
#       installed as libsqlite3.so. For the test jobs.
#   build_sqlcipher.sh --static <new or empty prefix directory>
#       The pinned OpenSSL, built static, then SQLCipher with FTS5 as
#       lib/libsqlcipher.a compiled against it. No shared library of either.
#       On Windows (Git Bash inside an MSVC x64 environment) the same pins give
#       lib/sqlcipher.lib and openssl/lib/libcrypto.lib (items.id=1046).
#       On macOS (items.id=700) the same pins give lib/libsqlcipher.a and
#       openssl/lib/libcrypto.a for the architecture this runs on, with OpenSSL
#       as the crypto provider (decisions.id=995 point 3), not CommonCrypto. One
#       build per architecture: run it on an arm64 Mac and on an Intel Mac.
#   build_sqlcipher.sh --print-openssl-version
#       For scripts/release/check_openssl_current.py.
#   build_sqlcipher.sh --verify-openssl <tarball> <signature>
#       Only the two checks --static makes on the tarball: hash and signature.
#   build_sqlcipher.sh --self-test-openssl-signature
#       The signature check against keys made for the test. Needs gpg.
#
# QR_KEEP_PROBE_DIR=<directory> keeps the probe binary and probe.c there (not
# Windows), for the CI job that measures what a macOS binary exports.
#
# Either build writes <prefix>/build.env: the KEY=VALUE lines a cargo build
# needs to use it (append them to $GITHUB_ENV).
#
# The SQLCipher commit and the OpenSSL hash and signing key are what is trusted,
# so SQLCIPHER_CLONE_URL may name another copy of the repository, and
# OPENSSL_TARBALL and OPENSSL_SIGNATURE files already on disk (they are checked
# all the same).
#
# Needs git, a C compiler, make, pkg-config; --shared also the OpenSSL headers;
# --static also perl, curl, gpg and readelf.
# --static on Windows needs git, cl, lib, nmake and dumpbin, a Windows Perl,
# curl and gpg, and fetches the pinned NASM. No --shared there.
# --static on macOS needs the Xcode command line tools (cc, make, lipo), perl,
# curl and gpg (not part of macOS: install it; the OpenSSL signature check stops
# the build without it, and is never skipped). No --shared there. bash 4 or newer.
set -euo pipefail

WINDOWS=
MACOS=
case "$(uname -s)" in
MINGW* | MSYS*) WINDOWS=1 ;;
Darwin) MACOS=1 ;;
esac

# THE PIN for CI and release builds (decisions.id=995; 4.21.0 is SQLite 3.54.1).
# A development machine may be older and need not match: SQL must run on both,
# and a SQL change counts only once it is green in CI (decisions.id=924).
# tests/sqlcipher_linkage.rs opens databases that older versions wrote. Debian 12
# ships 3.4.1 and Ubuntu 24.04's package has no FTS5, which outputs_001.sql needs.
SQLCIPHER_VERSION=4.21.0
SQLCIPHER_COMMIT=367f8d64f4252a7c1dd478a56ebe4b31c66b1867 # the commit tag v4.21.0 names
SQLCIPHER_URL=${SQLCIPHER_CLONE_URL:-https://github.com/sqlcipher/sqlcipher.git}

# OpenSSL 3.5 is the LTS line (supported until 2030-04-08).
# 3.5.10, released 2026-12-01 (the GitHub release's published date):
#   https://github.com/openssl/openssl/releases/tag/openssl-3.5.10
# The SHA-256 below is the one that release publishes as
# openssl-3.5.10.tar.gz.sha256 (read 2026-12-04). No announcement text was read
# for this version.
# THE REBUILD TRIGGER (decisions.id=983 point 3): the release job runs
# check_openssl_current.py, which fails when this is not the newest 3.5.x. To
# move: take the new version and hash from its release, run --verify-openssl on
# the new tarball and its .asc, and update this note.
OPENSSL_VERSION=3.5.10
OPENSSL_SHA256=809c73022dfbda5dc7c6c6908cb838d59cbbace61c02f4e6b5cbf0b3c456ca03
OPENSSL_URL=https://github.com/openssl/openssl/releases/download/openssl-$OPENSSL_VERSION/openssl-$OPENSSL_VERSION.tar.gz

# THE SIGNING KEY (items.id=645): the primary key's fingerprint, as
# https://openssl-library.org/source/ states it (read 2026-12-06), and that one
# public key beside this script, exported from
# https://openssl-library.org/source/pubkeys.asc. Releases are signed by a
# one-year subkey (the one in the file expires 2027-05-26). When a release is
# signed by a newer subkey the check fails: export the key again from that page
# and compare the fingerprint, which stays this one until 2031-05-26.
OPENSSL_KEY_FINGERPRINT=B146647E45A7B33947AB226B2A2C87D161692D40
OPENSSL_KEY_FILE=$(cd "$(dirname "$0")" && pwd)/openssl-release-key.asc

# no-autoload-config (items.id=1048): OpenSSL loads no openssl.cnf on its own,
# neither the one in the compiled openssldir nor the one OPENSSL_CONF names, so
# no file on the machine changes how the shipped app behaves. no-engine: no
# engine, so no engine section in a config could load code either. The probe
# fails the build if the headers lack either option, and runs with a config that
# would make SHA-256 unavailable if it were read. no-dso (no dynamic loading at
# all) is not used: it was not ruled.
#
# The directories below are the second layer. Compiled into libcrypto: where it
# looks for openssl.cnf (openssldir) and for modules (under prefix). Only root
# can create /nonexistent and it normally does not exist. The files are staged
# with DESTDIR, so no build machine path is compiled in as a place to look.
# HTTPS certificates do not come from here: native-tls finds the system's.
#
# Windows (items.id=1046) has no such directory at the top of a drive: any user
# can normally create C:\nonexistent and put an openssl.cnf there, and where
# Windows is not on C: any user can create C:\Program Files too (items.id=1048).
# Otherwise only an administrator can create a folder in Program Files.
# Registry lookups need -DOSSL_WINCTX, which is not passed; the probe checks
# that and each path. The Windows probe also plants an openssl.cnf in the
# compiled folder and must not be affected by it.
OPENSSL_PREFIX=/nonexistent/quietrabbit-openssl
[ -z "$WINDOWS" ] || OPENSSL_PREFIX='C:/Program Files/QuietRabbit-nonexistent/openssl'
OPENSSL_DIR_COMPILED=$OPENSSL_PREFIX/ssl
OPENSSL_CONFIGURE=(no-shared no-module no-tests no-autoload-config no-engine
  "--prefix=$OPENSSL_PREFIX" "--openssldir=$OPENSSL_DIR_COMPILED" --libdir=lib)

# -- macOS only (items.id=700) -----------------------------------------------
# The oldest macOS the objects may need. Every object of this prefix and the app
# are built for it: build.env hands it to cargo as MACOSX_DEPLOYMENT_TARGET, so
# the linker finds no object built for a newer system. 14.0 is Jason's decision
# (2026-12-19, to be recorded as decisions.id=1004): Ollama's GPU use on macOS
# needs 14 (items.id=701). Nothing read so far needs more: Tauri's own default is
# 10.13 and the CEF wrapper targets 12.0. Raising it reopens that decision.
MACOS_MIN_VERSION=14.0
# OpenSSL's own name for the build machine's architecture. Nothing is
# cross-compiled; an architecture that is neither is refused.
macos_openssl_target() {
  case "$(uname -m)" in
  arm64) echo darwin64-arm64-cc ;;
  x86_64) echo darwin64-x86_64-cc ;;
  *) die "unsupported macOS architecture '$(uname -m)'" ;;
  esac
}
# Every archive named holds exactly this machine's architecture.
macos_check_arch() {
  local archive arch
  for archive in "$@"; do
    arch=$(lipo -archs "$archive") || die "lipo cannot read $archive"
    [ "$arch" = "$(uname -m)" ] || die "$archive holds '$arch', not $(uname -m): one build per architecture"
  done
}

# The flags mirror Debian's own sqlcipher packaging (debian/rules), so the
# library exposes the symbols sqlx-sqlite links against (column metadata,
# unlock notify), translated to this version's ./configure options.
# SQLITE_EXTRA_INIT_MUTEXED runs SQLCipher's initialization before another
# thread can see SQLite as initialized (the race of decisions.id=914); upstream
# still requires SQLITE_EXTRA_INIT beside it.
SQLCIPHER_CONFIGURE=(--with-tempstore=yes --fts3 --fts4 --fts5 --rtree --update-limit
  --column-metadata --disable-tcl)
SQLCIPHER_DEFINES=(
  SQLITE_HAS_CODEC
  SQLITE_EXTRA_INIT=sqlcipher_extra_init
  SQLITE_EXTRA_INIT_MUTEXED=sqlcipher_extra_init
  SQLITE_EXTRA_SHUTDOWN=sqlcipher_extra_shutdown
  SQLITE_SECURE_DELETE
  SQLITE_ENABLE_UNLOCK_NOTIFY
  SQLITE_SOUNDEX=1
  SQLITE_OMIT_LOOKASIDE=1
  SQLITE_MAX_SCHEMA_RETRY=25
  HAVE_USLEEP=1
)
SQLCIPHER_CFLAGS="-fno-strict-aliasing$(printf ' -D%s' "${SQLCIPHER_DEFINES[@]}")"

# Windows has no ./configure, so what SQLCIPHER_CONFIGURE adds on Linux is
# named here, as the release job's compile line shows it (run 47987892452).
# Change the two together.
SQLCIPHER_CONFIGURED_DEFINES=(
  SQLITE_TEMP_STORE=2
  SQLITE_THREADSAFE=1
  SQLITE_ENABLE_COLUMN_METADATA
  SQLITE_ENABLE_FTS3
  SQLITE_ENABLE_FTS4
  SQLITE_ENABLE_FTS5
  SQLITE_ENABLE_RTREE
  SQLITE_ENABLE_UPDATE_DELETE_LIMIT
  SQLITE_ENABLE_MATH_FUNCTIONS
  SQLITE_ENABLE_PERCENTILE
)

# -- Windows only (items.id=1046) --------------------------------------------
# NASM assembles OpenSSL there. nasm.us publishes no checksum or signature, so
# this hash is trusted on first use (computed 2026-12-13 on a GitHub runner).
NASM_VERSION=3.02
NASM_SHA256=161d0bfaff53c2f9e9f3e69fd0672323ebabafd1268976a5cec11be92a19aee7
NASM_URL=https://www.nasm.us/pub/nasm/releasebuilds/$NASM_VERSION/win64/nasm-$NASM_VERSION-win64.zip
# What a static libcrypto needs from Windows. build_gate::windows_crypto_link_lines
# names the same libraries for the app; tests/build_gate.rs compares them.
WINDOWS_CRYPTO_LIBS=(ws2_32 gdi32 advapi32 crypt32 user32)

die() {
  echo "error: $*" >&2
  exit 1
}
# One build per architecture, on that architecture (items.id=700).
ncpus() {
  if [ -n "$MACOS" ]; then sysctl -n hw.ncpu; else nproc; fi
}
# sha256_of <file>: macOS has shasum, not sha256sum.
sha256_of() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | cut -d' ' -f1
  else
    shasum -a 256 "$1" | cut -d' ' -f1
  fi
}
usage() {
  die "usage: $0 --shared|--static <new or empty prefix directory> | --print-openssl-version |
       --verify-openssl <tarball> <signature> | --self-test-openssl-signature"
}

# --- Is this the pinned tarball, signed by the pinned key? -------------------

verify_openssl_hash() {
  [ "$(sha256_of "$1")" = "$OPENSSL_SHA256" ] ||
    die "the OpenSSL tarball's SHA-256 is $(sha256_of "$1"), expected $OPENSSL_SHA256"
}

# verify_signature <file> <signature> <public key file> <primary fingerprint>
#                  <scratch directory>
# In a keyring of its own, so that no key of this machine's counts. An EXPIRED
# SIGNING SUBKEY is accepted: the SHA-256 above still fixes the bytes, and the
# subkeys last a year, so a pin would otherwise stop building with nothing
# changed. A bad, unknown or revoked one is not, nor an expired primary key.
verify_signature() {
  local home status signer primary
  command -v gpg >/dev/null || die "gpg is needed to check the OpenSSL signature"
  [ -s "$2" ] || die "no signature at $2"
  home=$(mktemp -d "$5/gnupg.XXXXXX")
  gpg --homedir "$home" --batch --no-autostart --quiet --import "$3" 2>/dev/null ||
    die "cannot import the public key $3"
  # The status lines decide, not the exit status: gpg's says nothing about
  # which key signed.
  status=$(gpg --homedir "$home" --batch --no-autostart --status-fd 1 \
    --verify "$2" "$1" 2>/dev/null) || true
  if grep -qE '^\[GNUPG:\] (BADSIG|ERRSIG|EXPSIG|REVKEYSIG) ' <<<"$status"; then
    die "the signature on $1 is bad, expired, by a revoked key or by an unknown one:
$status"
  fi
  grep -qE '^\[GNUPG:\] (GOODSIG|EXPKEYSIG) ' <<<"$status" ||
    die "no good signature on $1:
$status"
  # VALIDSIG's last field is the primary key's fingerprint.
  signer=$(awk '$2 == "VALIDSIG" { print $NF }' <<<"$status")
  [ "$signer" = "$4" ] || die "$1 is signed by '$signer', expected $4"
  primary=$(gpg --homedir "$home" --batch --no-autostart --with-colons --list-keys "$4" 2>/dev/null |
    awk -F: '$1 == "pub" { print $2 }')
  [[ $primary != [er] ]] || die "the signing key $4 has expired or is revoked"
  echo "signature good, by $4"
}

self_test_signature() {
  local root keys failures=0 cases=0
  command -v gpg >/dev/null || die "gpg is needed for this self-test"
  root=$(mktemp -d)
  keys="$root/maker"
  mkdir -m 700 "$keys"
  # shellcheck disable=SC2064 # expanded now, while root is in scope
  trap "gpgconf --homedir '$keys' --kill all 2>/dev/null || true; rm -rf '$root'" EXIT

  g() {
    gpg --homedir "$keys" --batch --quiet --pinentry-mode loopback --passphrase '' "$@" 2>/dev/null
  }
  fingerprint_of() {
    g --with-colons --list-keys "=$1" | awk -F: '$1 == "fpr" { print $10; exit }'
  }
  # make_signer <name> <primary expiry> <subkey expiry> [gpg options for the time]
  make_signer() {
    local name=$1 primary=$2 sub=$3 fpr
    shift 3
    g "$@" --quick-generate-key "$name" ed25519 cert "$primary"
    fpr=$(fingerprint_of "$name")
    g "$@" --quick-add-key "$fpr" ed25519 sign "$sub"
    g "$@" --local-user "$fpr" --armor --output "$root/$name.asc" --detach-sign "$root/file"
    g "$@" --armor --output "$root/$name.pub" --export "$fpr"
    echo "$fpr"
  }
  # expect <label> <text wanted, or "" to pass> <file> <signature> <key> <fpr>
  expect() {
    local label=$1 wanted=$2 said status=0
    shift 2
    said=$( (verify_signature "$@" "$root") 2>&1) || status=$?
    cases=$((cases + 1))
    if { [ -z "$wanted" ] && [ "$status" -eq 0 ]; } ||
      { [ -n "$wanted" ] && [ "$status" -ne 0 ] && [[ $said == *"$wanted"* ]]; }; then
      echo "ok   $label"
    else
      echo "FAIL $label (exit $status): $said"
      failures=$((failures + 1))
    fi
  }

  echo "the bytes that are signed" >"$root/file"
  echo "other bytes" >"$root/tampered"
  local good other old dead revoked past='20200101T000000!'
  good=$(make_signer good never never)
  other=$(make_signer other never never)
  old=$(make_signer old never 1d --faked-system-time "$past")
  dead=$(make_signer dead 1d never --faked-system-time "$past")
  revoked=$(make_signer revoked never never)
  # gpg made a revocation certificate with the key, disarmed by a colon.
  sed 's/^:---/---/' "$keys/openpgp-revocs.d/$revoked.rev" | g --import
  g --armor --yes --output "$root/revoked.pub" --export "$revoked"
  cat "$root/good.pub" "$root/other.pub" >"$root/both.pub"

  local file="$root/file"
  expect "a good signature passes" "" "$file" "$root/good.asc" "$root/good.pub" "$good"
  expect "a tampered file is refused" "BADSIG" "$root/tampered" "$root/good.asc" "$root/good.pub" "$good"
  expect "an unknown key is refused" "ERRSIG" "$file" "$root/other.asc" "$root/good.pub" "$good"
  expect "a known key that is not the pinned one is refused" "is signed by '$other'" \
    "$file" "$root/other.asc" "$root/both.pub" "$good"
  expect "a missing signature is refused" "no signature at" \
    "$file" "$root/absent.asc" "$root/good.pub" "$good"
  expect "an expired signing subkey passes" "" "$file" "$root/old.asc" "$root/old.pub" "$old"
  expect "an expired primary key is refused" "has expired or is revoked" \
    "$file" "$root/dead.asc" "$root/dead.pub" "$dead"
  expect "a revoked key is refused" "REVKEYSIG" "$file" "$root/revoked.asc" "$root/revoked.pub" "$revoked"

  # The committed key is the pinned one, and nothing else is in the file.
  local committed
  committed=$(gpg --homedir "$keys" --batch --with-colons --show-keys "$OPENSSL_KEY_FILE" 2>/dev/null |
    awk -F: '$1 == "pub" { want = 1 } $1 == "fpr" && want { print $10; want = 0 }')
  cases=$((cases + 1))
  if [ "$committed" = "$OPENSSL_KEY_FINGERPRINT" ]; then
    echo "ok   the committed key file holds the pinned key only"
  else
    echo "FAIL the committed key file holds '$committed'"
    failures=$((failures + 1))
  fi

  echo "self-test: $cases cases, $failures failure(s)"
  [ "$failures" -eq 0 ]
}

case "${1:-}" in
--print-openssl-version)
  echo "$OPENSSL_VERSION"
  exit 0
  ;;
--self-test-openssl-signature)
  self_test_signature
  exit
  ;;
--verify-openssl)
  [ $# -eq 3 ] || usage
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  verify_openssl_hash "$2"
  verify_signature "$2" "$3" "$OPENSSL_KEY_FILE" "$OPENSSL_KEY_FINGERPRINT" "$work"
  exit 0
  ;;
--shared)
  [ -z "$MACOS" ] || die "only --static is built on macOS (decisions.id=995)"
  mode=shared
  ;;
--static) mode=static ;;
*) usage ;;
esac
[ $# -eq 2 ] || usage
mkdir -p "$2"
prefix=$(cd "$2" && pwd)
[ -z "$(ls -A "$prefix")" ] || die "$prefix is not empty"
# The prefix goes into compiler flags, which are split on spaces.
[[ $prefix != *[[:space:]]* ]] || die "the prefix path must not contain spaces"

work=$(mktemp -d)
# $planted: the folder the Windows probe plants a config in (items.id=1048).
planted=
trap 'rm -rf "$work"; [ -z "$planted" ] || rm -rf "$planted"' EXIT

# --- OpenSSL (static only) ---------------------------------------------------

build_openssl() {
  local tarball="$work/openssl.tar.gz" stage="$work/openssl-stage"
  if [ -n "${OPENSSL_TARBALL:-}" ]; then
    cp "$OPENSSL_TARBALL" "$tarball"
  else
    curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$tarball" "$OPENSSL_URL"
  fi
  local signature="$work/openssl.tar.gz.asc"
  if [ -n "${OPENSSL_SIGNATURE:-}" ]; then
    cp "$OPENSSL_SIGNATURE" "$signature"
  else
    curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$signature" "$OPENSSL_URL.asc"
  fi
  # Before anything in it is unpacked or run.
  verify_openssl_hash "$tarball"
  verify_signature "$tarball" "$signature" "$OPENSSL_KEY_FILE" "$OPENSSL_KEY_FINGERPRINT" "$work"
  mkdir "$work/openssl"
  tar -xzf "$tarball" -C "$work/openssl" --strip-components=1
  if [ -n "$WINDOWS" ]; then
    build_openssl_windows
    return
  fi
  local configure=("${OPENSSL_CONFIGURE[@]}")
  # The target is named, not guessed: a shell under Rosetta would guess wrong.
  [ -z "$MACOS" ] || configure=("$(macos_openssl_target)" "${configure[@]}"
    "-mmacosx-version-min=$MACOS_MIN_VERSION")
  (
    cd "$work/openssl"
    ./Configure "${configure[@]}"
    make -j"$(ncpus)" build_libs
    make install_dev DESTDIR="$stage"
  ) >"$work/openssl.log" 2>&1 || {
    tail -n 60 "$work/openssl.log" >&2
    die "OpenSSL $OPENSSL_VERSION did not build"
  }
  mkdir "$prefix/openssl"
  cp -a "$stage$OPENSSL_PREFIX/include" "$stage$OPENSSL_PREFIX/lib" "$prefix/openssl/"
  [ -f "$prefix/openssl/lib/libcrypto.a" ] && [ -f "$prefix/openssl/lib/libssl.a" ] ||
    die "OpenSSL did not install libcrypto.a and libssl.a"
  [ -z "$(find "$prefix/openssl" -name '*.so*' -o -name '*.dylib')" ] ||
    die "OpenSSL installed a shared library"
  # Their prefix is the one that does not exist: nothing may use them.
  rm -rf "$prefix/openssl/lib/pkgconfig" "$prefix/openssl/lib/cmake"
  [ -z "$MACOS" ] || macos_check_arch "$prefix/openssl/lib/libcrypto.a" "$prefix/openssl/lib/libssl.a"
  echo "OpenSSL $OPENSSL_VERSION ($OPENSSL_SHA256) built static"
}

# A Windows program given an argument that starts with / would otherwise get
# it rewritten as a path.
native() {
  MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*' "$@"
}

# Git's own perl is first on Git Bash's PATH and cannot build for MSVC.
windows_perl() {
  local candidate
  while read -r candidate; do
    if [ "$("$candidate" -e 'print $^O' 2>/dev/null)" = MSWin32 ]; then
      echo "$candidate"
      return
    fi
  done < <(type -aP perl)
  die "no Windows Perl (Strawberry Perl) on PATH"
}

fetch_nasm() {
  local zip="$work/nasm.zip" exe
  curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 -o "$zip" "$NASM_URL"
  # Before anything in it is unpacked or run.
  echo "$NASM_SHA256  $zip" | sha256sum --check --status ||
    die "NASM's SHA-256 is $(sha256sum "$zip" | cut -d' ' -f1), expected $NASM_SHA256"
  # Git Bash may have no unzip; Windows' own tar reads a zip.
  mkdir "$work/nasm"
  native "$(cygpath -u "$SYSTEMROOT")/System32/tar.exe" -xf "$(cygpath -w "$zip")" \
    -C "$(cygpath -w "$work/nasm")"
  exe=$(find "$work/nasm" -type f -name nasm.exe)
  [ -n "$exe" ] || die "no nasm.exe in $NASM_URL"
  PATH="$(dirname "$exe"):$PATH"
  echo "NASM $NASM_VERSION ($NASM_SHA256): $(nasm -v)"
}

# The libraries are taken from the build tree: nothing is installed, so no
# staging path enters the question.
build_openssl_windows() {
  local perl
  perl=$(windows_perl)
  fetch_nasm
  (
    cd "$work/openssl"
    native "$perl" Configure VC-WIN64A "${OPENSSL_CONFIGURE[@]}"
    native nmake -nologo build_libs
  ) >"$work/openssl.log" 2>&1 || {
    tail -n 60 "$work/openssl.log" >&2
    die "OpenSSL $OPENSSL_VERSION did not build"
  }
  mkdir -p "$prefix/openssl/lib" "$prefix/openssl/include/openssl"
  cp "$work/openssl/libcrypto.lib" "$work/openssl/libssl.lib" "$prefix/openssl/lib/"
  cp "$work/openssl/include/openssl/"*.h "$prefix/openssl/include/openssl/"
  # The debug information the two libraries point at, when there is any.
  [ ! -f "$work/openssl/ossl_static.pdb" ] ||
    cp "$work/openssl/ossl_static.pdb" "$prefix/openssl/lib/"
  [ -z "$(find "$prefix/openssl" -iname '*.dll')" ] || die "OpenSSL built a DLL"
  echo "OpenSSL $OPENSSL_VERSION ($OPENSSL_SHA256) built static"
}

if [ -n "$WINDOWS" ]; then
  [ "$mode" = static ] || die "only --static is built on Windows (decisions.id=995)"
  for tool in cl lib nmake dumpbin cygpath; do
    command -v "$tool" >/dev/null || die "$tool is not on PATH (run inside an MSVC x64 environment)"
  done
  # Git Bash has a link.exe of its own ahead of MSVC's.
  PATH="$(dirname "$(command -v cl)"):$PATH"
fi

[ "$mode" = shared ] || build_openssl

# --- SQLCipher ---------------------------------------------------------------

git init -q "$work/src"
cd "$work/src"
# Upstream's files are built as they are committed.
[ -z "$WINDOWS" ] || git config core.autocrlf false
git fetch -q --depth 1 "$SQLCIPHER_URL" "$SQLCIPHER_COMMIT"
git checkout -q --detach FETCH_HEAD
[ "$(git rev-parse HEAD)" = "$SQLCIPHER_COMMIT" ] ||
  die "checked out $(git rev-parse HEAD), expected $SQLCIPHER_COMMIT"

# Upstream's makefile makes the amalgamation and nothing else; the library is
# compiled here, with the Linux recipe's defines and the C runtime Rust uses
# (/MD).
build_sqlcipher_windows() {
  local include headers define flags=()
  for define in "${SQLCIPHER_DEFINES[@]}" "${SQLCIPHER_CONFIGURED_DEFINES[@]}"; do
    flags+=("-D$define")
  done
  # The parser is generated here: UPDATE and DELETE ... LIMIT must be asked for
  # now, a define at compile time does not add them.
  native nmake -nologo -f Makefile.msc sqlite3.c \
    "OPTS=-DSQLITE_ENABLE_UPDATE_DELETE_LIMIT=1" >"$work/sqlcipher.log" 2>&1 || {
    tail -n 60 "$work/sqlcipher.log" >&2
    die "SQLCipher's amalgamation did not build"
  }
  include=$(cygpath -m "$prefix/openssl/include")

  # SQLCipher reads the pinned OpenSSL's headers and no others.
  headers=$(native cl -nologo -Zs -showIncludes -I"$include" "${flags[@]}" sqlite3.c 2>&1 |
    tr -d '\r' | sed -n 's/^Note: including file: *//p' | tr '\\' '/' |
    grep -i '/openssl/[^/]*\.h$' | sort -u) || die "sqlite3.c read no OpenSSL header"
  if grep -qivF "$include/" <<<"$headers"; then
    die "SQLCipher read OpenSSL headers outside the pinned build: $(grep -ivF "$include/" <<<"$headers" | head -3)"
  fi

  native cl -nologo -c -O2 -MD -DNDEBUG -I"$include" "${flags[@]}" -Fosqlite3.obj sqlite3.c ||
    die "SQLCipher did not compile"
  mkdir -p "$prefix/lib" "$prefix/include"
  native lib -nologo "-OUT:$(cygpath -m "$prefix/lib/sqlcipher.lib")" sqlite3.obj ||
    die "sqlcipher.lib was not made"
  cp sqlite3.h sqlite3ext.h "$prefix/include/"

  # No sqlcipher.pc, and pkg-config is turned off: libsqlite3-sys asks it even
  # when SQLCIPHER_LIB_DIR is set, and what it finds replaces that folder.
  local at
  at=$(cygpath -m "$prefix")
  cat >"$prefix/build.env" <<EOF
SQLCIPHER_STATIC=1
SQLCIPHER_LIB_DIR=$at/lib
SQLCIPHER_INCLUDE_DIR=$at/include
SQLCIPHER_NO_PKG_CONFIG=1
OPENSSL_DIR=$at/openssl
OPENSSL_STATIC=1
EOF
}

if [ -n "$WINDOWS" ]; then
  build_sqlcipher_windows
elif [ "$mode" = shared ]; then
  ./configure --prefix="$prefix" "${SQLCIPHER_CONFIGURE[@]}" \
    CFLAGS="$SQLCIPHER_CFLAGS" LDFLAGS="-lcrypto"
  make -j"$(ncpus)" install-dll install-headers install-pc
  # build.rs asks pkg-config for "sqlcipher"; upstream installs only sqlite3.pc.
  sed -e 's/^Name: SQLite$/Name: SQLCipher/' \
    -e 's/^Description: SQL database engine$/Description: SQLCipher - SQL database engine with encryption/' \
    "$prefix/lib/pkgconfig/sqlite3.pc" >"$prefix/lib/pkgconfig/sqlcipher.pc"
  cat >"$prefix/build.env" <<EOF
PKG_CONFIG_PATH=$prefix/lib/pkgconfig
LD_LIBRARY_PATH=$prefix/lib
EOF
else
  static_cflags="-I$prefix/openssl/include $SQLCIPHER_CFLAGS"
  # SQLCipher takes OpenSSL unless SQLCIPHER_CRYPTO_CC names CommonCrypto
  # (src/sqlcipher.c at v4.21.0); nothing here defines it, and the probe checks
  # that cipher_provider_version names the pinned OpenSSL.
  # Linux's order is unchanged: libdl is part of libSystem on macOS.
  if [ -n "$MACOS" ]; then
    static_cflags="$static_cflags -mmacosx-version-min=$MACOS_MIN_VERSION"
    static_ldflags="-L$prefix/openssl/lib -lcrypto -lpthread"
  else
    static_ldflags="-L$prefix/openssl/lib -lcrypto -ldl -lpthread"
  fi
  ./configure --prefix="$prefix" "${SQLCIPHER_CONFIGURE[@]}" --disable-shared \
    CFLAGS="$static_cflags" LDFLAGS="$static_ldflags"
  # install-lib installs libsqlite3.a (main.mk); there is no pkg-config step,
  # because upstream's file would say -lsqlite3.
  make -j"$(ncpus)" install-lib install-headers
  # SQLCipher's own name, so that it cannot be taken for a plain SQLite and a
  # plain SQLite cannot be taken for it.
  mv "$prefix/lib/libsqlite3.a" "$prefix/lib/libsqlcipher.a"
  [ -z "$(find "$prefix" -name 'libsqlite3.*' -o -name 'libsqlcipher.so*' -o -name 'libsqlcipher*.dylib')" ] ||
    die "the static prefix holds a library that must not be there"
  [ -z "$MACOS" ] || macos_check_arch "$prefix/lib/libsqlcipher.a"

  # SQLCipher was compiled against the pinned OpenSSL's headers, not the
  # system's. The same flags, preprocessing only, name every header read.
  # (make adds the temp store flag itself, from --with-tempstore.)
  # shellcheck disable=SC2086 # the flags are separate words
  headers=$(cc $static_cflags -DSQLITE_TEMP_STORE=2 -I. -M sqlite3.c |
    tr ' ' '\n' | grep '/openssl/.*\.h$' | sort -u)
  [ -n "$headers" ] || die "sqlite3.c read no OpenSSL header"
  if grep -qv "^$prefix/openssl/include/" <<<"$headers"; then
    die "SQLCipher read OpenSSL headers outside the pinned build: $(grep -v "^$prefix/" <<<"$headers" | head -3)"
  fi

  if [ -n "$MACOS" ]; then
    # No sqlcipher.pc, and pkg-config is turned off, as on Windows: libsqlite3-sys
    # asks it even when SQLCIPHER_LIB_DIR is set, and a Homebrew sqlcipher.pc
    # would replace that folder. build.rs links libcrypto.a itself, because no
    # crate in a macOS build does (build_gate::macos_crypto_link_lines).
    cat >"$prefix/build.env" <<EOF
SQLCIPHER_STATIC=1
SQLCIPHER_LIB_DIR=$prefix/lib
SQLCIPHER_INCLUDE_DIR=$prefix/include
SQLCIPHER_NO_PKG_CONFIG=1
OPENSSL_DIR=$prefix/openssl
OPENSSL_STATIC=1
MACOSX_DEPLOYMENT_TARGET=$MACOS_MIN_VERSION
EOF
  else
    # libcrypto is not listed: openssl-sys links it (OPENSSL_DIR below).
    mkdir -p "$prefix/lib/pkgconfig"
    cat >"$prefix/lib/pkgconfig/sqlcipher.pc" <<EOF
prefix=$prefix
libdir=\${prefix}/lib
includedir=\${prefix}/include

Name: SQLCipher
Description: SQLCipher - SQL database engine with encryption (static)
Version: $(sed -n 's/^Version: //p' sqlite3.pc)
Libs: -L\${libdir} -lsqlcipher
Cflags: -I\${includedir}
EOF
    cat >"$prefix/build.env" <<EOF
SQLCIPHER_STATIC=1
SQLCIPHER_LIB_DIR=$prefix/lib
SQLCIPHER_INCLUDE_DIR=$prefix/include
PKG_CONFIG_PATH=$prefix/lib/pkgconfig
OPENSSL_DIR=$prefix/openssl
OPENSSL_STATIC=1
EOF
  fi
fi

# --- What was built encrypts, has FTS5 and is the pinned version -------------

cat >"$work/probe.c" <<'EOF'
#include <sqlite3.h>
#include <stdio.h>
#include <string.h>
#ifdef QR_PINNED_OPENSSL
#include <openssl/crypto.h>
#include <openssl/evp.h>
/* The pinned OpenSSL is built to read no config (items.id=1048). */
#ifndef OPENSSL_NO_AUTOLOAD_CONFIG
#error OpenSSL was not built with no-autoload-config
#endif
#ifndef OPENSSL_NO_ENGINE
#error OpenSSL was not built with no-engine
#endif
#endif
static int first_value(void *seen, int n, char **values, char **names) {
  (void)names;
  if (n == 1 && values[0]) snprintf(seen, 128, "%s", values[0]);
  return 0;
}
#if defined(_WIN32) || defined(__APPLE__)
/* The bytes on disk are not a plain SQLite file, and a wrong key reads nothing. */
static int encrypts_a_file(void) {
  sqlite3 *db;
  char head[16] = {0};
  FILE *file;
  remove("probe.db");
  if (sqlite3_open("probe.db", &db) != SQLITE_OK ||
      sqlite3_exec(db, "PRAGMA key = 'probe'; CREATE TABLE t(a);", 0, 0, 0) != SQLITE_OK)
    return 0;
  sqlite3_close(db);
  file = fopen("probe.db", "rb");
  if (!file || fread(head, 1, sizeof head, file) != sizeof head) return 0;
  fclose(file);
  if (memcmp(head, "SQLite format 3", sizeof head) == 0) return 0;
  if (sqlite3_open("probe.db", &db) != SQLITE_OK) return 0;
  if (sqlite3_exec(db, "PRAGMA key = 'wrong'; SELECT count(*) FROM sqlite_master;",
                   0, 0, 0) == SQLITE_OK)
    return 0;
  sqlite3_close(db);
  return 1;
}
#endif
#ifdef _WIN32
/* The directory string holds `wanted`, whichever way its slashes lean. */
static int under(int what, const char *wanted) {
  char seen[1024], *c;
  snprintf(seen, sizeof seen, "%s", OpenSSL_version(what));
  printf("probe: %s\n", seen);
  for (c = seen; *c; c++)
    if (*c == '\\') *c = '/';
  return strstr(seen, wanted) != 0;
}

/* argv: <version> <provider> <OpenSSL prefix> <define>... */
static int windows_checks(sqlite3 *db, int argc, char **argv) {
  char left[128] = "", wanted[1024];
  const char *option;
  int i, failures = 0;

  if (sqlite3_exec(db, "CREATE TABLE d(x); INSERT INTO d VALUES(1),(2),(3);"
                       "DELETE FROM d ORDER BY x LIMIT 1;", 0, 0, 0) != SQLITE_OK ||
      sqlite3_exec(db, "SELECT count(*) FROM d;", first_value, left, 0) != SQLITE_OK ||
      strcmp(left, "2") != 0) {
    fprintf(stderr, "probe: DELETE ... LIMIT does not work\n");
    failures++;
  }
  if (!encrypts_a_file()) {
    fprintf(stderr, "probe: the file on disk is not encrypted as expected\n");
    failures++;
  }
  for (i = 0; (option = sqlite3_compileoption_get(i)) != 0; i++)
    printf("probe: compile option %s\n", option);
  for (i = 4; i < argc; i++) {
    char name[128];
    char *value;
    if (strncmp(argv[i], "SQLITE_", 7) != 0) continue;
    snprintf(name, sizeof name, "%s", argv[i]);
    value = strchr(name, '=');
    /* A switch is listed with or without "=1"; other values must match. */
    if (value && strcmp(value, "=1") == 0) *value = 0;
    if (!sqlite3_compileoption_used(name)) {
      fprintf(stderr, "probe: compile option %s is missing\n", argv[i]);
      failures++;
    }
  }
  /* Only an administrator can create a folder there. */
  if (strncmp(argv[3], "C:/Program Files/", 17) != 0) {
    fprintf(stderr, "probe: OpenSSL's prefix %s is not under Program Files\n", argv[3]);
    failures++;
  }
  snprintf(wanted, sizeof wanted, "\"%s/", argv[3]);
  failures += !under(OPENSSL_DIR, wanted);
  failures += !under(OPENSSL_ENGINES_DIR, wanted);
  failures += !under(OPENSSL_MODULES_DIR, wanted);
  printf("probe: %s\n", OpenSSL_version(OPENSSL_WINCTX));
  if (strcmp(OpenSSL_version(OPENSSL_WINCTX), "OSSL_WINCTX: Undefined") != 0) {
    fprintf(stderr, "probe: OpenSSL reads its directories from the registry\n");
    failures++;
  }
  return failures == 0;
}
#endif
/* probe <SQLCipher version> [<start of cipher_provider_version>] */
int main(int argc, char **argv) {
  sqlite3 *db;
  char *message = 0, version[128] = "", provider[128] = "";
#ifdef QR_PINNED_OPENSSL
  /* First, before anything starts OpenSSL: the script has put a config where
     OpenSSL would look (OPENSSL_CONF, and on Windows the compiled folder) that
     makes SHA-256 unavailable if it is read. */
  {
    EVP_MD *sha256 = EVP_MD_fetch(NULL, "SHA256", NULL);
    if (!sha256) {
      fprintf(stderr, "probe: OpenSSL read a config file\n");
      return 1;
    }
    EVP_MD_free(sha256);
  }
#endif
  if (argc < 2 || sqlite3_open(":memory:", &db) != SQLITE_OK) return 1;
  if (sqlite3_exec(db, "PRAGMA key = 'probe'; CREATE VIRTUAL TABLE t USING fts5(a);",
                   0, 0, &message) != SQLITE_OK ||
      sqlite3_exec(db, "PRAGMA cipher_version;", first_value, version, &message) != SQLITE_OK ||
      sqlite3_exec(db, "PRAGMA cipher_provider_version;", first_value, provider,
                   &message) != SQLITE_OK) {
    fprintf(stderr, "probe: %s\n", message ? message : "failed");
    return 1;
  }
  if (strncmp(version, argv[1], strlen(argv[1])) != 0) {
    fprintf(stderr, "probe: cipher_version '%s', expected %s\n", version, argv[1]);
    return 1;
  }
  if (argc > 2 && strncmp(provider, argv[2], strlen(argv[2])) != 0) {
    fprintf(stderr, "probe: cipher_provider_version '%s', expected '%s'\n", provider, argv[2]);
    return 1;
  }
#ifdef _WIN32
  if (argc < 4 || !windows_checks(db, argc, argv)) {
    fprintf(stderr, "probe: a Windows check failed\n");
    return 1;
  }
#endif
#ifdef __APPLE__
  if (!encrypts_a_file()) {
    fprintf(stderr, "probe: the file on disk is not encrypted as expected\n");
    return 1;
  }
#endif
  sqlite3_close(db);
  printf("probe: SQLCipher %s with FTS5, crypto %s\n", version, provider);
  return 0;
}
EOF

if [ -n "$WINDOWS" ]; then
  libraries=("$(cygpath -m "$prefix/lib/sqlcipher.lib")"
    "$(cygpath -m "$prefix/openssl/lib/libcrypto.lib")" "${WINDOWS_CRYPTO_LIBS[@]/%/.lib}")
  native cl -nologo -MD -DSQLITE_HAS_CODEC -DQR_PINNED_OPENSSL -I"$(cygpath -m "$prefix/include")" \
    -I"$(cygpath -m "$prefix/openssl/include")" "-Fe$(cygpath -m "$work/probe.exe")" \
    "-Fo$(cygpath -m "$work/probe.obj")" "$(cygpath -m "$work/probe.c")" "${libraries[@]}" ||
    die "the probe did not link"
  # A config that makes SHA-256 unavailable if OpenSSL reads it (items.id=1048).
  # Primary check: the file planted in the compiled folder, which does not
  # depend on the environment. This machine's administrator can create it; the
  # trap removes it however the probe ends. Second: OPENSSL_CONF naming it.
  # Both the probe and libcrypto link the dynamic C runtime (the probe is cl
  # -MD; libcrypto.lib is built /MT /Zl, which names no runtime of its own), so
  # they read the one environment.
  printf 'openssl_conf = qr\n[qr]\nalg_section = a\n[a]\ndefault_properties = p\n[p]\ndefault_properties = fips=yes\n' \
    >"$work/fips.cnf"
  [ ! -e "${OPENSSL_PREFIX%/*}" ] || die "${OPENSSL_PREFIX%/*} exists on this machine"
  planted=${OPENSSL_PREFIX%/*}
  mkdir -p "$OPENSSL_DIR_COMPILED"
  cp "$work/fips.cnf" "$OPENSSL_DIR_COMPILED/openssl.cnf"
  (cd "$work" && unset OPENSSL_CONF && native ./probe.exe "$SQLCIPHER_VERSION" \
    "OpenSSL $OPENSSL_VERSION " "$OPENSSL_PREFIX" "${SQLCIPHER_DEFINES[@]}" \
    "${SQLCIPHER_CONFIGURED_DEFINES[@]}") ||
    die "the probe failed with an openssl.cnf in OpenSSL's compiled folder"
  rm -rf "$planted"
  planted=
  (cd "$work" && OPENSSL_CONF=$(cygpath -m "$work/fips.cnf") native ./probe.exe \
    "$SQLCIPHER_VERSION" "OpenSSL $OPENSSL_VERSION " "$OPENSSL_PREFIX" \
    "${SQLCIPHER_DEFINES[@]}" "${SQLCIPHER_CONFIGURED_DEFINES[@]}") ||
    die "the probe failed with OPENSSL_CONF naming a config"
  needed=$(native dumpbin -nologo -dependents "$(cygpath -m "$work/probe.exe")" | tr -d '\r')
  echo "$needed"
  # KERNEL32 shows that the list was read at all.
  grep -qi 'kernel32\.dll' <<<"$needed" || die "dumpbin listed no dependencies"
  if grep -qiE '(sqlite|sqlcipher|libcrypto|libssl)[^ ]*\.dll' <<<"$needed"; then
    die "the static probe still needs a SQLite or OpenSSL DLL: $needed"
  fi
  [ ! -e "${OPENSSL_PREFIX%/*}" ] || die "${OPENSSL_PREFIX%/*} exists on this machine"
elif [ "$mode" = shared ]; then
  flags=$(PKG_CONFIG_PATH="$prefix/lib/pkgconfig" pkg-config --cflags --libs sqlcipher)
  # shellcheck disable=SC2086 # the flags are separate words
  cc -DSQLITE_HAS_CODEC -o "$work/probe" "$work/probe.c" $flags
  LD_LIBRARY_PATH="$prefix/lib" "$work/probe" "$SQLCIPHER_VERSION"
else
  probe_libs=(-lpthread -lm)
  [ -n "$MACOS" ] || probe_libs=(-ldl "${probe_libs[@]}")
  cc -DSQLITE_HAS_CODEC -DQR_PINNED_OPENSSL -I"$prefix/include" -I"$prefix/openssl/include" \
    -o "$work/probe" "$work/probe.c" \
    "$prefix/lib/libsqlcipher.a" "$prefix/openssl/lib/libcrypto.a" "${probe_libs[@]}"
  # A config that makes SHA-256 unavailable if OpenSSL reads it (items.id=1048).
  printf 'openssl_conf = qr\n[qr]\nalg_section = a\n[a]\ndefault_properties = p\n[p]\ndefault_properties = fips=yes\n' \
    >"$work/fips.cnf"
  env -u LD_LIBRARY_PATH OPENSSL_CONF="$work/fips.cnf" "$work/probe" "$SQLCIPHER_VERSION" \
    "OpenSSL $OPENSSL_VERSION "
  if [ -n "$MACOS" ]; then
    # otool -L: the file's own line, then one line per dylib it loads.
    needed=$(otool -L "$work/probe" | tail -n +2)
    echo "$needed"
    grep -q 'libSystem' <<<"$needed" || die "otool listed no dependencies"
    if grep -qE '/lib(sqlite3|sqlcipher|ssl|crypto)[^/ ]*[.]dylib' <<<"$needed"; then
      die "the static probe still needs a shared SQLite or OpenSSL: $needed"
    fi
  else
    needed=$(LC_ALL=C readelf -d "$work/probe" | grep '(NEEDED)')
    if grep -qE '\[lib(sqlite3|sqlcipher|ssl|crypto)[.]' <<<"$needed"; then
      die "the static probe still needs a shared SQLite or OpenSSL: $needed"
    fi
  fi
fi
# QR_KEEP_PROBE_DIR=<directory>: keep what the probe was built from and as, so
# that a CI job can measure the very binary this script just checked (the work
# folder is deleted on exit). Not Windows. Nothing reads it in a release build.
if [ -n "${QR_KEEP_PROBE_DIR:-}" ] && [ -z "$WINDOWS" ]; then
  mkdir -p "$QR_KEEP_PROBE_DIR"
  cp "$work/probe" "$work/probe.c" "$QR_KEEP_PROBE_DIR/"
fi
echo "SQLCipher $SQLCIPHER_VERSION ($SQLCIPHER_COMMIT) installed in $prefix ($mode)"
