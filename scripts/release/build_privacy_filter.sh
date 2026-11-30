#!/usr/bin/env bash
# Clones the pinned privacy-filter.cpp and ggml, applies the repo's patch and
# builds, for the Linux release job (items.id=1000, decisions.id=982).
#
#   build_privacy_filter.sh <new checkout directory, outside this repo>
#
# Then: PRIVACY_FILTER_LIB_DIR=<checkout>/build/release-portable
#
# The commits and the patch's hash come from scripts/privacy_filter/pins.json.
# The commits are what is trusted, so PF_CLONE_URL and GGML_CLONE_URL may name
# other copies of the repositories. The cmake commands are
# build_gate::PF_CMAKE_COMMANDS (tests/build_gate.rs checks it), with the job
# count bounded; .claude/rules/privacy-filter-build.md explains them.
#
# Needs git, python3, cmake 3.25 or later, make and a C++ compiler.
set -euo pipefail

die() {
  echo "error: $*" >&2
  exit 1
}

repo=$(cd "$(dirname "$0")/../.." && pwd -P)
pins="$repo/scripts/privacy_filter/pins.json"

[ $# -eq 1 ] || die "usage: $0 <new checkout directory>"
[ ! -e "$1" ] || die "$1 already exists"
parent=$(cd "$(dirname "$1")" && pwd -P)
checkout="$parent/$(basename "$1")"
case "$checkout/" in
"$repo"/*) die "the checkout must be outside the repository" ;;
esac

pin() {
  python3 -I -c 'import json, sys
value = json.load(open(sys.argv[1]))
for key in sys.argv[2:]:
    value = value[key]
print(value)' "$pins" "$@"
}
pf_url=$(pin privacy_filter_cpp url)
pf_commit=$(pin privacy_filter_cpp commit)
ggml_url=$(pin ggml url)
ggml_commit=$(pin ggml commit)
ggml_path=$(pin ggml submodule_path)
patch="$repo/scripts/privacy_filter/$(pin patch file)"
patch_sha=$(pin patch sha256)

echo "$patch_sha  $patch" | sha256sum --check --quiet || die "the patch does not match pins.json"

git clone -q --no-checkout "${PF_CLONE_URL:-$pf_url}" "$checkout"
cd "$checkout"
git checkout -q --detach "$pf_commit"
[ "$(git rev-parse HEAD)" = "$pf_commit" ] || die "privacy-filter.cpp is not at $pf_commit"

# The pinned tree must name the pinned ggml, from the pinned place.
recorded=$(git ls-tree HEAD "$ggml_path" | awk '{print $3}')
[ "$recorded" = "$ggml_commit" ] || die "the tree records ggml $recorded, pins.json $ggml_commit"
declared=$(git config --file .gitmodules "submodule.$ggml_path.url")
[ "$declared" = "$ggml_url" ] || die ".gitmodules names $declared, pins.json $ggml_url"

git submodule -q init -- "$ggml_path"
allow=()
if [ -n "${GGML_CLONE_URL:-}" ]; then
  git config "submodule.$ggml_path.url" "$GGML_CLONE_URL"
  # git refuses a local path for a submodule unless told otherwise.
  allow=(-c protocol.file.allow=always)
fi
git "${allow[@]}" submodule -q update -- "$ggml_path"
[ "$(git -C "$ggml_path" rev-parse HEAD)" = "$ggml_commit" ] || die "ggml is not at $ggml_commit"

git apply "$patch"

# `-j "$(nproc)"`: a bare -j lets make start every compile at once, which can
# run a CI runner out of memory.
cmake --preset release-portable \
  -DCMAKE_BUILD_WITH_INSTALL_RPATH=ON '-DCMAKE_INSTALL_RPATH=$ORIGIN' \
  -DPF_BUILD_TOOLS=OFF -DPF_BUILD_TESTS=OFF \
  "-DCMAKE_C_FLAGS=-ffile-prefix-map=$PWD=." \
  "-DCMAKE_CXX_FLAGS=-ffile-prefix-map=$PWD=."
cmake --build --preset release-portable --clean-first -j "$(nproc)"

out="$checkout/build/release-portable"
for built in libpf.a ggml/src/libggml-base.so.0 ggml/src/libggml.so.0; do
  [ -e "$out/$built" ] || die "the build did not produce $built"
done
echo "built: $out"
