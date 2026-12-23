#!/bin/bash
# in the container: check the Rust half and build OpenBLAS for each processor family
export ML_PROOF=/w CARGO_HOME=/build/cargo CARGO_TARGET_DIR=/build/target
cp -r /w/src/openblas /build/ob-arm64; cp -r /w/src/openblas /build/ob-amd64
mkdir -p /w/lib/arm64 /w/lib/amd64
O="NO_SHARED=1 NOFORTRAN=1 C_LAPACK=1 USE_THREAD=0 USE_OPENMP=0 DYNAMIC_ARCH=1 NO_LAPACKE=1 NO_CBLAS=1 NO_WARMUP=1"
( cd /build/ob-arm64 && time make -j3 libs netlib $O DYNAMIC_LIST="NEOVERSEN1 NEOVERSEV1" TARGET=ARMV8 ) > /w/out/ob_arm64.log 2>&1 && cp /build/ob-arm64/libopenblas*.a /w/lib/arm64/
( cd /build/ob-amd64 && time make -j3 libs netlib $O DYNAMIC_LIST="HASWELL SKYLAKEX ZEN" TARGET=PRESCOTT BINARY=64 CC=x86_64-linux-gnu-gcc HOSTCC=gcc CROSS=1 CROSS_SUFFIX=x86_64-linux-gnu- ) > /w/out/ob_amd64.log 2>&1 && cp /build/ob-amd64/libopenblas*.a /w/lib/amd64/
