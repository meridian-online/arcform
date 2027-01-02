//! Publishing a Protocol's tables into a DuckLake catalogue held on S3-compatible
//! object storage (Cloudflare R2). Compiled under `http-fetch`, like `http_fetch`,
//! but for [`meta`]: the lake's operators are described and validated in every
//! build, and their `with:` config checks a table against the reserved schema and
//! reads its `on_descriptor_change`, both of which `meta` holds.

#[cfg(feature = "http-fetch")]
use std::cell::RefCell;
#[cfg(feature = "http-fetch")]
use std::sync::Arc;

#[cfg(feature = "http-fetch")]
pub(crate) mod store;

pub(crate) mod meta;

#[cfg(feature = "http-fetch")]
pub(crate) mod commit;

#[cfg(feature = "http-fetch")]
pub(crate) mod descriptor;

#[cfg(feature = "http-fetch")]
pub(crate) mod edge_check;

#[cfg(feature = "http-fetch")]
pub(crate) mod publish;

#[cfg(feature = "http-fetch")]
pub(crate) mod rebase;

#[cfg(feature = "http-fetch")]
pub(crate) mod reference_index;

#[cfg(feature = "http-fetch")]
pub(crate) mod row_counts;

// Read only by the command line, and walks Protocols with its tree reader.
#[cfg(feature = "cli")]
pub(crate) mod check;

#[cfg(all(test, feature = "http-fetch"))]
pub(crate) mod test_server;

/// A run log a live publish asked to have uploaded once the run ends.
#[cfg(feature = "http-fetch")]
#[derive(Clone)]
pub(crate) struct RunLogUpload {
    pub store: Arc<dyn ObjectStore>,
    /// The record's key, `<runs><run_id>.json`: `runs` is the configured prefix
    /// (default `runs/`).
    pub key: String,
    /// Where the record can be read once uploaded: `public_base` plus `key`.
    pub url: String,
    /// The snapshot the publish committed or found, named if the upload fails.
    pub snapshot_id: i64,
}

#[cfg(feature = "http-fetch")]
use store::ObjectStore;

#[cfg(feature = "http-fetch")]
thread_local! {
    /// The uploads queued during the run on this thread. A record is complete only
    /// when the run ends, after the step that publishes, so the step queues it and
    /// the runner uploads it after writing the record. Per thread, because a run
    /// calls its steps on its own thread: two runs in one process (or two tests)
    /// never take each other's uploads.
    static RUN_LOG_UPLOADS: RefCell<Vec<RunLogUpload>> = const { RefCell::new(Vec::new()) };
}

/// Queue the finished run log for upload to `key` in `store`.
#[cfg(feature = "http-fetch")]
pub(crate) fn queue_run_log_upload(
    store: Arc<dyn ObjectStore>,
    key: String,
    url: String,
    snapshot_id: i64,
) {
    RUN_LOG_UPLOADS.with_borrow_mut(|queue| {
        queue.push(RunLogUpload {
            store,
            key,
            url,
            snapshot_id,
        })
    });
}

/// Every upload queued on this thread, leaving the queue empty.
#[cfg(feature = "http-fetch")]
pub(crate) fn take_run_log_uploads() -> Vec<RunLogUpload> {
    RUN_LOG_UPLOADS.with_borrow_mut(std::mem::take)
}
