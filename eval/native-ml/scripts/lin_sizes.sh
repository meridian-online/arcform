#!/bin/bash
# bytes each library adds to a stripped release build of the test program
cd /build/probe; cp -r /w/probe/. .; rm -f src/main.rs.bak; : > /w/out/sizes_arm64.txt
grep -q '^\[workspace\]' Cargo.toml || echo '[workspace]' >> Cargo.toml
for f in "" ydf lightgbm prophet mlpack linfa; do s=$SECONDS; cargo build --release --no-default-features --features "$f" 2>&1 | grep -A9 "^error" ; echo "${f:-base} $(stat -c %s /build/target/release/probe) $((SECONDS-s))s" >> /w/out/sizes_arm64.txt; done; cat /w/out/sizes_arm64.txt
