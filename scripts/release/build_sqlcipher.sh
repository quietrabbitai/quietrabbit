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
#
# Either build writes <prefix>/build.env: the KEY=VALUE lines a cargo build
# needs to use it (append them to $GITHUB_ENV).
#
# The SQLCipher commit and the OpenSSL hash are what is trusted, so
# SQLCIPHER_CLONE_URL may name another copy of the repository, and
# OPENSSL_TARBALL a tarball already on disk (it is hash-checked all the same).
#
# Needs git, a C compiler, make, pkg-config; --shared also the OpenSSL headers;
# --static also perl, curl and readelf.
set -euo pipefail

# v4.14.0 is the declared LOWER BOUND (decisions.id=924): local SQLCipher is
# newer and need not match, new SQL is written for this older build, and a SQL
# change counts only once it is green in CI. Debian 12 ships 3.4.1 and Ubuntu
# 24.04's package has no FTS5, which outputs_001.sql needs.
SQLCIPHER_VERSION=4.14.0
SQLCIPHER_COMMIT=778ab890cfc30c3631212dcceb0295498abdcd3e # the commit tag v4.14.0 names
SQLCIPHER_URL=${SQLCIPHER_CLONE_URL:-https://github.com/sqlcipher/sqlcipher.git}

# OpenSSL 3.5 is the LTS line (supported until 2030-04-08).
# 3.5.9, released 2026-09-29. Announced on openssl-announce as "OpenSSL Release
# Announcement and Security Advisory - 29th Sep 2026"; the release it links is
#   https://github.com/openssl/openssl/releases/tag/openssl-3.5.9
# NEITHER STATES A CHECKSUM IN ITS TEXT. The SHA-256 below is the one that
# release publishes as openssl-3.5.9.tar.gz.sha256 (read 2026-11-30), and the
# tarball downloaded that day matched it. No PGP signature was checked.
# THE REBUILD TRIGGER (decisions.id=983 point 3): the release job runs
# check_openssl_current.py, which fails when this is not the newest 3.5.x. To
# move: take the new version and hash from its release, and update this note.
OPENSSL_VERSION=3.5.9
OPENSSL_SHA256=603f5602e2eef00d77fbd429d34dcd5822bb301757a1bc9cdb24c670f1eb859a
OPENSSL_URL=https://github.com/openssl/openssl/releases/download/openssl-$OPENSSL_VERSION/openssl-$OPENSSL_VERSION.tar.gz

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
SQLCIPHER_CONFIGURE=(--with-tempstore=yes --fts3 --fts4 --fts5 --rtree --update-limit
  --column-metadata --disable-tcl)
SQLCIPHER_CFLAGS="-fno-strict-aliasing -DSQLITE_HAS_CODEC \
  -DSQLITE_EXTRA_INIT=sqlcipher_extra_init \
  -DSQLITE_EXTRA_SHUTDOWN=sqlcipher_extra_shutdown \
  -DSQLITE_SECURE_DELETE -DSQLITE_ENABLE_UNLOCK_NOTIFY \
  -DSQLITE_SOUNDEX=1 -DSQLITE_OMIT_LOOKASIDE=1 \
  -DSQLITE_MAX_SCHEMA_RETRY=25 -DHAVE_USLEEP=1"

die() {
  echo "error: $*" >&2
  exit 1
}
usage() {
  die "usage: $0 --shared|--static <new or empty prefix directory> | --print-openssl-version"
}

case "${1:-}" in
--print-openssl-version)
  echo "$OPENSSL_VERSION"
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
  # Before anything in it is unpacked or run.
  echo "$OPENSSL_SHA256  $tarball" | sha256sum --check --status ||
    die "the OpenSSL tarball's SHA-256 is $(sha256sum "$tarball" | cut -d' ' -f1), expected $OPENSSL_SHA256"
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
