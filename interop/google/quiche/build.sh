#!/usr/bin/env bash
# Builds raw_moqt and QUICHE's own relay and chat, at the commit in REVISION, into
# target/interop/quiche.
# It needs git, a C++20 compiler and Bazelisk (or the Bazel of QUICHE's .bazelversion).
#
#   QUICHE_REVISION   another commit, tag or branch
#   BAZEL             the command, if it is not `bazel`
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
target=$(cd "$here/../../.." && pwd)/target/interop
source=$target/src/quiche
revision=${QUICHE_REVISION:-$(cat "$here/REVISION")}

# The sources are ours alone, so whatever was changed there goes.
mkdir -p "$source" "$target/quiche"
cd "$source"
[ -d .git ] || git init --quiet
git fetch --quiet --depth 1 https://github.com/google/quiche "$revision"
git checkout --quiet --force FETCH_HEAD
git apply "$here/BUILD.patch"
cp "$here/raw_moqt_bin.cc" quiche/quic/moqt/tools/

if [ "$(uname)" = Darwin ]; then
  # Without this, Bazel does not accept that the compiler reads SDKSettings.json.
  sdk=$(xcrun --show-sdk-path)
  export BAZEL_CXXOPTS="-std=c++20:-idirafter$sdk" BAZEL_CONLYOPTS="-idirafter$sdk"
fi
programs=(raw_moqt moqt_relay moq_chat)
"${BAZEL:-bazel}" build "${programs[@]/#///quiche:}"
for program in "${programs[@]}"; do
  install -m 755 "bazel-bin/quiche/$program" "$target/quiche/$program"
done
echo "built ${programs[*]} in $target/quiche"
