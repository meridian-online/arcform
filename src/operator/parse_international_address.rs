//! `parse_international_address@1`: split addresses from any country into their parts with
//! libpostal, a statistical parser trained on OpenStreetMap and OpenAddresses.
//!
//! libpostal's C source is compiled into arc under the `libpostal` feature. Its model,
//! about 1.9 GB on disk, is the `libpostal` asset pack, which the run downloads once for
//! the machine and hands to the step verified.

// Only `run` needs libpostal; the rest checks and describes the step in every build.
#![cfg_attr(not(feature = "libpostal"), allow(dead_code))]

use serde::Deserialize;
use serde_yaml::Value;

use super::{PackRequirement, column_transform};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::{OpAssets, OpContext, Operator};
use column_transform::{
    NewColumn, validate_column_name, validate_distinct_tables, validate_table_ref,
};

const NAME: &str = "parse_international_address";

/// The asset pack holding libpostal's data directory.
pub(crate) const PACK: &str = "libpostal";

/// Every label libpostal's parser gives a part of an address, from the smallest place to
/// the largest. Each becomes one column, named with the step's `prefix`.
const LABELS: [&str; 20] = [
    "house",
    "category",
    "near",
    "house_number",
    "road",
    "unit",
    "level",
    "staircase",
    "entrance",
    "po_box",
    "postcode",
    "suburb",
    "city_district",
    "city",
    "island",
    "state_district",
    "state",
    "country_region",
    "country",
    "world_region",
];

fn default_prefix() -> String {
    "address_".to_string()
}

/// Typed `with:` configuration for `parse_international_address@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParseInternationalAddressConfig {
    /// Source table or view in the pipeline database.
    input: String,
    /// Destination table created or replaced in the pipeline database.
    output: String,
    /// Column of `input` holding one-line addresses.
    column: String,
    /// Text before each new column's name. Default: `address_`.
    #[serde(default = "default_prefix")]
    prefix: String,
}

impl ParseInternationalAddressConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        validate_table_ref(NAME, "output", &cfg.output)?;
        validate_distinct_tables(NAME, &cfg.input, &cfg.output)?;
        validate_column_name(NAME, "column", &cfg.column)?;
        if !cfg.prefix.is_empty() {
            validate_column_name(NAME, "prefix", &cfg.prefix)?;
        }
        Ok(cfg)
    }

    fn added(&self) -> Vec<NewColumn> {
        LABELS
            .map(|label| NewColumn {
                name: format!("{}{label}", self.prefix),
                sql_type: "VARCHAR",
            })
            .into()
    }
}

/// `parts`, as libpostal labels them, in the order of [`LABELS`]. A label it gives twice,
/// as it can for an address naming two roads, keeps both, in the address's order.
fn arranged(parts: &[(String, String)]) -> Vec<duckdb::types::Value> {
    LABELS
        .iter()
        .map(|label| {
            let given: Vec<&str> = parts
                .iter()
                .filter(|(l, _)| l == label)
                .map(|(_, part)| part.as_str())
                .collect();
            column_transform::text((!given.is_empty()).then(|| given.join(" ")))
        })
        .collect()
}

/// Set once a load has failed. The library frees a half-loaded parser but keeps the pointer
/// to it, so freeing it again, or loading again, would touch freed memory.
#[cfg(feature = "libpostal")]
static LOAD_FAILED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// libpostal's parser with its data loaded.
///
/// The library keeps its model in process-wide state and is not thread-safe, so a `Parser`
/// holds the crate's lock from before the model loads until after it is freed, and one
/// exists at a time. Freeing it matters: a run holds the model's memory for this step only.
#[cfg(feature = "libpostal")]
struct Parser {
    _lock: std::sync::MutexGuard<'static, libpostal_sys::InitializationState>,
}

#[cfg(feature = "libpostal")]
impl Parser {
    fn load(data_dir: &std::path::Path) -> std::result::Result<Self, String> {
        let failed = || {
            format!(
                "libpostal could not load its data from {}; run `arc assets verify {PACK}`",
                data_dir.display()
            )
        };
        let dir = data_dir
            .to_str()
            .and_then(|dir| std::ffi::CString::new(dir).ok())
            .ok_or_else(|| format!("{} is not a UTF-8 path", data_dir.display()))?;
        let lock = libpostal_sys::GLOBAL_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if LOAD_FAILED.get().is_some() {
            return Err(failed());
        }
        // SAFETY: the lock is held, no load has failed in this process, `dir` is
        // NUL-terminated and outlives both calls, and the library only reads it.
        let loaded = unsafe {
            libpostal_sys::libpostal_setup_datadir(dir.as_ptr().cast_mut())
                && libpostal_sys::libpostal_setup_parser_datadir(dir.as_ptr().cast_mut())
        };
        if !loaded {
            // Whatever did load is left in memory: see `LOAD_FAILED`.
            LOAD_FAILED.get_or_init(|| ());
            return Err(failed());
        }
        Ok(Parser { _lock: lock })
    }

    /// The parts of `address` as (label, text), in the order they come in it.
    fn parse(&self, address: &str) -> std::result::Result<Vec<(String, String)>, String> {
        // The library stops at a NUL, so what follows one would be dropped unseen.
        let address = std::ffi::CString::new(address.replace('\0', " "))
            .map_err(|e| format!("address cannot be read: {e}"))?;
        // SAFETY: the parser is loaded and the lock held for as long as `self` lives.
        // `address` is NUL-terminated and outlives the call. A non-null response holds
        // `num_components` labels and components, each a NUL-terminated string the
        // library owns until the response is destroyed, which happens once, after they
        // are copied.
        unsafe {
            let response = libpostal_sys::libpostal_parse_address(
                address.as_ptr().cast_mut(),
                libpostal_sys::libpostal_get_address_parser_default_options(),
            );
            if response.is_null() {
                return Err("libpostal could not parse the address".to_string());
            }
            let owned = |strings: *mut *mut std::ffi::c_char, i: usize| {
                std::ffi::CStr::from_ptr(*strings.add(i))
                    .to_string_lossy()
                    .into_owned()
            };
            let parts = (0..(*response).num_components as usize)
                .map(|i| {
                    (
                        owned((*response).labels, i),
                        owned((*response).components, i),
                    )
                })
                .collect();
            libpostal_sys::libpostal_address_parser_response_destroy(response);
            Ok(parts)
        }
    }
}

#[cfg(feature = "libpostal")]
impl Drop for Parser {
    fn drop(&mut self) {
        // SAFETY: a `Parser` exists only after both loads succeeded, the lock is still held,
        // and each teardown clears the pointers it frees.
        unsafe {
            libpostal_sys::libpostal_teardown_parser();
            libpostal_sys::libpostal_teardown();
        }
    }
}

/// Operator `parse_international_address@1`.
pub(crate) struct ParseInternationalAddress;

impl Operator for ParseInternationalAddress {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ParseInternationalAddressConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::Table);
        assets.record_produces(cfg.output, AssetKind::Table);
        Ok(assets)
    }

    fn required_packs(&self, _with: &Value) -> Result<Vec<PackRequirement>> {
        Ok(vec![PackRequirement {
            pack_id: PACK.to_string(),
            reason: "it holds the model that reads addresses from any country".to_string(),
        }])
    }

    #[cfg(not(feature = "libpostal"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("libpostal")
    }

    #[cfg(not(feature = "libpostal"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(super::transport_missing(NAME, NAME, "libpostal"))
    }

    #[cfg(feature = "libpostal")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        use std::time::Instant;
        let cfg = ParseInternationalAddressConfig::parse(with)?;
        // Loading the model counts towards the step's time, but cannot be interrupted.
        let deadline = ctx.timeout.map(|limit| Instant::now() + limit);
        let out_of_time =
            || deadline.is_some_and(|at| at.saturating_duration_since(Instant::now()).is_zero());
        let timeout = || Error::StepTimeout {
            step: ctx.step_name.to_string(),
        };
        if out_of_time() {
            return Err(timeout());
        }
        let parser =
            Parser::load(&ctx.pack(PACK)?.data_dir).map_err(|message| Error::StepExecution {
                step: NAME.to_string(),
                source: std::io::Error::other(message),
            })?;
        // An empty table has no row to check the time at.
        if out_of_time() {
            return Err(timeout());
        }
        let mut timed_out = false;
        let written = column_transform::derive_columns(
            column_transform::TableRewrite {
                op: NAME,
                db_path: ctx.db_path,
                input: &cfg.input,
                output: &cfg.output,
            },
            &[&cfg.column],
            &cfg.added(),
            |given| {
                if out_of_time() {
                    timed_out = true;
                    return Err("timed out".to_string());
                }
                match given[0].as_deref().map(str::trim) {
                    None | Some("") => Ok(arranged(&[])),
                    Some(address) => parser.parse(address).map(|parts| arranged(&parts)),
                }
            },
            |_| Ok(()),
        );
        if timed_out {
            return Err(timeout());
        }
        written?;
        Ok(StepOutput {
            stdout: None,
            stderr: String::new(),
            report: None,
            child_run: None,
        })
    }
}

/// What a step from `with` acts on, for the catalogue's plan test.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = ParseInternationalAddressConfig::parse(with)?;
    Ok(serde_json::json!({
        "input": cfg.input,
        "output": cfg.output,
        "column": cfg.column,
        "added": cfg.added().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run whose own limit is spent gives its next step no time at all. The context holds
    /// no model, so reaching for it fails in another way.
    #[cfg(feature = "libpostal")]
    #[test]
    fn a_step_with_no_time_left_stops_before_it_loads_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let env = std::collections::HashMap::new();
        let forwarded = std::sync::Mutex::new(Vec::new());
        let mut ctx = OpContext {
            dir: dir.path(),
            db_path: dir.path(),
            env: &env,
            dotenv: crate::operator::no_dotenv(),
            timeout: Some(std::time::Duration::ZERO),
            cache: None,
            packs: std::collections::HashMap::new(),
            step_name: "split_places",
            workspace_key: None,
            source_dir: dir.path(),
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &forwarded,
            rotated_secrets: None,
            secrets: crate::operator::ResolvedStepSecrets::empty(),
            strip_env: crate::operator::no_strip_env(),
            scrubber: crate::operator::no_scrubber(),
            parent_inputs: crate::operator::no_parent_inputs(),
            connection: None,
        };
        let with = serde_yaml::from_str("{ input: a, output: b, column: c }").unwrap();
        let stopped = ParseInternationalAddress.run(&with, &ctx).err();
        assert!(
            matches!(&stopped, Some(Error::StepTimeout { step }) if step == "split_places"),
            "{stopped:?}"
        );

        // With no limit the step goes on to ask for the model this context lacks.
        ctx.timeout = None;
        let stopped = ParseInternationalAddress.run(&with, &ctx).err();
        assert!(
            stopped
                .as_ref()
                .is_some_and(|e| !matches!(e, Error::StepTimeout { .. })),
            "{stopped:?}"
        );
    }

    #[test]
    fn a_label_given_twice_keeps_both_parts_in_order() {
        let part = |label: &str, text: &str| (label.to_string(), text.to_string());
        let row = arranged(&[
            part("road", "high st"),
            part("city", "leeds"),
            part("road", "mill lane"),
        ]);
        let at = |label| &row[LABELS.iter().position(|l| *l == label).unwrap()];
        assert_eq!(
            at("road"),
            &column_transform::text(Some("high st mill lane"))
        );
        assert_eq!(at("city"), &column_transform::text(Some("leeds")));
        assert_eq!(at("country"), &duckdb::types::Value::Null);
    }
}
