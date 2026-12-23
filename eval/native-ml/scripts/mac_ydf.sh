#!/bin/bash
cd /work/native-ml/src/ydf
export CC=/work/native-ml/bin/clang-nosdk; time nice ../../bin/bz build --jobs=4 --config=macos --repo_env=CC=/work/native-ml/bin/clang-nosdk --action_env=CC=/work/native-ml/bin/clang-nosdk --macos_minimum_os=13.0 --experimental_cc_static_library //arc_capi:ydf_static > ../../out/ydf_mac_build.log 2>&1
rc=$?; tail -c 1800 ../../out/ydf_mac_build.log; ls -la bazel-bin/arc_capi/; exit $rc
