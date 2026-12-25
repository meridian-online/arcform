# Contributing to arcform

Thank you for helping. This guide says what you can send, how to build and test arc, and what we check in a review. To add a capability to arc or to your own Protocol, start with [Extending arc](docs/EXTENDING.md).

## What you can send

**Send these directly.** They need no discussion first:

- a bug report, with the smallest Protocol or command that shows the problem
- a bug fix, with a test that fails without it
- a documentation fix
- a test
- a DuckDB extension for the [vetted list](docs/VETTED_EXTENSIONS.md), as [Extending arc](docs/EXTENDING.md#nominate-an-extension) describes

**Open an issue first for a new feature.** That includes a new operator, a new operation and a new command. Use the [operator or feature proposal](https://github.com/meridian-online/arcform/issues/new?template=proposal.yml), and wait for a maintainer to agree before you write the code. A large feature that arrives without an issue may be closed without a review.

**Ask for a dataset, or report an error in one,** through the [open-analytics issue forms](https://github.com/meridian-online/open-analytics/issues/new/choose).

Operators from other people, as plug-ins, are something we intend to support after arc 1.0. There is no date or design yet. [Extending arc](docs/EXTENDING.md) covers what works today.

## Report a security problem

Please do not open a public issue. Email [hello@meridian.online](mailto:hello@meridian.online) with the version `arc --version` prints, the steps that show the problem, and what someone could do with it.

arc runs a Protocol's steps on your machine, as you, and does not sandbox them. A Protocol that does harm when you choose to run it is therefore not a vulnerability in arc, so read one you did not write before you run it.

## Using AI tools

You may use AI tools. We do too. The change is still yours:

- Understand each line you send, and be ready to explain it.
- Run the tests yourself.
- Write the issue or pull request in your own words.
- If a reviewer asks how you used AI, say so.

We close fully automated submissions, and changes their author cannot explain.

## Build and test

You need Rust (CI uses 1.94), Python 3, and both DuckDB's shared library and its command line, from the same release. arc is tested on DuckDB v2.0.1.

1. From [DuckDB's v2.0.1 release](https://github.com/duckdb/duckdb/releases/tag/v2.0.1), download `duckdb-shared-libs-<os>-<arch>.tar.gz` and `duckdb-cli-<os>-<arch>.tar.gz`, and unpack both into one directory. Homebrew's DuckDB may not work: its library can report a development version, and its command line can lack the tokeniser arc needs.
2. Point the build and the tests at that directory:

   ```sh
   export DUCKDB_LIB_DIR=/path/to/duckdb
   export DUCKDB_INCLUDE_DIR="$DUCKDB_LIB_DIR"
   export LD_LIBRARY_PATH="$DUCKDB_LIB_DIR"     # on Linux
   export DYLD_LIBRARY_PATH="$DUCKDB_LIB_DIR"   # on macOS
   export PATH="$DUCKDB_LIB_DIR:$PATH"
   ```

3. Install the three DuckDB extensions the tests expect to find. This needs the network:

   ```sh
   duckdb -c "INSTALL ducklake; INSTALL httpfs; INSTALL fts;"
   ```

4. Run what CI runs first:

   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   python3 -I scripts/check_wiring.py
   ```

   Add a new test file to `tests/cli.rs`, `tests/tools.rs` or `tests/library.rs`, whose opening comments say which. Cargo compiles only the files those three name, and the `[[test]]` targets in `Cargo.toml` that stand alone. Run one file's tests by its target and name, such as `cargo test --test cli checks::`, `cargo test --test tools uv_operator:: -- --include-ignored` or `cargo test --test library yaml_splice::`; add `--features mcp` for a file that opens with `#![cfg(feature = "mcp")]`.

5. If you changed `arc mcp` or a skill, also run `cargo test --workspace --features mcp`.
6. If you changed how arc reaches a database, object store, file server or web address, also run the tests against real ones. They need Docker, `uv` and, once, `duckdb -c "INSTALL postgres; INSTALL mysql;"`:

   ```sh
   scripts/test-services.sh up
   cargo test --features opendal --test live_services -- --include-ignored
   scripts/test-services.sh down
   ```

Some tests need `finetype` or its DuckDB extension, `uv`, or DuckDB's `excel` or `sqlite` extension. Most of those are skipped or marked as ignored on a machine without them, and [CI](.github/workflows/ci.yml) runs most of them on your pull request. Two groups run elsewhere, so a passing pull request does not cover them: the `text_embed` tests that need the `subtoken` extension run in [their own workflow](.github/workflows/text-embed-parity.yml), and the tests of the community build of FineType's extension run [at release](.github/workflows/release.yml). The tests in `tests/live_services.rs` are marked as ignored, each naming the service it needs, and CI runs them all. A few others run in no workflow, and the reason on each starts `not run by CI:`. If you change something these tests cover, say so in the pull request, and which of them you ran.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) describes how arc is put together. Read the section for the part you are changing.

## Before you open a pull request

- Keep it to one change, and say what it does and why.
- Read [REVIEW.md](REVIEW.md). It is the checklist we review against.
- Add a line under `[Unreleased]` in [CHANGELOG.md](CHANGELOG.md) if someone using arc would notice the change.
- Check the licence of each dependency you add. Permissive licences such as MIT, BSD and Apache-2.0 are fine. We do not accept GPL or AGPL dependencies. Name any other licence in the pull request so we can decide.
- Change an agent skill here, in [`skills/`](skills/). The `data-analysis-skills` repository is a copy made at each release.

## Licence

There is nothing to sign. You keep the copyright in your work, and you offer it under this repository's [MIT licence](LICENSE).
