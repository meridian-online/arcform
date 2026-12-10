# The hosted runner: one run of one pinned Protocol, then exit. Build it from the
# repository root:
#
#   docker build --platform linux/arm64 -f runner/Dockerfile \
#     --build-arg ARCFORM_SOURCE_COMMIT="$(git rev-parse HEAD)" -t arc-runner .
#
# docs/ARCHITECTURE.md ("The runner image") describes the inputs, the credential
# exchange and the console output.

ARG RUST_IMAGE=rust:1.99.1-slim-trixie@sha256:f6c4a35d21dbb3c89d7a8d056c193e94fc09037f2b58dd858b09c39a47dd02d7
ARG BASE_IMAGE=debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2

# ---- build: arc, linked against DuckDB's release library --------------------
FROM --platform=linux/arm64 ${RUST_IMAGE} AS build

# The DuckDB release arc links and runs SQL steps with: the shared library and
# the command line, each checked against the digest GitHub publishes for the
# release asset. One version throughout, the same pin as CI's DUCKDB_VERSION.
ARG DUCKDB_VERSION=v2.0.1
ARG DUCKDB_LIBS_SHA256=811e8b4d0226f5e531f583aadc798070ffb33b350e3823be563a2ebeb2c68593
ARG DUCKDB_CLI_SHA256=84e37891fcc45c887e30220f51a4914995cd8174139e87f8efd311ac83c956a7
# Parallel compile jobs; keep it low on a small machine.
ARG CARGO_BUILD_JOBS=4

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /duckdb
RUN set -eu; \
    base="https://github.com/duckdb/duckdb/releases/download/${DUCKDB_VERSION}"; \
    curl -fsSL -o libs.tar.gz "$base/duckdb-shared-libs-linux-arm64.tar.gz"; \
    echo "${DUCKDB_LIBS_SHA256}  libs.tar.gz" | sha256sum -c -; \
    curl -fsSL -o cli.tar.gz "$base/duckdb-cli-linux-arm64.tar.gz"; \
    echo "${DUCKDB_CLI_SHA256}  cli.tar.gz" | sha256sum -c -; \
    tar -xzf libs.tar.gz; tar -xzf cli.tar.gz; rm libs.tar.gz cli.tar.gz; \
    chmod 0755 duckdb; test -f libduckdb.so

ENV DUCKDB_LIB_DIR=/duckdb DUCKDB_INCLUDE_DIR=/duckdb LD_LIBRARY_PATH=/duckdb

WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src src
COPY skills skills
COPY operators operators
COPY tests/fixtures tests/fixtures
# The commit these files come from, which `arc --version` and every run log name.
# Declared here, after the downloads, so a new commit reuses their cached layers.
# The image copies no `.git`, so pass it: --build-arg ARCFORM_SOURCE_COMMIT=$(git rev-parse HEAD).
# Left empty, the image's arc names no commit.
ARG ARCFORM_SOURCE_COMMIT=
RUN ARCFORM_SOURCE_COMMIT="${ARCFORM_SOURCE_COMMIT}" \
    cargo build --release --locked --bin arc --jobs "${CARGO_BUILD_JOBS}" \
 && install -m 0755 target/release/arc /usr/local/bin/arc \
 && /usr/local/bin/arc --version \
 && rm -rf target

# ---- tools: what open-dataset Protocols run beside arc ------------------------
FROM --platform=linux/arm64 ${BASE_IMAGE} AS tools

# uv runs the Python scripts `op: uv@1` steps carry; finetype types and checks
# columns for `datapackage_describe` and `finetype_validate`, the second loading
# finetype's DuckDB extension, built on DuckDB's stable C API so it loads into the
# release arc links. Each
# download is checked against the digest GitHub publishes for the release asset.
ARG UV_VERSION=0.13.12
ARG UV_SHA256=33566e9a9736a658745e843cae59e9d749c46b370ec1a96394a1bbae4cfc64bc
ARG FINETYPE_VERSION=v0.6.69
ARG FINETYPE_SHA256=0461f1c235bdb9d3c70a6a16a52a862775e30898187a14260100764e973b04e0
ARG FINETYPE_EXTENSION_SHA256=04af7fce4ba744dfd35a48f993679cd24581807469e6627f2035c5adc10ec166

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /tools
RUN set -eu; \
    curl -fsSL -o uv.tar.gz \
      "https://github.com/astral-sh/uv/releases/download/${UV_VERSION}/uv-aarch64-unknown-linux-gnu.tar.gz"; \
    echo "${UV_SHA256}  uv.tar.gz" | sha256sum -c -; \
    tar -xzf uv.tar.gz --strip-components=1 uv-aarch64-unknown-linux-gnu/uv; \
    base="https://github.com/meridian-online/finetype/releases/download/${FINETYPE_VERSION}"; \
    curl -fsSL -o finetype.tar.gz "$base/finetype-${FINETYPE_VERSION}-aarch64-unknown-linux-gnu.tar.gz"; \
    echo "${FINETYPE_SHA256}  finetype.tar.gz" | sha256sum -c -; \
    tar -xzf finetype.tar.gz finetype; \
    curl -fsSL -o finetype.duckdb_extension \
      "$base/finetype-${FINETYPE_VERSION}-aarch64-unknown-linux-gnu.duckdb_extension"; \
    echo "${FINETYPE_EXTENSION_SHA256}  finetype.duckdb_extension" | sha256sum -c -; \
    rm uv.tar.gz finetype.tar.gz; \
    chmod 0755 uv finetype; chmod 0644 finetype.duckdb_extension

# ---- runtime ----------------------------------------------------------------
FROM --platform=linux/arm64 ${BASE_IMAGE}

# curl exchanges and renews the credential and uploads the console output (signing with
# --aws-sigv4), jq reads the exchange's replies, git fetches the pinned commit,
# setpriv (util-linux) runs the Protocol as an unprivileged user, and pkill and
# pgrep (procps) stop what it leaves running before its outputs are uploaded.
# python3 is the interpreter uv runs a Protocol's scripts with, so a run needs
# no Python download.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl git jq procps python3 util-linux \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --uid 10001 --user-group --shell /usr/sbin/nologin protocol

COPY --from=build /duckdb/libduckdb.so /usr/local/lib/libduckdb.so
COPY --from=build /duckdb/duckdb /usr/local/bin/duckdb
COPY --from=build /usr/local/bin/arc /usr/local/bin/arc
COPY --from=tools /tools/uv /tools/finetype /usr/local/bin/
COPY --from=tools /tools/finetype.duckdb_extension /usr/local/lib/finetype/finetype.duckdb_extension
# Where `finetype_validate` finds the extension. The entrypoint passes it on to
# the Protocol's steps, whose environment is otherwise built from nothing.
ENV FINETYPE_DUCKDB_EXT=/usr/local/lib/finetype/finetype.duckdb_extension
RUN ldconfig && arc --version && duckdb --version && command -v setpriv pkill pgrep \
 && python3 --version && uv --version && finetype --version \
 && duckdb -unsigned -c "LOAD '${FINETYPE_DUCKDB_EXT}'"
COPY runner/entrypoint.sh /usr/local/bin/arc-runner

# The entrypoint starts as root so the credential it holds is out of the
# Protocol's reach; it runs every Protocol step as `protocol`.
ENTRYPOINT ["/usr/local/bin/arc-runner"]
