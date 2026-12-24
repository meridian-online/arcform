//! `opendal_list@1`: list the files a storage service or a file server holds, as one
//! Parquet row each.
//!
//! Parquet, so that a listing which finds nothing still has its columns and their types.
//! It runs on every run, since what it lists changes without the Protocol changing.

use serde::Deserialize;
use serde_yaml::Value;

use super::table_cells::check_relative_path;
use super::{OpAssets, OpContext, Operator, store};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::storage::{OpendalCredential, ParsedStorageUri};

const NAME: &str = "opendal_list";

fn default_recursive() -> bool {
    true
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct OpendalListConfig {
    /// Where to look: a URL naming a bucket, a folder or the start of a key.
    from: String,
    /// The Parquet file to write, relative to the manifest directory.
    to: String,
    // Read only by `run`, which a build without the feature leaves out.
    #[cfg_attr(not(feature = "opendal"), allow(dead_code))]
    #[serde(default = "default_recursive")]
    pub(super) recursive: bool,
    #[serde(default)]
    pub(super) credential: Option<OpendalCredential>,
}

impl OpendalListConfig {
    pub(super) fn parse(with: &Value) -> Result<(Self, ParsedStorageUri)> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        check_relative_path(NAME, "to", &cfg.to)?;
        let mut place = store::parse_place(NAME, "from", &cfg.from, cfg.credential.as_ref())?;
        // A server lists a folder, never the start of a name.
        if store::has_folders(&place.scheme)
            && !place.prefix.is_empty()
            && !place.prefix.ends_with('/')
        {
            place.prefix.push('/');
        }
        Ok((cfg, place))
    }
}

pub(super) struct OpendalList;

impl Operator for OpendalList {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn ingress(&self) -> bool {
        true
    }

    fn always_runs(&self) -> bool {
        true
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let (cfg, _) = OpendalListConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.to, AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let (cfg, _) = OpendalListConfig::parse(with)?;
        Ok(cfg.credential.map(|c| c.requirements()).unwrap_or_default())
    }

    #[cfg(not(feature = "opendal"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("opendal")
    }

    #[cfg(not(feature = "opendal"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(super::transport_missing(NAME, NAME, "opendal"))
    }

    #[cfg(feature = "opendal")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let (cfg, place) = OpendalListConfig::parse(with)?;
        let out = super::table_cells::ready_dest(NAME, "to", ctx.dir, &cfg.to)?;
        let store = store::Store::open(
            NAME,
            &place.scheme,
            &place.bucket,
            cfg.credential.as_ref(),
            None,
            ctx,
        )?;
        let files = store.list(&place.prefix, cfg.recursive)?;
        let at = format!("{}://{}", place.scheme, place.bucket);

        super::table_cells::write_beside(NAME, &out, |part| {
            write_parquet(&at, &files, part)
                .map_err(|e| super::fetch_failed(format!("{NAME}: write {}: {e}", cfg.to)))
        })?;
        Ok(StepOutput {
            stderr: format!("listed {} file(s)\n", files.len()),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

/// Write one row per file to `out`, the store's address being `at`.
#[cfg(feature = "opendal")]
fn write_parquet(at: &str, files: &[store::Stored], out: &std::path::Path) -> duckdb::Result<()> {
    let conn = crate::scratch_duckdb::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE files (path VARCHAR, size BIGINT, modified BIGINT, etag VARCHAR)",
    )?;
    {
        let mut rows = conn.appender("files")?;
        for file in files {
            rows.append_row(duckdb::params![
                file.path,
                file.size.and_then(|size| i64::try_from(size).ok()),
                file.modified,
                file.etag,
            ])?;
        }
        rows.flush()?;
    }
    let quoted = |text: &str| format!("'{}'", text.replace('\'', "''"));
    conn.execute_batch(&format!(
        "COPY (SELECT {at} || '/' || path AS uri, path, \
         regexp_extract(path, '[^/]*$') AS name, size, \
         to_timestamp(modified / 1000000) AS last_modified, etag \
         FROM files ORDER BY path) TO {out} (FORMAT parquet)",
        at = quoted(at),
        out = quoted(&out.to_string_lossy()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(from: &str) -> String {
        let with = serde_yaml::from_str(&format!("from: {from}\nto: build/files.parquet")).unwrap();
        OpendalListConfig::parse(&with).unwrap().1.prefix
    }

    #[test]
    fn a_server_lists_a_folder_and_a_bucket_the_start_of_a_key() {
        assert_eq!(prefix("ftp://files.example/raw"), "raw/");
        assert_eq!(prefix("webhdfs://files.example:9870/raw/"), "raw/");
        assert_eq!(prefix("ftp://files.example"), "");
        assert_eq!(prefix("s3://bucket/raw/2026-"), "raw/2026-");
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn a_listing_keeps_its_columns_and_types_with_rows_and_without() {
        let dir = tempfile::tempdir().unwrap();
        // The quote checks that neither the address nor the path ends the SQL text early.
        let out = dir.path().join("it's.parquet");
        let read = |sql: &str| -> String {
            crate::scratch_duckdb::open_in_memory()
                .unwrap()
                .query_row(
                    &sql.replace(
                        "FILE",
                        &format!("'{}'", out.display().to_string().replace('\'', "''")),
                    ),
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let types = "SELECT string_agg(column_name || ' ' || column_type, ', ') \
                     FROM (DESCRIBE SELECT * FROM FILE)";
        let columns = "uri VARCHAR, path VARCHAR, name VARCHAR, size BIGINT, \
                       last_modified TIMESTAMP WITH TIME ZONE, etag VARCHAR";

        write_parquet("s3://bucket", &[], &out).unwrap();
        assert_eq!(read(types), columns);

        let file = store::Stored {
            path: "raw/a.csv".to_string(),
            size: Some(12),
            modified: Some(1_700_000_000_250_000),
            etag: None,
        };
        write_parquet("s3://bucket", &[file], &out).unwrap();
        assert_eq!(read(types), columns);
        assert_eq!(
            read(
                "SELECT concat_ws('|', uri, path, name, size, epoch_us(last_modified), \
                 coalesce(etag, 'none')) FROM FILE"
            ),
            "s3://bucket/raw/a.csv|raw/a.csv|a.csv|12|1700000000250000|none"
        );
    }
}
