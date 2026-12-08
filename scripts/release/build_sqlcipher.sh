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
#   build_sqlcipher.sh --print-openssl-version
#       For scripts/release/check_openssl_current.py.
#   build_sqlcipher.sh --verify-openssl <tarball> <signature>
#       Only the two checks --static makes on the tarball: hash and signature.
#   build_sqlcipher.sh --self-test-openssl-signature
#       The signature check against keys made for the test. Needs gpg.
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
set -euo pipefail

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

# Compiled into libcrypto: where it looks for openssl.cnf (openssldir) and for
# modules (under prefix). Only root can create /nonexistent and it normally does
# not exist, so no distribution's configuration changes how the shipped app
# behaves (OPENSSL_CONF in the environment still does). The files are staged
# with DESTDIR, so no build machine path is compiled in as a place to look.
# HTTPS certificates do not come from here: native-tls finds the system's.
OPENSSL_PREFIX=/nonexistent/quietrabbit-openssl
OPENSSL_DIR_COMPILED=$OPENSSL_PREFIX/ssl
OPENSSL_CONFIGURE=(no-shared no-module no-tests
  "--prefix=$OPENSSL_PREFIX" "--openssldir=$OPENSSL_DIR_COMPILED" --libdir=lib)

# The flags mirror Debian's own sqlcipher packaging (debian/rules), so the
# library exposes the symbols sqlx-sqlite links against (column metadata,
# unlock notify), translated to this version's ./configure options.
# SQLITE_EXTRA_INIT_MUTEXED runs SQLCipher's initialization before another
# thread can see SQLite as initialized (the race of decisions.id=914); upstream
# still requires SQLITE_EXTRA_INIT beside it.
SQLCIPHER_CONFIGURE=(--with-tempstore=yes --fts3 --fts4 --fts5 --rtree --update-limit
  --column-metadata --disable-tcl)
SQLCIPHER_CFLAGS="-fno-strict-aliasing -DSQLITE_HAS_CODEC \
  -DSQLITE_EXTRA_INIT=sqlcipher_extra_init \
  -DSQLITE_EXTRA_INIT_MUTEXED=sqlcipher_extra_init \
  -DSQLITE_EXTRA_SHUTDOWN=sqlcipher_extra_shutdown \
  -DSQLITE_SECURE_DELETE -DSQLITE_ENABLE_UNLOCK_NOTIFY \
  -DSQLITE_SOUNDEX=1 -DSQLITE_OMIT_LOOKASIDE=1 \
  -DSQLITE_MAX_SCHEMA_RETRY=25 -DHAVE_USLEEP=1"

die() {
  echo "error: $*" >&2
  exit 1
}
usage() {
  die "usage: $0 --shared|--static <new or empty prefix directory> | --print-openssl-version |
       --verify-openssl <tarball> <signature> | --self-test-openssl-signature"
}

# --- Is this the pinned tarball, signed by the pinned key? -------------------

verify_openssl_hash() {
  echo "$OPENSSL_SHA256  $1" | sha256sum --check --status ||
    die "the OpenSSL tarball's SHA-256 is $(sha256sum "$1" | cut -d' ' -f1), expected $OPENSSL_SHA256"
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
--shared) mode=shared ;;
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
trap 'rm -rf "$work"' EXIT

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
  (
    cd "$work/openssl"
    ./Configure "${OPENSSL_CONFIGURE[@]}"
    make -j"$(nproc)" build_libs
    make install_dev DESTDIR="$stage"
  ) >"$work/openssl.log" 2>&1 || {
    tail -n 60 "$work/openssl.log" >&2
    die "OpenSSL $OPENSSL_VERSION did not build"
  }
  mkdir "$prefix/openssl"
  cp -a "$stage$OPENSSL_PREFIX/include" "$stage$OPENSSL_PREFIX/lib" "$prefix/openssl/"
  [ -f "$prefix/openssl/lib/libcrypto.a" ] && [ -f "$prefix/openssl/lib/libssl.a" ] ||
    die "OpenSSL did not install libcrypto.a and libssl.a"
  [ -z "$(find "$prefix/openssl" -name '*.so*')" ] || die "OpenSSL installed a shared library"
  # Their prefix is the one that does not exist: nothing may use them.
  rm -rf "$prefix/openssl/lib/pkgconfig" "$prefix/openssl/lib/cmake"
  echo "OpenSSL $OPENSSL_VERSION ($OPENSSL_SHA256) built static"
}

[ "$mode" = shared ] || build_openssl

# --- SQLCipher ---------------------------------------------------------------

git init -q "$work/src"
cd "$work/src"
git fetch -q --depth 1 "$SQLCIPHER_URL" "$SQLCIPHER_COMMIT"
git checkout -q --detach FETCH_HEAD
[ "$(git rev-parse HEAD)" = "$SQLCIPHER_COMMIT" ] ||
  die "checked out $(git rev-parse HEAD), expected $SQLCIPHER_COMMIT"

if [ "$mode" = shared ]; then
  ./configure --prefix="$prefix" "${SQLCIPHER_CONFIGURE[@]}" \
    CFLAGS="$SQLCIPHER_CFLAGS" LDFLAGS="-lcrypto"
  make -j"$(nproc)" install-dll install-headers install-pc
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
  ./configure --prefix="$prefix" "${SQLCIPHER_CONFIGURE[@]}" --disable-shared \
    CFLAGS="$static_cflags" LDFLAGS="-L$prefix/openssl/lib -lcrypto -ldl -lpthread"
  # install-lib installs libsqlite3.a (main.mk); there is no pkg-config step,
  # because upstream's file would say -lsqlite3.
  make -j"$(nproc)" install-lib install-headers
  # SQLCipher's own name, so that it cannot be taken for a plain SQLite and a
  # plain SQLite cannot be taken for it.
  mv "$prefix/lib/libsqlite3.a" "$prefix/lib/libsqlcipher.a"
  [ -z "$(find "$prefix" -name 'libsqlite3.*' -o -name 'libsqlcipher.so*')" ] ||
    die "the static prefix holds a library that must not be there"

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

# --- What was built encrypts, has FTS5 and is the pinned version -------------

cat >"$work/probe.c" <<'EOF'
#include <sqlite3.h>
#include <stdio.h>
#include <string.h>
static int first_value(void *seen, int n, char **values, char **names) {
  (void)names;
  if (n == 1 && values[0]) snprintf(seen, 128, "%s", values[0]);
  return 0;
}
/* probe <SQLCipher version> [<start of cipher_provider_version>] */
int main(int argc, char **argv) {
  sqlite3 *db;
  char *message = 0, version[128] = "", provider[128] = "";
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
  sqlite3_close(db);
  printf("probe: SQLCipher %s with FTS5, crypto %s\n", version, provider);
  return 0;
}
EOF

if [ "$mode" = shared ]; then
  flags=$(PKG_CONFIG_PATH="$prefix/lib/pkgconfig" pkg-config --cflags --libs sqlcipher)
  # shellcheck disable=SC2086 # the flags are separate words
  cc -DSQLITE_HAS_CODEC -o "$work/probe" "$work/probe.c" $flags
  LD_LIBRARY_PATH="$prefix/lib" "$work/probe" "$SQLCIPHER_VERSION"
else
  cc -DSQLITE_HAS_CODEC -I"$prefix/include" -o "$work/probe" "$work/probe.c" \
    "$prefix/lib/libsqlcipher.a" "$prefix/openssl/lib/libcrypto.a" -ldl -lpthread -lm
  env -u LD_LIBRARY_PATH "$work/probe" "$SQLCIPHER_VERSION" "OpenSSL $OPENSSL_VERSION "
  needed=$(LC_ALL=C readelf -d "$work/probe" | grep '(NEEDED)')
  if grep -qE '\[lib(sqlite3|sqlcipher|ssl|crypto)[.]' <<<"$needed"; then
    die "the static probe still needs a shared SQLite or OpenSSL: $needed"
  fi
fi
echo "SQLCipher $SQLCIPHER_VERSION ($SQLCIPHER_COMMIT) installed in $prefix ($mode)"
