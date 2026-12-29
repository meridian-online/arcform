//! Reading a table's rows as the few kinds of value the operators that write a table
//! outside DuckDB can hold (`stata_write` and `google_sheets_write`), and the checks
//! those operators share.
//!
//! Both formats keep every number as a double and have no list, struct or time of day,
//! so a value either would change is refused, naming the column and the cast that
//! settles it, rather than written as something else.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::operator::column_transform::quote_table_ref;

/// The largest whole number a double holds with every smaller one: 2^53.
#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
const EXACT_WHOLE: i64 = 9_007_199_254_740_992;

/// What a column's values are read as.
#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Whole,
    Number,
    Text,
    Boolean,
    /// Whole days since 1970-01-01.
    Date,
    /// Milliseconds since 1970-01-01, in UTC.
    Timestamp,
}

#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    pub(crate) name: String,
    pub(crate) kind: Kind,
    /// The type as `DESCRIBE` names it, such as `DECIMAL(18,2)`.
    duckdb_type: String,
}

/// One value: `Whole` carries a [`Kind::Whole`], [`Kind::Date`] or [`Kind::Timestamp`].
#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Cell {
    Missing,
    Whole(i64),
    Number(f64),
    Text(String),
    Boolean(bool),
}

/// The failure of a running step of the operator `op`.
pub(crate) fn failed(op: &str, message: impl std::fmt::Display) -> Error {
    Error::StepFailed {
        step: String::new(), // the runner puts the step's name here
        code: 1,
        stderr: format!("{op}: {message}"),
    }
}

/// The one read-only query that gives the rows of `table`, as a preview shows them.
pub(crate) fn preview_table(table: &str) -> String {
    format!("SELECT * FROM {}", quote_table_ref(table))
}

/// Refuse a `field` that is not a path to a file inside the Protocol's folder.
pub(crate) fn check_relative_path(op: &str, field: &str, path: &str) -> Result<()> {
    let refuse = |why: &str| {
        Err(Error::ManifestValidation(format!(
            "{op}: `{field}` {why}, not `{path}`"
        )))
    };
    if crate::asset_kind::is_remote(path) {
        return refuse("is a file on this machine");
    }
    let drive = path.as_bytes().get(1) == Some(&b':');
    if drive || path.contains('\\') || path.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return refuse(
            "is a path inside the Protocol's folder, written from that folder with `/` between \
             its names and no `.` or `..`",
        );
    }
    Ok(())
}

/// Refuse a fetch's `field` that names a file outside the Protocol's folder: an absolute
/// path, or one with `..`. A `.` or a doubled `/` changes nothing, so `./build/a.csv` is
/// taken. Only the path as written is read: a folder in it that is a symbolic link is
/// followed, since people link `build` to a larger drive.
pub(crate) fn check_fetch_dest(op: &str, field: &str, path: &str) -> Result<()> {
    // `./` first would hide an address or a drive from the checks on how a path starts.
    let named = path.trim_start_matches("./");
    let drive = named.as_bytes().get(1) == Some(&b':');
    let last = path.rsplit('/').next().unwrap_or_default();
    if crate::asset_kind::is_remote(named)
        || drive
        || path.starts_with('/')
        || path.contains('\\')
        || matches!(last, "" | ".")
        || path.split('/').any(|name| name == "..")
    {
        return Err(Error::ManifestValidation(format!(
            "{op}: `{field}` is a path to a file inside the Protocol's folder, written from \
             that folder with `/` between its names and no `..`, not `{path}`"
        )));
    }
    Ok(())
}

/// The file at `path` below `dir`, which the setting `field` names and the operator is
/// about to send somewhere. A symbolic link is followed only to a file in the folder, or
/// where arc itself linked one of the Protocol's `inputs`.
#[cfg(any(feature = "http-fetch", feature = "opendal", test))]
pub(crate) fn ready_source(
    op: &str,
    field: &str,
    ctx: &crate::operator::OpContext,
    path: &str,
) -> Result<PathBuf> {
    let file = crate::subflow::canonicalize_inside(ctx.dir, &ctx.dir.join(path))
        .or_else(|outside| {
            crate::subflow::resolve_staged_input(ctx.dir, ctx.parent_inputs, path)?.ok_or(outside)
        })
        .map_err(|e| failed(op, format!("`{field}`: {e}")))?;
    if !file.is_file() {
        return Err(failed(op, format!("`{field}`: {path} is not a file")));
    }
    Ok(file)
}

/// `dest` in the Protocol's folder `dir`, its parent made. Refused when a symbolic link
/// carries its folder out, or when `dest` is itself a link or a folder: the file is
/// written beside `dest` and renamed over it, so it has to be a name in a folder that is
/// inside, not wherever that name points. `dest` has passed [`check_relative_path`].
pub(crate) fn ready_dest(op: &str, field: &str, dir: &Path, dest: &str) -> Result<PathBuf> {
    super::packaged_script::refuse_protected_writes(op, &[(field, dest)], dir)?;
    let (folder, name) = dest.rsplit_once('/').unwrap_or((".", dest));
    let folder = crate::subflow::canonicalize_inside(dir, &dir.join(folder))
        .map_err(|e| failed(op, format!("`{field}`: {e}")))?;
    std::fs::create_dir_all(&folder)
        .map_err(|e| failed(op, format!("make {}: {e}", folder.display())))?;
    let path = folder.join(name);
    if std::fs::symlink_metadata(&path).is_ok_and(|there| !there.is_file()) {
        return Err(failed(
            op,
            format!("`{field}`: `{dest}` is a symbolic link or a folder, not a file to replace"),
        ));
    }
    Ok(path)
}

/// Write `dest` with `write`, through a file beside it, so a step that fails leaves the
/// last good file.
pub(crate) fn write_beside(
    op: &str,
    dest: &Path,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let part = crate::new_file::part_beside(dest);
    // Made new, so a symbolic link left at this name is not followed.
    crate::new_file::create_new_file(&part)
        .map_err(|e| failed(op, format!("make {}: {e}", part.display())))?;
    let done = write(&part).and_then(|()| {
        std::fs::rename(&part, dest)
            .map_err(|e| failed(op, format!("write {}: {e}", dest.display())))
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// The scale in a `DECIMAL(18,2)`, as `DESCRIBE` names it.
#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
fn scale_of(duckdb_type: &str) -> &str {
    duckdb_type
        .rsplit_once(',')
        .map_or("0", |(_, scale)| scale.trim_end_matches(')').trim())
}

/// The kind `duckdb_type`, as `DESCRIBE` names it, is read as, or `None` for one
/// neither format can hold.
#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
fn kind_of(duckdb_type: &str) -> Option<Kind> {
    if duckdb_type.ends_with(']') {
        return None;
    }
    Some(match duckdb_type.split('(').next().unwrap_or_default() {
        "TINYINT" | "SMALLINT" | "INTEGER" | "BIGINT" | "HUGEINT" | "UTINYINT" | "USMALLINT"
        | "UINTEGER" | "UBIGINT" | "UHUGEINT" => Kind::Whole,
        "FLOAT" | "DOUBLE" | "DECIMAL" => Kind::Number,
        "VARCHAR" | "ENUM" | "UUID" => Kind::Text,
        "BOOLEAN" => Kind::Boolean,
        "DATE" => Kind::Date,
        "TIMESTAMP"
        | "TIMESTAMP_S"
        | "TIMESTAMP_MS"
        | "TIMESTAMP_NS"
        | "TIMESTAMP WITH TIME ZONE" => Kind::Timestamp,
        _ => return None,
    })
}

/// The columns of `table`, refusing one of a type neither format can hold.
#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
pub(crate) fn columns(op: &str, conn: &duckdb::Connection, table: &str) -> Result<Vec<Column>> {
    let described = conn
        .prepare(&format!(
            "DESCRIBE SELECT * FROM {}",
            quote_table_ref(table)
        ))
        .and_then(|mut stmt| {
            stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<duckdb::Result<Vec<_>>>()
        })
        .map_err(|e| failed(op, format!("read `{table}`: {e}")))?;
    described
        .into_iter()
        .map(|(name, duckdb_type)| match kind_of(&duckdb_type) {
            Some(kind) => Ok(Column {
                name,
                kind,
                duckdb_type,
            }),
            None => Err(failed(
                op,
                format!(
                    "column \"{name}\" is of type {duckdb_type}, which has no counterpart here; \
                     cast it to VARCHAR first"
                ),
            )),
        })
        .collect()
}

/// Give each row of `table` to `each`, in the table's order.
#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
pub(crate) fn for_each_row(
    op: &str,
    conn: &duckdb::Connection,
    table: &str,
    columns: &[Column],
    mut each: impl FnMut(Vec<Cell>) -> Result<()>,
) -> Result<()> {
    let read = |e: duckdb::Error| failed(op, format!("read `{table}`: {e}"));
    let selected: Vec<String> = columns.iter().map(cell_sql).collect();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM {}",
            selected.join(", "),
            quote_table_ref(table)
        ))
        .map_err(read)?;
    let mut rows = stmt.query([]).map_err(read)?;
    while let Some(row) = rows.next().map_err(read)? {
        let cells = columns
            .iter()
            .enumerate()
            .map(|(i, column)| {
                Ok(match column.kind {
                    Kind::Whole | Kind::Date | Kind::Timestamp => {
                        row.get::<_, Option<i64>>(i)?.map(Cell::Whole)
                    }
                    Kind::Number => row.get::<_, Option<f64>>(i)?.map(Cell::Number),
                    Kind::Text => row.get::<_, Option<String>>(i)?.map(Cell::Text),
                    Kind::Boolean => row.get::<_, Option<bool>>(i)?.map(Cell::Boolean),
                }
                .unwrap_or(Cell::Missing))
            })
            .collect::<duckdb::Result<Vec<_>>>()
            .map_err(read)?;
        each(cells)?;
    }
    Ok(())
}

/// The SQL that reads `column` as its kind, failing on a value a double or a calendar
/// date cannot stand for.
#[cfg(any(feature = "file-writers", feature = "http-fetch"))]
fn cell_sql(column: &Column) -> String {
    let c = crate::contract::quote_ident(&column.name);
    let (holds, value, why) = match column.kind {
        Kind::Text => return format!("CAST({c} AS VARCHAR)"),
        Kind::Boolean => return c,
        Kind::Whole => {
            // DuckDB compares the widest unsigned type with a negative number by a cast
            // that its largest values fail.
            let holds = if column.duckdb_type.starts_with('U') {
                format!("{c} <= {EXACT_WHOLE}")
            } else {
                format!("{c} BETWEEN -{EXACT_WHOLE} AND {EXACT_WHOLE}")
            };
            (
                holds,
                format!("CAST({c} AS BIGINT)"),
                "holds a whole number past 2^53, which would lose its last digits",
            )
        }
        Kind::Number => {
            // A decimal is compared by its digits: cast straight back, a double is
            // multiplied up to the column's scale, which alone changes 16400.1 in a
            // DECIMAL(36,12). At the widest precision, since DuckDB reads `1e-05` into no
            // type without whole digits. Both sides of a missing value are missing, and
            // count as the same.
            let double = format!("CAST({c} AS DOUBLE)");
            let (holds, why) = if column.duckdb_type.starts_with("DECIMAL") {
                let scale = scale_of(&column.duckdb_type);
                (
                    format!(
                        "TRY_CAST(CAST({double} AS VARCHAR) AS DECIMAL(38,{scale})) \
                         IS NOT DISTINCT FROM {c}"
                    ),
                    "holds a decimal with more digits than a double keeps",
                )
            } else {
                (format!("isfinite({double})"), "holds NaN or an infinity")
            };
            (holds, double, why)
        }
        Kind::Date => (
            format!("isfinite({c})"),
            format!("CAST({c} - DATE '1970-01-01' AS BIGINT)"),
            "holds an infinite date",
        ),
        Kind::Timestamp => (
            format!("isfinite({c})"),
            // Whole-number division, rounded down by hand before 1970: `/` divides as
            // doubles, which moves 9999-12-31 23:59:59.999999 into the next year.
            format!("epoch_us({c}) // 1000 - CASE WHEN epoch_us({c}) % 1000 < 0 THEN 1 ELSE 0 END"),
            "holds an infinite timestamp",
        ),
    };
    format!(
        "CASE WHEN ({holds}) IS NOT FALSE THEN {value} ELSE error({}) END",
        crate::operator::sql_string_literal(&format!(
            "column \"{}\" {why}; cast it to VARCHAR first, or make those values NULL",
            column.name
        ))
    )
}

#[cfg(all(test, any(feature = "file-writers", feature = "http-fetch")))]
mod tests {
    use super::*;

    fn read(select: &str) -> Result<(Vec<Column>, Vec<Vec<Cell>>)> {
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch(&format!("CREATE TABLE t AS {select}"))
            .unwrap();
        let columns = columns("op", &conn, "t")?;
        let mut rows = Vec::new();
        for_each_row("op", &conn, "t", &columns, |row| {
            rows.push(row);
            Ok(())
        })?;
        Ok((columns, rows))
    }

    #[test]
    fn every_kind_is_read_with_its_missing_values() {
        let (columns, rows) = read(
            "SELECT * FROM (VALUES
             (1::UTINYINT, 1.25::DECIMAL(9,2), 'x', true, DATE '1969-12-31', TIMESTAMP '1969-12-31 23:59:59.9995', TIMESTAMPTZ '1970-01-01 10:00:00+10'),
             (NULL, NULL, NULL, NULL, NULL, NULL, NULL)) v(w, \"n \"\"q\", t, b, d, ts, tz)",
        )
        .unwrap();
        let kinds: Vec<Kind> = columns.iter().map(|c| c.kind).collect();
        assert_eq!(
            kinds,
            [
                Kind::Whole,
                Kind::Number,
                Kind::Text,
                Kind::Boolean,
                Kind::Date,
                Kind::Timestamp,
                Kind::Timestamp
            ]
        );
        assert_eq!(
            rows[0],
            [
                Cell::Whole(1),
                Cell::Number(1.25),
                Cell::Text("x".into()),
                Cell::Boolean(true),
                Cell::Whole(-1),
                Cell::Whole(-1),
                Cell::Whole(0),
            ]
        );
        assert_eq!(rows[1], vec![Cell::Missing; 7]);
    }

    /// Past 2255 a timestamp's microseconds are more than a double counts one by one.
    #[test]
    fn the_last_moment_of_a_far_year_stays_in_it() {
        let (_, rows) = read("SELECT TIMESTAMP '9999-12-31 23:59:59.999999' AS t").unwrap();
        assert_eq!(rows[0], [Cell::Whole(253_402_300_799_999)]);
    }

    /// The scale is far past what a double can count in, though the digits are few.
    #[test]
    fn a_short_decimal_is_read_at_any_scale() {
        let (_, rows) = read(
            "SELECT 16400.1::DECIMAL(36,12) AS a, 0.7::DECIMAL(38,20) AS b, \
             100000000000000000000::DECIMAL(38,2) AS c, NULL::DECIMAL(38,20) AS d, \
             0.00001::DECIMAL(5,5) AS e, 1.61::DECIMAL(36,20) AS f",
        )
        .unwrap();
        assert_eq!(
            rows[0],
            [
                Cell::Number(16400.1),
                Cell::Number(0.7),
                Cell::Number(1e20),
                Cell::Missing,
                Cell::Number(0.00001),
                Cell::Number(1.61)
            ]
        );
    }

    #[test]
    fn a_value_that_would_change_is_refused_naming_its_column() {
        for (select, why) in [
            ("SELECT 9007199254740993 AS big", "\"big\" holds a whole"),
            ("SELECT -9007199254740993 AS low", "\"low\" holds a whole"),
            (
                "SELECT 340282366920938463463374607431768211455::UHUGEINT AS huge",
                "\"huge\" holds a whole",
            ),
            (
                "SELECT 9007199254740993::DECIMAL(18,0) AS dec",
                "\"dec\" holds a decimal with more digits",
            ),
            (
                "SELECT 123456789012345678901.25::DECIMAL(38,2) AS wide",
                "\"wide\" holds a decimal with more digits",
            ),
            ("SELECT 'nan'::DOUBLE AS n", "\"n\" holds NaN"),
            (
                "SELECT 'infinity'::DATE AS d",
                "\"d\" holds an infinite date",
            ),
            (
                "SELECT '-infinity'::TIMESTAMP AS s",
                "\"s\" holds an infinite timestamp",
            ),
            ("SELECT [1] AS l", "\"l\" is of type INTEGER[]"),
            ("SELECT TIME '01:02:03' AS t", "\"t\" is of type TIME"),
            ("SELECT {'a': 1} AS s", "\"s\" is of type STRUCT"),
        ] {
            let refused = read(select).unwrap_err().to_string();
            assert!(refused.contains(why), "{select}: {refused}");
        }
    }

    #[test]
    fn a_path_outside_the_protocol_is_refused() {
        for path in [
            "",
            "/a.zip",
            "../a.zip",
            "a/../b.zip",
            "./a.zip",
            "a//b.zip",
            "a\\b.zip",
            "C:/a.zip",
            "s3://b/a.zip",
        ] {
            assert!(check_relative_path("op", "dest", path).is_err(), "{path}");
        }
        check_relative_path("op", "dest", "out/a b.zip").unwrap();
    }

    #[test]
    fn a_fetch_dest_is_a_file_named_below_the_protocols_folder() {
        for path in [
            "",
            ".",
            "./",
            "/a.csv",
            "//a.csv",
            "../a.csv",
            "a/../b.csv",
            "./../a.csv",
            "build/",
            "build/.",
            "a\\b.csv",
            "C:/a.csv",
            "s3://b/a.csv",
            "./s3://b/a.csv",
        ] {
            let refused = check_fetch_dest("op", "out", path).unwrap_err().to_string();
            assert!(refused.ends_with(&format!("not `{path}`")), "{refused}");
        }
        for path in [
            "a.csv",
            "./a.csv",
            "./build//a b.csv",
            "build/./a.csv",
            ".cache/a..b",
        ] {
            check_fetch_dest("op", "out", path).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dest_a_link_carries_outside_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();
        assert!(ready_dest("op", "dest", dir.path(), "out/a.zip").is_err());
        assert!(ready_dest("op", "dest", dir.path(), "made/here/a.zip").is_ok());
        assert!(dir.path().join("made/here").is_dir());
    }

    /// A link to the Protocol's own folder resolves inside it, but the file beside it
    /// would be one folder up.
    #[cfg(unix)]
    #[test]
    fn a_dest_that_is_a_link_or_a_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("folder.zip")).unwrap();
        std::fs::write(dir.path().join("kept.zip"), "kept").unwrap();
        for (link, to) in [("up.zip", "."), ("to.zip", "kept.zip"), ("gone.zip", "no")] {
            std::os::unix::fs::symlink(to, dir.path().join(link)).unwrap();
            assert!(
                ready_dest("op", "dest", dir.path(), link).is_err(),
                "{link}"
            );
        }
        assert!(ready_dest("op", "dest", dir.path(), "folder.zip").is_err());

        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ready = ready_dest("op", "dest", dir.path(), "kept.zip").unwrap();
        assert_eq!(ready, root.join("kept.zip"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_at_the_file_written_beside_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let kept = outside.path().join("kept.txt");
        std::fs::write(&kept, "kept").unwrap();
        let dest = dir.path().join("a.zip");
        std::os::unix::fs::symlink(&kept, dir.path().join("a.zip.part")).unwrap();

        write_beside("op", &dest, |part| {
            std::fs::write(part, "new").map_err(|e| failed("op", e.to_string()))
        })
        .unwrap();

        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
        assert!(!dest.is_symlink());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
        assert!(!dir.path().join("a.zip.part").exists());
    }
}
