//! Arcform — a local-first data pipeline engine.
//!
//! This crate is a binary first: `arc` runs pipelines. The library target exists for
//! one reason — a sibling tool that edits the same `arcform.yaml` must not carry its
//! own copy of the schema. Two schemas drift; one schema cannot. So the spec loader
//! and its validation are published here, and everything else stays private.
//!
//! **The published surface is [`spec`] and [`words`].** Read [`spec`] for the contract,
//! including what it guarantees, what it deliberately withholds, and why a consumer
//! should pin an exact version. [`words`] is what each operation arc holds is called:
//! its title, its sentence and the words other tools use for it, so a tool that lets
//! someone find an operation reads the same words arc does, and its stage, which a
//! tool can group operations by.
//!
//! One other item exists at the crate root, and it is not published: [`cli_main`], the
//! `arc` binary's entry point. It is compiled only under the `cli` feature, which is on
//! by default so that `cargo build` produces the binary. **Link this crate with
//! `default-features = false`** and the crate root exports [`spec`] and [`words`] and nothing else —
//! which is what a library consumer wants, since [`cli_main`] parses the *caller's*
//! `argv` and can terminate the caller's process.
//!
//! ```toml
//! [dependencies]
//! arcform = { version = "=0.4.0", default-features = false }
//! ```
//!
//! The engine itself — the runner, the DuckDB bridge, SQL introspection, the asset
//! graph, the operator catalog, the run contract, the registry client, the state
//! backend, the CLI — is private and is expected to change without notice. If you
//! need something from behind that line, ask for it to be added to [`spec`] rather
//! than reaching around; an item that is exported is an item this crate has to keep.

// Without the CLI the engine has no entry point, so every module behind the private
// line is dead by construction — `cargo build --no-default-features` would otherwise
// emit ~200 dead-code warnings for code that is doing exactly what it should. The
// default build still lints the whole tree.
#![cfg_attr(not(feature = "cli"), allow(dead_code))]

mod asset;
mod asset_kind;
mod author;
mod block;
mod block_tables;
mod bound_dir;
mod bridge;
mod chart_check;
mod chart_render;
mod check;
#[cfg(feature = "cli")]
mod cli;
mod connection;
mod contract;
mod database;
mod duckdb_lineage;
mod duckdb_tokens;
mod edit;
mod engine;
mod error;
mod extension_meta;
mod fetch_cache;
mod finetype_cli;
mod history;
mod ingress_meta;
mod inspect;
mod introspect;
mod lake;
mod local_assets;
mod manifest;
#[cfg(feature = "mcp")]
mod mcp;
mod new_file;
mod notify;
#[cfg(feature = "http-fetch")]
mod object;
mod operator;
mod owned_folder;
mod precondition;
mod protocol_files;
mod protocol_read;
mod protocol_reading;
mod protocol_test;
#[cfg(feature = "cli")]
mod protocol_tree;
mod record;
mod registry;
mod remote_freshness;
mod report;
mod report_parse;
mod report_resolve;
mod runner;
mod scratch_duckdb;
mod secrets;
#[cfg(feature = "opendal")]
mod sftp;
mod shell;
mod skills;
mod sql_tree;
mod state;
#[cfg(feature = "cli")]
mod step_describe;
mod storage;
mod subflow;
mod table_validate;
mod terminal;
mod user_agent;
mod working_db;

pub mod spec;
pub mod words;

/// The `arc` binary's entry point.
///
/// **Not part of the published contract**, and gated behind the `cli` feature so a
/// library consumer can compile it out entirely. It exists so `src/main.rs` can be a
/// three-line shim over this crate rather than a second compilation of the whole
/// tree.
///
/// Calling it is not a library operation: it parses **the calling process's**
/// `std::env::args` with `clap`, so an unrecognised argument prints `arc` usage to
/// stderr and exits; on a dispatch error it prints to stderr and calls
/// `std::process::exit`, with the code `Error::exit_code` gives that error — 1 for
/// "cannot run", 2 for "found a problem" (see that method's doc for the split).
/// Nothing but the binary should call it, and it may change or disappear at any time.
#[cfg(feature = "cli")]
#[doc(hidden)]
pub fn cli_main() {
    use clap::Parser;

    let cli = cli::Cli::parse();
    terminal::set_color_choice(cli.color.into());

    if let Err(err) = cli::dispatch(cli) {
        let rendered = match &err.scrubber {
            Some(scrubber) => scrubber.scrub(&err.error.to_string()),
            None => err.error.to_string(),
        };
        // `arc test` reads a child run's error from this file, not from its standard error.
        if let Some(path) = std::env::var_os(check::ERROR_FILE_ENV) {
            let _ = std::fs::write(path, rendered);
        }
        if !err.silent {
            match &err.scrubber {
                Some(scrubber) => terminal::eprintln_error_scrubbed(&err.error, scrubber),
                None => terminal::eprintln_error(&err.error),
            }
        }
        std::process::exit(
            err.exit_code_override
                .unwrap_or_else(|| err.error.exit_code()),
        );
    }
}
