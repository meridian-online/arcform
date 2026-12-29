//! The `tools` tests: files with an `#[ignore]`d test, which needs something a machine
//! might lack, such as `uv`, the network, a DuckDB extension or a model. The rest of their
//! tests run with every `cargo test`.
//!
//! CI runs the ignored ones in the jobs that have what they need (`test-duckdb-lineage`,
//! `test-uv-operators`, `libpostal`), and locally you can run a file at a time with
//! `cargo test --test tools <file>:: -- --include-ignored`. One whose reason starts
//! `not run by CI:` is left to a person. `cli.rs` says where a new test file goes.

mod common;

mod arc_test;
mod chart_render;
mod connections;
mod database;
mod database_operations;
mod database_serve;
mod database_write;
mod extension_operations;
mod file_readers;
mod finetype_validate;
mod frictionless_validate;
mod highs;
mod hmmlearn;
mod image_embed;
mod ml_operations;
mod names_and_addresses;
mod reader_parity;
mod script_operators;
mod sink_operations;
mod sklearn_linear;
mod sklearn_mlp_rules;
mod spatial_operations;
mod splink;
mod stats_operations;
mod statsforecast_surprise;
mod table_profile;
mod text_extract;
mod umap_project;
mod uv_operator;
mod vetted_extensions;
mod ydf;
