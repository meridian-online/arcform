#!/bin/bash
# arc itself with its release features, without and with each library
export CARGO_TARGET_DIR=/build/target-arc; mkdir -p /build/x; rm -rf /build/x/arcsrc /build/x/probe; cp -r /w/arcsrc /w/probe /build/x/; cd /build/x/arcsrc; R=mcp,bundled-duckdb,opendal,libpostal; : > /w/out/arc_sizes.txt
apt-get install -y -qq autoconf automake libtool make >/dev/null 2>&1 || { apt-get update -qq; apt-get install -y -qq autoconf automake libtool make >/dev/null; }
for f in "" vc_ydf vc_lightgbm vc_prophet vc_mlpack vc_linfa vc_ydf,vc_lightgbm,vc_prophet,vc_mlpack,vc_linfa; do s=$SECONDS
 cargo build --release -j 4 --features "$R,$f" > /w/out/arc_build.log 2>&1 || { grep -A15 "^error" /w/out/arc_build.log | cut -c1-900 | head -40; echo "FAILED $f" >> /w/out/arc_sizes.txt; continue; }
 strip -o /tmp/a $CARGO_TARGET_DIR/release/arc; echo "${f:-base} $(stat -c '%s' $CARGO_TARGET_DIR/release/arc) stripped $(stat -c %s /tmp/a) $((SECONDS-s))s" >> /w/out/arc_sizes.txt; done
cp $CARGO_TARGET_DIR/release/arc /w/out/arc-arm64-all; cat /w/out/arc_sizes.txt
