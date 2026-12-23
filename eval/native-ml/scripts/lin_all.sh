#!/bin/bash
export DOCKER_HOST=unix:///work/native-ml/colima/mlproof/docker.sock; cd /work/native-ml
docker rm -f setup >/dev/null 2>&1
docker run --name setup --platform linux/arm64 debian:trixie bash -c 'set -e; dpkg --add-architecture amd64; apt-get update; apt-get install -y --no-install-recommends build-essential g++-x86-64-linux-gnu cmake ninja-build git curl ca-certificates libclang-dev clang python3 zip unzip pkg-config file time perl libstdc++6:amd64; curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal; /root/.cargo/bin/rustup target add x86_64-unknown-linux-gnu' > out/docker_build.log 2>&1 || { tail -5 out/docker_build.log; exit 1; }
docker commit -c 'ENV PATH=/root/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin' setup mlproof; docker rm setup
for a in arm64 amd64; do docker rm -f ydf-$a >/dev/null 2>&1; docker run -d --name ydf-$a -v /work/native-ml:/w -v mlproof-build:/build mlproof /w/bin/lin_ydf.sh $a 3; done
