#!/bin/bash
# in the container: $1 = arm64 | amd64
[ -d /build/ydf-$1 ] || cp -r /w/src/ydf /build/ydf-$1; cp -rf /w/src/ydf/arc_* /build/ydf-$1/; cd /build/ydf-$1; rm -f bazel-*
export USE_BAZEL_VERSION=7.7.0
X=; [ $1 = amd64 ] && X="--platforms=//arc_x86:linux_x86_64 --extra_toolchains=//arc_x86:tc"
( time /w/tools/bazelisk-linux-arm64 --output_user_root=/build/bz-$1 build --jobs=$2 --config=linux_cpp17 --copt=-fPIC $X --experimental_cc_static_library //arc_capi:ydf_static ) > /w/out/ydf_lin_$1.log 2>&1
rc=$?; mkdir -p /w/lib/$1; cp -f bazel-bin/arc_capi/libydf_static.a /w/lib/$1/; exit $rc
