//! The `cli` tests: files that drive the built `arc` and have no `#[ignore]`d test. Set up
//! as CONTRIBUTING.md says first; a file that needs anything more says so at its top or on
//! the test.
//!
//! Cargo links one executable for each test target, and each links the whole crate, so
//! the files of this folder are modules of a few targets rather than a target each. One
//! file's tests run with `cargo test --test cli <file>::`.
//!
//! A new test file is named in one of three roots: here; in `tools.rs`, when it has an
//! `#[ignore]`d test; or in `library.rs`, when it needs no `arc` binary. A file whose tests
//! change this process's environment or working directory is a `[[test]]` of its own in
//! Cargo.toml instead, since the tests of one executable share a process. A file named
//! nowhere is never compiled; `scripts/check_wiring.py` fails on one.

mod common;

mod acquire_ddl_operations;
mod agent_mode;
mod append_rows;
mod archive_extract;
mod assets_cli;
mod assets_run;
mod bare_produces_ordering_token;
mod block_conditions;
mod block_lists;
mod blocks;
mod brewtrend_trend;
mod build_commit;
mod captured_operator_stderr;
mod chart_check;
mod checks;
mod cli_authoring;
mod column_operators;
mod command_allowed_programs;
mod command_step_artifact_staleness;
mod conflicted_copy;
mod copy_from_query;
mod datapackage_describe;
mod describe_write;
mod directory_produce_reported_missing;
mod duckdb_reader_switch;
mod duckdb_statement_forms;
mod ducklake_publish;
mod ducklake_write;
mod edit_contract;
mod engine_change_notice;
mod engine_contract;
mod extensions_ensure;
mod fetch_answers;
mod file_writers;
mod finetype_mcp;
mod history_cli_file;
mod history_contract;
mod history_log;
mod history_mcp;
mod history_merge;
mod history_move;
mod history_way_env;
mod init_from_descriptor;
mod join_tables;
mod lake_descriptor;
mod lake_edge_check;
mod lake_reference_index;
mod lambda_syntax;
mod mcp_operation_describe;
mod mcp_protocol_create;
mod mcp_stdout;
mod mcp_step_describe;
mod model_operations;
mod nested_statements;
mod operation_catalogue;
mod operation_model;
mod operation_read;
mod operation_record;
mod operation_update;
mod operator_record;
mod operator_secrets;
mod param_staleness;
mod protocol_read;
mod protocol_reading;
mod protocol_reference;
mod protocol_tree;
mod protocol_write_file;
mod read_file;
mod recognise_statement;
mod record_contract;
mod reduce_columns;
mod remote_reads;
mod report;
mod report_resolve;
mod run_dir_flag;
mod run_outputs;
mod run_protocol;
mod run_target;
mod secrets_cli;
mod secrets_scrubbing;
mod shape_columns;
mod simulate_rows;
mod sink_execution;
mod skills;
mod skills_install;
mod sql_query;
mod sql_recognise;
mod sql_record;
mod sql_rewrite;
mod sql_step_timeout;
mod step_describe;
mod storage_ls;
mod table_describe;
mod table_function_lineage;
mod table_function_subquery;
mod table_operations;
mod target_readers;
mod telling_the_analyst;
mod terminal_output;
mod trailing_separator_asset;
mod umap_project_neighbors_bound;
mod unread_table_function;
mod user_agent;
mod waits;
mod working_database;
