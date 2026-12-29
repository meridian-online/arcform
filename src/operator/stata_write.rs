//! `stata_write@1` writes a table to a Stata data file (`.dta`).
//!
//! `polars-readstat-rs` renames a column Stata does not allow without saying so, so such
//! a name is refused here, naming the ones to change.

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::validate_table_ref;
use crate::operator::table_cells::{check_relative_path, preview_table};
use crate::operator::{OpAssets, OpContext, Operator};

const NAME: &str = "stata_write";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StataWriteConfig {
    /// Table or view in the pipeline database.
    input: String,
    /// The `.dta` file to write, relative to the Protocol's folder.
    dest: String,
}

impl StataWriteConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        check_relative_path(NAME, "dest", &cfg.dest)?;
        if !cfg.dest.ends_with(".dta") {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `dest` must end in `.dta`, not `{}`",
                cfg.dest
            )));
        }
        Ok(cfg)
    }
}

pub(crate) struct StataWrite;

impl Operator for StataWrite {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = StataWriteConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::Table);
        assets.record_produces(cfg.dest, AssetKind::File);
        Ok(assets)
    }

    fn preview_sql(&self, with: &Value, _dir: &std::path::Path) -> Result<Option<String>> {
        Ok(Some(preview_table(&StataWriteConfig::parse(with)?.input)))
    }

    #[cfg(not(feature = "file-writers"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("file-writers")
    }

    #[cfg(not(feature = "file-writers"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(crate::operator::transport_missing(
            NAME,
            NAME,
            "file-writers",
        ))
    }

    #[cfg(feature = "file-writers")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        use crate::operator::table_cells::{failed, ready_dest, write_beside};

        let cfg = StataWriteConfig::parse(with)?;
        super::packaged_script::refuse_protected_writes(NAME, &[("dest", &cfg.dest)], ctx.dir)?;
        let conn = crate::scratch_duckdb::open(ctx.db_path)
            .map_err(|e| failed(NAME, format!("open db {}: {e}", ctx.db_path.display())))?;
        let frame = writer::frame(&conn, &cfg.input)?;
        let dest = ready_dest(NAME, "dest", ctx.dir, &cfg.dest)?;
        write_beside(NAME, &dest, |part| {
            polars_readstat_rs::stata::writer::StataWriter::new(part)
                .write_df(&frame)
                .map_err(|e| failed(NAME, format!("write {}: {e}", cfg.dest)))
                .and_then(|()| writer::check_complete(part))
        })?;
        Ok(StepOutput {
            stderr: format!("{NAME}: wrote {} row(s) to {}\n", frame.height(), cfg.dest),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

#[cfg(feature = "file-writers")]
mod writer {
    use polars_core::prelude::{
        Column as FrameColumn, DataFrame, DataType, IntoColumn, NamedFrom, Series, TimeUnit,
    };

    use super::NAME;
    use crate::error::Result;
    use crate::operator::table_cells::{Cell, Column, Kind, columns, failed, for_each_row};

    /// The rows of `table`, in the types the Stata writer takes. It narrows whole
    /// numbers to the smallest of Stata's types that holds a column.
    pub(super) fn frame(conn: &duckdb::Connection, table: &str) -> Result<DataFrame> {
        let columns = columns(NAME, conn, table)?;
        check_names(&columns)?;
        let mut values: Vec<Vec<Cell>> = vec![Vec::new(); columns.len()];
        for_each_row(NAME, conn, table, &columns, |row| {
            for (column, cell) in values.iter_mut().zip(row) {
                column.push(cell);
            }
            Ok(())
        })?;
        let frame = columns
            .iter()
            .zip(values)
            .map(|(column, cells)| series(column, cells))
            .collect::<polars_core::prelude::PolarsResult<Vec<FrameColumn>>>()
            .and_then(DataFrame::new_infer_height);
        frame.map_err(|e| failed(NAME, e))
    }

    /// Fail when the file at `path` lacks the tag the writer ends with. The crate drops
    /// its buffer without reporting a failed last write, so a full disk would otherwise
    /// pass as a finished file.
    pub(super) fn check_complete(path: &std::path::Path) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};

        const END: &[u8] = b"</stata_dta>";
        let mut tail = [0; END.len()];
        std::fs::File::open(path)
            .and_then(|mut file| {
                file.seek(SeekFrom::End(-(END.len() as i64)))
                    .and_then(|_| file.read_exact(&mut tail))
            })
            .and_then(|()| {
                if tail == END {
                    Ok(())
                } else {
                    Err(std::io::ErrorKind::UnexpectedEof.into())
                }
            })
            .map_err(|e| {
                failed(
                    NAME,
                    format!("the file was not written in full, as on a full disk: {e}"),
                )
            })
    }

    fn check_names(columns: &[Column]) -> Result<()> {
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        let allowed = polars_readstat_rs::stata::writer::pandas_make_stata_column_names(&names);
        let changed: Vec<String> = names
            .iter()
            .zip(&allowed)
            .filter(|(name, allowed)| name != allowed)
            .map(|(name, allowed)| format!("\"{name}\" (such as to {allowed})"))
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        Err(failed(
            NAME,
            format!(
                "Stata takes column names of up to 32 letters, digits and `_`, not starting with \
                 a digit nor one of its own words; rename {}",
                changed.join(", ")
            ),
        ))
    }

    fn series(
        column: &Column,
        cells: Vec<Cell>,
    ) -> polars_core::prelude::PolarsResult<FrameColumn> {
        let name = column.name.as_str().into();
        let whole = |cells: Vec<Cell>| -> Vec<Option<i64>> {
            cells
                .into_iter()
                .map(|cell| match cell {
                    Cell::Whole(v) => Some(v),
                    _ => None,
                })
                .collect()
        };
        Ok(match column.kind {
            Kind::Whole => Series::new(name, whole(cells)),
            Kind::Date => Series::new(name, whole(cells))
                .cast(&DataType::Int32)?
                .cast(&DataType::Date)?,
            Kind::Timestamp => Series::new(name, whole(cells))
                .cast(&DataType::Datetime(TimeUnit::Milliseconds, None))?,
            Kind::Number => Series::new(
                name,
                cells
                    .into_iter()
                    .map(|cell| match cell {
                        Cell::Number(v) => Some(v),
                        _ => None,
                    })
                    .collect::<Vec<Option<f64>>>(),
            ),
            Kind::Text => Series::new(
                name,
                cells
                    .into_iter()
                    .map(|cell| match cell {
                        Cell::Text(v) => Some(v),
                        _ => None,
                    })
                    .collect::<Vec<Option<String>>>(),
            ),
            Kind::Boolean => Series::new(
                name,
                cells
                    .into_iter()
                    .map(|cell| match cell {
                        Cell::Boolean(v) => Some(v),
                        _ => None,
                    })
                    .collect::<Vec<Option<bool>>>(),
            ),
        }
        .into_column())
    }
}

/// What a step with this `with:` acts on, for the tests that hold the schema to it.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = StataWriteConfig::parse(with)?;
    Ok(serde_json::json!({ "input": cfg.input, "dest": cfg.dest }))
}

#[cfg(all(test, feature = "file-writers"))]
mod tests {
    use super::*;

    fn frame(select: &str) -> Result<polars_core::prelude::DataFrame> {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!("CREATE TABLE t AS {select}"))
            .unwrap();
        writer::frame(&conn, "t")
    }

    #[test]
    fn a_file_cut_short_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.dta");
        let frame = frame("SELECT 1 AS id").unwrap();
        polars_readstat_rs::stata::writer::StataWriter::new(&file)
            .write_df(&frame)
            .unwrap();
        writer::check_complete(&file).unwrap();
        let whole = std::fs::read(&file).unwrap();
        for kept in [0, whole.len() - 1] {
            std::fs::write(&file, &whole[..kept]).unwrap();
            let refused = writer::check_complete(&file).unwrap_err().to_string();
            assert!(refused.contains("not written in full"), "{refused}");
        }
    }

    /// Read back by the crate's own reader: what each value is in the file, not what
    /// was handed to the writer.
    #[test]
    fn a_table_reads_back_from_the_file() {
        let written = frame(
            "SELECT * FROM (VALUES
             (1::BIGINT, 100000::BIGINT, 9007199254740992::BIGINT, 1.5::DOUBLE, 'café ', true, DATE '1959-12-31', TIMESTAMP '2026-01-02 03:04:05.678'),
             (NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
             (-3, 101, -1, -2.25, repeat('x', 3000), false, DATE '2026-02-03', TIMESTAMP '1900-01-01 00:00:00'))
             v(small, middle, large, amount, name, paid, day, seen)",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.dta");
        polars_readstat_rs::stata::writer::StataWriter::new(&path)
            .write_df(&written)
            .unwrap();
        let back = polars_readstat_rs::stata::StataReader::open(&path)
            .unwrap()
            .read()
            .missing_string_as_null(false)
            .finish()
            .unwrap();
        assert_eq!(back.get_column_names(), written.get_column_names());
        let shown = |row: usize| -> Vec<String> {
            back.columns()
                .iter()
                .map(|c| c.get(row).unwrap().to_string())
                .collect()
        };
        let first = shown(0);
        assert_eq!(first[..2], ["1", "100000"]);
        // Shown, a long number is shortened, so this one is read as it is held.
        let large = back.column("large").unwrap().f64().unwrap();
        assert_eq!(large.get(0), Some(9007199254740992.0));
        assert_eq!(first[3..6], ["1.5", "\"café \"", "1"]);
        assert_eq!(first[6], "1959-12-31");
        assert!(first[7].starts_with("2026-01-02 03:04:05.678"), "{first:?}");
        let third = shown(2);
        assert_eq!(third[4].len(), 3002);
        assert!(third[7].starts_with("1900-01-01 00:00:00"), "{third:?}");
        // Stata has no missing text: the file holds an empty one, which the reader gives
        // back as missing unless told not to, as it is above.
        let second = shown(1);
        assert_eq!(second[4], "\"\"");
        assert!(
            second
                .iter()
                .enumerate()
                .all(|(i, v)| i == 4 || v == "null"),
            "{second:?}"
        );
    }

    #[test]
    fn a_name_stata_does_not_allow_is_refused() {
        let refused = frame("SELECT 1 AS \"unit price\", 2 AS ok, 3 AS \"if\"")
            .unwrap_err()
            .to_string();
        assert!(refused.contains("\"unit price\""), "{refused}");
        assert!(refused.contains("\"if\""), "{refused}");
        assert!(!refused.contains("\"ok\""), "{refused}");
    }

    #[test]
    fn a_dest_that_is_no_stata_file_is_refused() {
        for dest in ["a.csv", "../a.dta", "s3://b/a.dta"] {
            let with = serde_yaml::from_str(&format!("{{input: t, dest: '{dest}'}}")).unwrap();
            assert!(StataWriteConfig::parse(&with).is_err(), "{dest}");
        }
    }
}
