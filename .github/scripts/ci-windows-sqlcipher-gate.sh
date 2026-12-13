#!/usr/bin/env bash
# items.id=1046, run by windows-sqlcipher.yml from src-tauri/:
#   ci-windows-sqlcipher-gate.sh <prefix build_sqlcipher.sh --static filled>
# Shows that build.rs accepts the prefix on Windows and that libsqlite3-sys
# links it even with a decoy sqlcipher.pc in front. The app itself does not
# compile for Windows yet: errors in the Ollama files alone are accepted
# (items.id=1045).
set -euo pipefail

die() {
  echo "error: $*" >&2
  exit 1
}

prefix=$1
work=$(mktemp -d)
decoy="$work/decoy"
mkdir -p "$decoy"
cat >"$decoy/sqlcipher.pc" <<PC
Name: SQLCipher
Description: a decoy that must not be linked
Version: 9.9.9
Libs: -L$(cygpath -m "$decoy") -lqrdecoy
Cflags:
PC
# The target's own variable outranks the PKG_CONFIG_PATH libsqlite3-sys sets.
export PKG_CONFIG_PATH_x86_64_pc_windows_msvc
PKG_CONFIG_PATH_x86_64_pc_windows_msvc=$(cygpath -w "$decoy")

while IFS='=' read -r name value; do
  [ -z "$name" ] || export "$name=$value"
done <"$prefix/build.env"

# The output of libsqlite3-sys's build script for the app (the other one, for
# the query macros, builds a plain SQLite).
sqlite_sys_output() {
  grep -l 'sqlcipher\|qrdecoy' target/debug/build/libsqlite3-sys-*/output
}

check() {
  local status=0
  cargo check --locked --lib --features cef/dox --message-format=json-diagnostic-rendered-ansi \
    >"$work/messages.json" 2>"$work/stderr.log" || status=$?
  cat "$work/stderr.log" >&2
  return "$status"
}

# The control needs a pkg-config that the crate can start. The image has no
# pkg-config.exe; Strawberry Perl carries one written in Perl, which is started
# through a wrapper made here. With none, the job fails: "the decoy was not
# taken" would hold with no fix at all.
tool=$(command -v pkg-config.exe || command -v pkgconf.exe || true)
if [ -z "$tool" ] && [ -f /c/Strawberry/perl/bin/pkg-config ]; then
  tool="$work/pkg-config.bat"
  printf '@"C:\\Strawberry\\perl\\bin\\perl.exe" "C:\\Strawberry\\perl\\bin\\pkg-config" %%*\r\n' >"$tool"
fi
[ -n "$tool" ] || die "no pkg-config on this image: the control cannot run"
export PKG_CONFIG
PKG_CONFIG=$(cygpath -w "$tool")
PKG_CONFIG_PATH=$(cygpath -w "$decoy") "$tool" --libs sqlcipher | grep qrdecoy ||
  die "$PKG_CONFIG does not find the decoy: the control cannot run"

echo "--- control: pkg-config left on ($PKG_CONFIG)"
if (unset SQLCIPHER_NO_PKG_CONFIG && check); then
  die "build.rs accepted a build with pkg-config on"
fi
grep -q 'SQLCIPHER_NO_PKG_CONFIG is not 1' "$work/stderr.log" ||
  die "the build failed for another reason"
outputs=$(sqlite_sys_output) || die "libsqlite3-sys's build script did not run"
grep 'rustc-link-' $outputs || true
grep -q 'rustc-link-lib=.*qrdecoy' $outputs ||
  die "the decoy was not taken with pkg-config on: the control proves nothing"
echo "control: the decoy replaced the prefix, as expected without the variable"

echo "--- with SQLCIPHER_NO_PKG_CONFIG=$SQLCIPHER_NO_PKG_CONFIG"
status=0
check || status=$?
outputs=$(sqlite_sys_output) || die "libsqlite3-sys's build script did not run"
cat $outputs
grep -q '^cargo:rustc-link-lib=static=sqlcipher$' $outputs || die "sqlcipher is not linked statically"
grep -qF "cargo:rustc-link-search=$SQLCIPHER_LIB_DIR" $outputs || die "the prefix is not searched"
! grep -q qrdecoy $outputs || die "the decoy was taken"
app=$(grep -l 'rustc-link-lib=static=libcrypto' target/debug/build/quietrabbit-*/output) ||
  die "quietrabbit's build.rs did not finish"
cat $app | grep 'rustc-link-'

if [ "$status" -ne 0 ]; then
  python - "$work/messages.json" <<'PY'
import json, sys

errors, other = 0, []
for line in open(sys.argv[1], encoding="utf-8"):
    message = json.loads(line)
    if message.get("reason") != "compiler-message":
        continue
    body = message["message"]
    if body["level"] != "error":
        continue
    files = [s["file_name"].replace("\\", "/") for s in body["spans"] if s["is_primary"]]
    if not files:
        continue
    errors += 1
    if not all(f.startswith("src/ollama_") for f in files):
        other.append(body.get("rendered") or body["message"])
print(f"{errors} compile errors, {len(other)} outside the Ollama files")
for text in other:
    print(text)
sys.exit(1 if other or not errors else 0)
PY
fi
echo "gate: build.rs accepted the prefix and libsqlite3-sys links it"
