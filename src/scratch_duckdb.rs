//! The short-lived in-memory DuckDB that arc's DuckLake code opens, attaches a
//! catalogue to, reads or writes, and drops.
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
//! These connections run one or two small queries each, so read-ahead buys them
//! nothing, and turning it off closes the window.

/// An in-memory DuckDB with scan read-ahead turned off.
pub(crate) fn open_in_memory() -> duckdb::Result<duckdb::Connection> {
    let config = duckdb::Config::default().with("read_ahead_depth", "0")?;
    duckdb::Connection::open_in_memory_with_flags(config)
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
