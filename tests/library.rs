//! The `library` tests: they use the published crate, or files of the repository, and never
//! start `arc`, so they also build with `--no-default-features`. `cli.rs` says where a
//! new test file goes.

mod history_per_file;
mod plugin_manifests;
mod public_surface;
mod report_parse;
mod spec_contract;
mod step_list_reads;
mod transport_free_reading;
mod yaml_splice;
