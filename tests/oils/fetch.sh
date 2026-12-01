#!/bin/sh
# Download the Oils spec tests (Apache-2.0, https://github.com/oils-for-unix/oils)
# at a pinned commit into target/oils. Nothing is vendored into this repo.
# Run them with:  cargo run --release --example oils_spec [-- -v] [file-filter]
set -eu
commit=d114978ca467143f171a835cbcbe8ab6ccc009a7
root=$(cd "$(dirname "$0")/../.." && pwd)
dest=$root/target/oils
rm -rf "$dest" && mkdir -p "$dest"
curl -fsSL "https://codeload.github.com/oils-for-unix/oils/tar.gz/$commit" \
  | tar xz -C "$dest" --strip-components=1 \
      "oils-$commit/spec" "oils-$commit/bin" "oils-$commit/LICENSE.txt"
echo "Oils spec tests at $commit in $dest"
