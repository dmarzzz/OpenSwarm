#!/bin/sh
# Executed only in the image builder guest, never on the operator host.
set -eu
export CARGO_HOME=/work/.cargo CARGO_BUILD_JOBS=1
export TIKTOKEN_CACHE_DIR=/opt/cooperbench/tiktoken-bpe
mkdir -p /work "$CARGO_HOME" "$TIKTOKEN_CACHE_DIR"
cp -R /opt/cooperbench/repo /work/repo
cp /opt/cooperbench/rust-Cargo.lock /work/repo/Cargo.lock
cd /work/repo
cargo fetch --locked
export CARGO_NET_OFFLINE=true
python3.11 setup.py build_ext --inplace
# setup.py must not silently replace the operator's dependency graph.
cmp Cargo.lock /opt/cooperbench/rust-Cargo.lock
# Separate processes bound memory while the public loader verifies source hashes.
for encoding in gpt2 r50k_base p50k_base p50k_edit cl100k_base o200k_base; do
  python3.11 -c 'import sys, tiktoken; e=tiktoken.get_encoding(sys.argv[1]); assert e.decode(e.encode("baseline cache probe")) == "baseline cache probe"' "$encoding"
done
mkdir /opt/cooperbench/tiktoken-extension
cp tiktoken/*.so /opt/cooperbench/tiktoken-extension/
mv target /opt/cooperbench/tiktoken-target
mv /work/.cargo /opt/cooperbench/tiktoken-cargo
find /opt/cooperbench/tiktoken-bpe /opt/cooperbench/tiktoken-extension -type f -exec sha256sum {} + | sort > /opt/cooperbench/tiktoken-cache-sha256.txt
cd /
rm -rf /work/repo
