//! The short-lived DuckDB connections arc opens in its own process (the DuckLake code,
//! the run state, the contract and check readers, `arc inspect`, `parquet_export`),
//! each of which runs a few queries and drops.
//!
//! DuckDB 2.0 reads scan data ahead of the query on its async worker threads
//! (`read_ahead_depth`, on by default). A read-ahead task holds handles to the blocks
//! it prefetches, and a worker can still be dropping a finished task after the query
//! has returned. When the database closes in that window, as it does when a
//! connection is dropped straight after a query on an attached catalogue, the worker
//! frees block handles that point into the database just closed, and the process
//! dies with SIGSEGV. The crash showed up as an intermittent SIGSEGV in the
//! DuckLake tests on Linux, with a worker thread inside `ReadAheadIOTask`'s
//! destructor while the test's thread was closing the database.
//!
//! Read-ahead covers native storage, Parquet and CSV scans alike, so any connection
//! that scans and is then dropped is exposed, not only a DuckLake one. These
//! connections run a few small queries each (SQL steps run in a `duckdb` subprocess,
//! not here), so read-ahead buys them nothing, and turning it off closes the window.
//! Open every in-process connection through this module. No DuckDB release after
//! v2.0.1 (2026-11-20) names a fix for the close race, so the setting stays.

/// `config` with scan read-ahead turned off.
pub(crate) fn without_read_ahead(config: duckdb::Config) -> duckdb::Result<duckdb::Config> {
    config.with("read_ahead_depth", "0")
}

/// A file-backed DuckDB with scan read-ahead turned off.
pub(crate) fn open(path: &std::path::Path) -> duckdb::Result<duckdb::Connection> {
    open_with_flags(path, duckdb::Config::default())
}

/// A file-backed DuckDB opened with `config`, and scan read-ahead turned off.
pub(crate) fn open_with_flags(
    path: &std::path::Path,
    config: duckdb::Config,
) -> duckdb::Result<duckdb::Connection> {
    without_read_ahead(config).and_then(|config| duckdb::Connection::open_with_flags(path, config))
}

/// An in-memory DuckDB with scan read-ahead turned off.
pub(crate) fn open_in_memory() -> duckdb::Result<duckdb::Connection> {
    open_in_memory_with_flags(duckdb::Config::default())
}

/// An in-memory DuckDB opened with `config`, and scan read-ahead turned off.
pub(crate) fn open_in_memory_with_flags(
    config: duckdb::Config,
) -> duckdb::Result<duckdb::Connection> {
    without_read_ahead(config).and_then(duckdb::Connection::open_in_memory_with_flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_ahead_is_off() {
        let conn = open_in_memory().unwrap();
        let depth: i64 = conn
            .query_row("SELECT current_setting('read_ahead_depth')", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(depth, 0);
    }

    #[test]
    fn a_file_backed_connection_has_read_ahead_off() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open(&dir.path().join("x.duckdb")).unwrap();
        let depth: i64 = conn
            .query_row("SELECT current_setting('read_ahead_depth')", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(depth, 0);
    }

    #[test]
    fn a_plain_connection_reads_ahead() {
        // The default this module exists to override: if DuckDB stops reading ahead
        // by default, the reason above no longer holds.
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let depth: i64 = conn
            .query_row("SELECT current_setting('read_ahead_depth')", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_ne!(depth, 0);
    }
}
