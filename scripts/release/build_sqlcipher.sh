#!/usr/bin/env bash
# Builds SQLCipher with FTS5 from a pinned commit into a prefix, for the Linux
# release job (items.id=1000). Debian 12's own package is SQLCipher 3.4.1.
#
#   build_sqlcipher.sh <new or empty prefix directory>
#
# Then: PKG_CONFIG_PATH=<prefix>/lib/pkgconfig and
# LD_LIBRARY_PATH=<prefix>/lib. The library is linked dynamically; static
# linking is items.id=1001.
#
# The version and the configure flags are those of the test jobs in
# .github/workflows/tauri-ci.yml (CI_SQLCIPHER_VERSION): change them together.
# The commit is what is trusted, so SQLCIPHER_CLONE_URL may name another copy
# of the repository.
#
# Needs git, a C compiler, make, pkg-config and the OpenSSL headers.
set -euo pipefail

VERSION=4.14.0
COMMIT=778ab890cfc30c3631212dcceb0295498abdcd3e # the commit tag v4.14.0 names
URL=${SQLCIPHER_CLONE_URL:-https://github.com/sqlcipher/sqlcipher.git}

die() {
  echo "error: $*" >&2
  exit 1
}

[ $# -eq 1 ] || die "usage: $0 <new or empty prefix directory>"
mkdir -p "$1"
prefix=$(cd "$1" && pwd)
[ -z "$(ls -A "$prefix")" ] || die "$prefix is not empty"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

git init -q "$work/src"
cd "$work/src"
git fetch -q --depth 1 "$URL" "$COMMIT"
git checkout -q --detach FETCH_HEAD
[ "$(git rev-parse HEAD)" = "$COMMIT" ] || die "checked out $(git rev-parse HEAD), expected $COMMIT"

./configure --prefix="$prefix" \
  --with-tempstore=yes --fts3 --fts4 --fts5 --rtree --update-limit \
  --column-metadata --disable-tcl \
  CFLAGS="-fno-strict-aliasing -DSQLITE_HAS_CODEC \
    -DSQLITE_EXTRA_INIT=sqlcipher_extra_init \
    -DSQLITE_EXTRA_SHUTDOWN=sqlcipher_extra_shutdown \
    -DSQLITE_SECURE_DELETE -DSQLITE_ENABLE_UNLOCK_NOTIFY \
    -DSQLITE_SOUNDEX=1 -DSQLITE_OMIT_LOOKASIDE=1 \
    -DSQLITE_MAX_SCHEMA_RETRY=25 -DHAVE_USLEEP=1" \
  LDFLAGS="-lcrypto"
make -j"$(nproc)" install-dll install-headers install-pc

# build.rs asks pkg-config for "sqlcipher"; upstream installs only sqlite3.pc.
sed -e 's/^Name: SQLite$/Name: SQLCipher/' \
  -e 's/^Description: SQL database engine$/Description: SQLCipher - SQL database engine with encryption/' \
  "$prefix/lib/pkgconfig/sqlite3.pc" >"$prefix/lib/pkgconfig/sqlcipher.pc"

# What was built encrypts, has FTS5, and is the pinned version.
cat >"$work/probe.c" <<'EOF'
#include <sqlite3.h>
#include <stdio.h>
#include <string.h>
static int version_row(void *seen, int n, char **values, char **names) {
  (void)names;
  if (n == 1 && values[0]) snprintf(seen, 64, "%s", values[0]);
  return 0;
}
int main(int argc, char **argv) {
  sqlite3 *db;
  char *message = 0, version[64] = "";
  if (argc != 2 || sqlite3_open(":memory:", &db) != SQLITE_OK) return 1;
  if (sqlite3_exec(db, "PRAGMA key = 'probe'; CREATE VIRTUAL TABLE t USING fts5(a);",
                   0, 0, &message) != SQLITE_OK ||
      sqlite3_exec(db, "PRAGMA cipher_version;", version_row, version, &message) != SQLITE_OK) {
    fprintf(stderr, "probe: %s\n", message ? message : "failed");
    return 1;
  }
  if (strncmp(version, argv[1], strlen(argv[1])) != 0) {
    fprintf(stderr, "probe: cipher_version '%s', expected %s\n", version, argv[1]);
    return 1;
  }
  sqlite3_close(db);
  printf("probe: SQLCipher %s with FTS5\n", version);
  return 0;
}
EOF
flags=$(PKG_CONFIG_PATH="$prefix/lib/pkgconfig" pkg-config --cflags --libs sqlcipher)
# shellcheck disable=SC2086 # the flags are separate words
cc -DSQLITE_HAS_CODEC -o "$work/probe" "$work/probe.c" $flags
LD_LIBRARY_PATH="$prefix/lib" "$work/probe" "$VERSION"
echo "SQLCipher $VERSION ($COMMIT) installed in $prefix"
