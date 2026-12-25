//! finetype_validate (gate) — the fail-closed DRIFT GATE that makes finetype's typed
//! schema LOAD-BEARING, not just post-hoc descriptive. Where datapackage_describe
//! *describes* the built Parquet, this *enforces* it: it checks every column of the
//! terminal Parquet against a self-derived JSON-Schema contract.
//!
//! IN-ENGINE (no subprocess). The gate opens a throwaway in-memory DuckDB, LOADs the
//! finetype DuckDB extension, and runs `crate::table_validate::validate_view` over the
//! Parquet view against the JSON Schema file. Standard JSON Schema constraints for
//! `integer`, `number`, `boolean`, and `string` properties (including numeric bounds
//! `minimum`/`maximum`/`exclusiveMinimum`/`exclusiveMaximum`/`multipleOf`, `enum`,
//! `const`, `minLength`/`maxLength`, and RE2-compatible `pattern` rules) are evaluated
//! natively in vectorised DuckDB SQL; columns needing FineType extension semantics
//! (check-digit verification via `x-finetype-label`, non-RE2 patterns, or complex
//! JSON Schema combinators) delegate to `finetype_validate_text` once per distinct
//! non-null value. Any rejecting row → the run fails closed, and the offending columns
//! and bounded offending-value samples are logged first. Running the extension
//! in-process (vs shelling a `finetype` CLI) means the gate needs no `finetype`/`duckdb`
//! on PATH: it resolves the extension from a per-step `extension:` override (joined to
//! the Protocol folder when relative), else the `FINETYPE_DUCKDB_EXT` env var, else
//! DuckDB's vetted community `finetype` extension (loaded from DuckDB's local extension
//! cache, or installed on first use).
//!
//! The contract per dataset is derived from that dataset's OWN produced Parquet (or
//! written with standard JSON Schema types and bounds). Because it is derived from the
//! data, every current row validates: the gate is a PASS-THROUGH today and a TRIPWIRE
//! for future Runs (a value outside a closed enum, a length or numeric range break, a
//! shape or check-digit break → rejects → the run fails). NULLs (and empty/whitespace/
//! `"null"` strings, matching FineType's null semantics) are skipped — no not-null
//! enforcement.
//!
//! CHECK-ONLY is load-bearing for byte-equivalence: the gate READS the Parquet via
//! `read_parquet` and never rewrites/reorders/drops rows, so the published bytes are
//! unchanged. `allow_unsigned_extensions` MUST be an open-time flag (a runtime `SET`
//! fails), so the connection is opened with it via `open_in_memory_with_flags`.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::{OpAssets, OpContext, Operator};

pub(super) struct FinetypeValidate;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct FinetypeValidateConfig {
    /// Built Parquet to check (a `reads` asset — orders the gate downstream of the
    /// step that produces it, so a rebuilt Parquet re-triggers the gate). Resolved
    /// against ctx.dir.
    parquet: String,
    /// Self-derived JSON-Schema contract to check against (a `reads` asset). Resolved
    /// against ctx.dir.
    schema: String,
    /// OPTIONAL per-step override for the finetype DuckDB extension path. A relative
    /// path resolves against `ctx.dir` (the Protocol folder). When omitted, arc checks
    /// `FINETYPE_DUCKDB_EXT`, then falls back to DuckDB's community `finetype` extension.
    /// NOT a data asset — deliberately excluded from `assets()`, so manifests that omit
    /// it don't churn and lineage is unchanged.
    #[serde(default)]
    pub(super) extension: Option<String>,
}

impl FinetypeValidateConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("finetype_validate: invalid `with:` config: {}", e))
        })
    }
}

impl Operator for FinetypeValidate {
    fn name(&self) -> &'static str {
        "finetype_validate"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = FinetypeValidateConfig::parse(with)?;
        // A gate produces no artifact (check-only). It READS both the Parquet — which
        // orders it downstream of the export that produces it (so a rebuilt Parquet
        // re-triggers the gate via stale-propagation) — and the schema contract.
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.parquet.clone(), crate::asset_kind::AssetKind::File);
        assets.record_reads(cfg.schema.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = FinetypeValidateConfig::parse(with)?;
        let parquet = ctx.dir.join(&cfg.parquet);
        let schema = ctx.dir.join(&cfg.schema);

        // The contract must exist before opening DuckDB or loading the extension: a
        // deleted or never-written schema file is a deterministic misconfiguration
        // → non-retryable `StepExecution`, like a missing explicit extension.
        if !schema.is_file() {
            return Err(Error::StepExecution {
                step: "finetype_validate".to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "finetype_validate: no schema file at {} (resolved relative to \
                         Protocol folder {}); write the contract there or fix `schema:` \
                         in the step",
                        schema.display(),
                        ctx.dir.display()
                    ),
                ),
            });
        }

        // Locate the finetype DuckDB extension (per-step override relative to ctx.dir,
        // else FINETYPE_DUCKDB_EXT, else DuckDB's community extension). A missing
        // explicit file path is a deterministic misconfiguration → non-retryable.
        let ext = finetype_ext_path(cfg.extension.as_deref(), ctx.dir)?;

        let conn = open_finetype_connection(&ext).map_err(gate_failed)?;
        // View the terminal Parquet — read-only, so the published bytes are untouched.
        conn.execute_batch(&format!(
            "CREATE OR REPLACE TEMP VIEW _ftv AS SELECT * FROM read_parquet('{}');",
            sql_lit(&parquet.display().to_string())
        ))
        .map_err(|e| gate_failed(format!("read_parquet {}: {e}", parquet.display())))?;

        let validated =
            crate::table_validate::validate_view(&conn, "_ftv", &schema).map_err(gate_failed)?;

        let mut total_rejects: i64 = 0;
        let mut offenders: Vec<(String, i64, i64, String)> = Vec::new();
        for crate::table_validate::FtColumnReport {
            column,
            total,
            rejects,
            message,
        } in &validated.report
        {
            total_rejects += *rejects;
            if *rejects > 0 {
                offenders.push((column.clone(), *total, *rejects, message.clone()));
            }
        }

        if total_rejects > 0 {
            // The refusal carries the subject, the clause and an example — everything
            // the reader's next two questions ask for ("which column?", "what value?"),
            // all of it already in hand at the moment the gate decides to refuse. It
            // goes in `StepFailed.stderr` and NOWHERE else: that field is what
            // `Error`'s Display prints and therefore the only channel that survives
            // anything wrapping `arc`. A second copy on `eprintln!` used to carry the
            // per-column line and is deliberately gone — one failure, one report.
            let mut detail = format!(
                "finetype_validate: {} column(s) drifted from {} ({} rejecting row(s))",
                offenders.len(),
                cfg.schema,
                total_rejects
            );
            for (col, total, rejects, msg) in &offenders {
                detail.push_str(&format!(
                    "\n  ✗ {col}: {rejects}/{total} row(s) reject — {}",
                    elide(msg, DRIFT_MESSAGE_WIDTH)
                ));
                match validated.sample_offending_values(&conn, "_ftv", col, DRIFT_SAMPLE_LIMIT) {
                    Ok((values, distinct_total)) => {
                        let sample = DriftSample {
                            values,
                            distinct_total,
                            limit: DRIFT_SAMPLE_LIMIT,
                        };
                        detail.push_str(&format!("\n{}", sample.render()));
                    }
                    // A sampling query that fails must not turn an actionable drift
                    // refusal into a confusing one: the column, the counts and the
                    // validator's sample message above are already reported, so say
                    // what could not be sampled and keep going.
                    Err(e) => detail.push_str(&format!(
                        "\n      offending values unavailable for {col}: {e}"
                    )),
                }
            }
            return Err(Error::StepFailed {
                step: String::new(), // runner rewrites with the step name
                code: 1,
                stderr: detail,
            });
        }

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

/// How many DISTINCT offending values a drift refusal reports per column. Bounded on
/// purpose: a column whose every row rejects would otherwise print the whole column
/// into a step error. The number is printed in the message, and the message says the
/// list was cut when it was, so the reader is never left guessing whether five was all
/// of them.
pub(super) const DRIFT_SAMPLE_LIMIT: usize = 5;

/// How wide a single offending value is allowed to print before it is elided. A cell
/// can hold a whole document; the point is to recognise the value, not to transport it.
pub(super) const DRIFT_VALUE_WIDTH: usize = 120;

/// How wide the validator's sample message may print. It quotes the offending value
/// back inside a sentence, so it is exactly as unbounded as the cell is — bounding the
/// sampled values and not this one would leave the whole document in the refusal after
/// all. Wider than [`DRIFT_VALUE_WIDTH`] because the value arrives wrapped in prose.
pub(super) const DRIFT_MESSAGE_WIDTH: usize = 200;

/// The bounded evidence behind one drifted column: up to [`DRIFT_SAMPLE_LIMIT`] distinct
/// offending values, the clause each failed, how many rows carry it, and how many
/// distinct offenders there were in total (so the message can say the list was cut).
pub(super) struct DriftSample {
    /// (value, constraint token, rows carrying it), most-frequent first.
    pub(super) values: Vec<(String, String, i64)>,
    /// Distinct (value, clause) pairs that reject — `values.len()` before the bound.
    pub(super) distinct_total: i64,
    /// The bound that was applied, so the rendered line can state it.
    pub(super) limit: usize,
}

impl DriftSample {
    pub(super) fn render(&self) -> String {
        if self.values.is_empty() {
            // The validation plan counted rejects for this column but the offending-value
            // query found none — a real disagreement, worth saying rather than printing an
            // empty list that reads like "no values".
            return "      offending values: none re-derived (reject count and \
                    offending-value query disagree)"
                .to_string();
        }
        let cut = if (self.values.len() as i64) < self.distinct_total {
            format!(" — list cut at the {} shown", self.limit)
        } else {
            String::new()
        };
        let rendered: Vec<String> = self
            .values
            .iter()
            .map(|(v, clause, n)| format!("'{}' ×{n} [{clause}]", elide(v, DRIFT_VALUE_WIDTH)))
            .collect();
        format!(
            "      offending values, {} of {} distinct{}: {}",
            self.values.len(),
            self.distinct_total,
            cut,
            rendered.join(", ")
        )
    }
}

/// Truncate a value for display on a character boundary, marking that it was cut.
pub(super) fn elide(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    let head: String = s.chars().take(width).collect();
    format!("{head}…")
}

/// Where the finetype DuckDB extension comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FinetypeExtension {
    /// An explicit extension file from `extension:` (joined to the Protocol folder
    /// when relative) or from `FINETYPE_DUCKDB_EXT`.
    File(PathBuf),
    /// No explicit file path was given: load `finetype` from DuckDB's local extension
    /// cache, or install it from DuckDB's vetted community repository on first use.
    Community,
}

/// Resolve the finetype DuckDB extension source for the in-engine gate: a per-step
/// `extension:` override (relative paths joined to `protocol_dir`), else the
/// `FINETYPE_DUCKDB_EXT` env var, else DuckDB's community `finetype` extension. A
/// missing explicit path is a deterministic misconfiguration → NON-retryable
/// [`Error::StepExecution`] (a bad path must never burn a 4 h job's retries — parity
/// with the old missing `finetype` CLI case).
fn finetype_ext_path(config_ext: Option<&str>, protocol_dir: &Path) -> Result<FinetypeExtension> {
    resolve_finetype_ext(config_ext, Some(protocol_dir)).map_err(|(kind, message)| {
        Error::StepExecution {
            step: "finetype_validate".to_string(),
            source: std::io::Error::new(kind, message),
        }
    })
}

/// Where to load the finetype DuckDB extension from: `config_ext` if given (joined to
/// `protocol_dir` when relative), else `FINETYPE_DUCKDB_EXT`, else DuckDB's community
/// `finetype` extension. An explicit path with nothing at it fails closed with the
/// error kind and an actionable message naming the missing path (and the Protocol
/// folder when resolved relative to it).
pub(crate) fn resolve_finetype_ext(
    config_ext: Option<&str>,
    protocol_dir: Option<&Path>,
) -> std::result::Result<FinetypeExtension, (std::io::ErrorKind, String)> {
    let env_ext = std::env::var("FINETYPE_DUCKDB_EXT").ok();
    resolve_finetype_ext_from(config_ext, protocol_dir, env_ext.as_deref())
}

pub(super) fn resolve_finetype_ext_from(
    config_ext: Option<&str>,
    protocol_dir: Option<&Path>,
    env_ext: Option<&str>,
) -> std::result::Result<FinetypeExtension, (std::io::ErrorKind, String)> {
    if let Some(raw) = config_ext.filter(|p| !p.trim().is_empty()) {
        let raw_path = Path::new(raw);
        let (path, relative_to) = match (raw_path.is_relative(), protocol_dir) {
            (true, Some(dir)) => (dir.join(raw_path), Some(dir)),
            _ => (raw_path.to_path_buf(), None),
        };
        if !path.exists() {
            let msg = match relative_to {
                Some(dir) => format!(
                    "finetype DuckDB extension not found at {} (resolved relative to Protocol \
                     folder {}); place the extension there, set FINETYPE_DUCKDB_EXT, or remove \
                     `extension:` to use DuckDB's community finetype extension",
                    path.display(),
                    dir.display()
                ),
                None => format!(
                    "finetype DuckDB extension not found at {}; check `extension:` in the step, \
                     set FINETYPE_DUCKDB_EXT, or remove `extension:` to use DuckDB's community \
                     finetype extension",
                    path.display()
                ),
            };
            return Err((std::io::ErrorKind::NotFound, msg));
        }
        return Ok(FinetypeExtension::File(path));
    }

    if let Some(raw) = env_ext.filter(|p| !p.trim().is_empty()) {
        let path = PathBuf::from(raw);
        if !path.exists() {
            return Err((
                std::io::ErrorKind::NotFound,
                format!(
                    "finetype DuckDB extension not found at {} (from FINETYPE_DUCKDB_EXT); \
                     check FINETYPE_DUCKDB_EXT, or unset it to use DuckDB's community finetype \
                     extension",
                    path.display()
                ),
            ));
        }
        return Ok(FinetypeExtension::File(path));
    }

    Ok(FinetypeExtension::Community)
}

/// A throwaway in-memory DuckDB with the finetype extension loaded.
///
/// For an explicit file path, unsigned extensions are allowed at open time (a runtime
/// `SET allow_unsigned_extensions` is rejected) so locally built extensions load. For
/// the community extension, DuckDB first tries `LOAD finetype;` from its local cache
/// (working offline and accepting an already-cached build regardless of its install
/// origin) and falls back to `INSTALL finetype FROM community; LOAD finetype;` on
/// first use.
pub(crate) fn open_finetype_connection(
    ext: &FinetypeExtension,
) -> std::result::Result<duckdb::Connection, String> {
    let FinetypeExtension::File(ext) = ext else {
        return open_finetype_community();
    };
    let config = duckdb::Config::default()
        .allow_unsigned_extensions()
        .map_err(|e| format!("configure duckdb: {e}"))?;
    let conn = crate::scratch_duckdb::open_in_memory_with_flags(config)
        .map_err(|e| format!("open in-memory duckdb: {e}"))?;
    conn.execute_batch(&format!("LOAD '{}';", sql_lit(&ext.display().to_string())))
        .map_err(|e| format!("LOAD finetype extension {}: {e}", ext.display()))?;
    Ok(conn)
}

fn open_finetype_community() -> std::result::Result<duckdb::Connection, String> {
    let conn = crate::scratch_duckdb::open_in_memory()
        .map_err(|e| format!("open in-memory duckdb: {e}"))?;
    load_finetype_community(&conn).map(|()| conn)
}

pub(super) fn load_finetype_community(
    conn: &duckdb::Connection,
) -> std::result::Result<(), String> {
    let Err(load_err) = conn.execute_batch("LOAD finetype;") else {
        return Ok(());
    };
    conn.execute_batch("INSTALL finetype FROM community; LOAD finetype;")
        .map_err(|install_err| {
            format!(
                "could not install or load the finetype DuckDB extension from the \
                 community repository (LOAD failed: {load_err}; INSTALL/LOAD failed: \
                 {install_err}). Check your network connection, run \
                 `duckdb -c \"INSTALL finetype FROM community\"`, or set \
                 FINETYPE_DUCKDB_EXT (or `extension:` in a finetype_validate step) \
                 to a local finetype.duckdb_extension file"
            )
        })
}

/// Map an in-engine gate failure (duckdb open / LOAD / query) to the retryable
/// [`Error::StepFailed`], matching the old shell-out's "finetype error exit → retryable"
/// posture (the runner rewrites the empty `step` with the step name).
fn gate_failed(msg: String) -> Error {
    Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("finetype_validate: {msg}"),
    }
}

/// Escape single quotes for a SQL string literal — used when interpolating filesystem
/// paths into `LOAD`/`read_parquet`/`finetype_validate`.
pub(super) fn sql_lit(s: &str) -> String {
    s.replace('\'', "''")
}
