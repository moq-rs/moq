#!/usr/bin/env bash
# Builds moxygen's programs, at the commit in REVISION, into target/interop/moxygen.
# folly, fizz, wangle, mvfst and proxygen come with it, at the commits that moxygen
# names. It needs git, CMake, Ninja, a C++20 compiler, and the libraries that
# moxygen's standalone/install-system-deps.sh installs:
#
#   build.sh fetch    only gets the sources, so that this script can run
#   build.sh          gets them and builds
#
#   MOXYGEN_REVISION  another commit, tag or branch
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
target=$(cd "$here/../../.." && pwd)/target/interop
source=$target/src/moxygen
revision=${MOXYGEN_REVISION:-$(cat "$here/REVISION")}
programs=(moqrelayserver moqdateserver moqtextclient moqchatclient
  moqtest_server moqtest_client moqtest_publisher moq_interop_client)

mkdir -p "$source" "$target/moxygen"
cd "$source"
[ -d .git ] || git init --quiet
git fetch --quiet --depth 1 https://github.com/facebookexperimental/moxygen "$revision"
git checkout --quiet --force FETCH_HEAD
[ "${1:-}" = fetch ] && exit
# Without this, `moqchatclient` crashes when GCC has built it: see README.md.
git apply "$here/chat.patch"

build=$target/build/moxygen
# The date server and the client are samples, which the standalone build leaves out.
cmake -S standalone -B "$build" -G Ninja \
  -DCMAKE_BUILD_TYPE=Release -DBUILD_TESTS=OFF -DBUILD_SAMPLES=ON
cmake --build "$build" --target "${programs[@]}"
for program in "${programs[@]}"; do
  found=$(find "$build" -type f -name "$program" -perm -u+x | head -n 1)
  install -m 755 "$found" "$target/moxygen/$program"
  strip "$target/moxygen/$program"
done
echo "built $target/moxygen"
