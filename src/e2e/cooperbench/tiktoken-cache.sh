# Seed writable dependencies only after the episode commits its clean baseline.
export RUSTUP_HOME=/usr/local/rustup
export PATH=/usr/local/cargo/bin:$PATH
export CARGO_HOME=/work/.cargo CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=1
export TIKTOKEN_CACHE_DIR=/opt/cooperbench/tiktoken-bpe
if [ -d /work/repo/tiktoken ] && [ ! -e /work/.tiktoken-cache-ready ]; then
  cp -R --preserve=timestamps /opt/cooperbench/tiktoken-cargo /work/.cargo &&
  cp -R --preserve=timestamps /opt/cooperbench/tiktoken-target /work/repo/target &&
  cp /opt/cooperbench/rust-Cargo.lock /work/repo/Cargo.lock &&
  cp /opt/cooperbench/tiktoken-extension/*.so /work/repo/tiktoken/ &&
  touch /work/.tiktoken-cache-ready
fi
