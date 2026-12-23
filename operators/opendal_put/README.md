# opendal_put

Copies a file of the Protocol, byte for byte, to a storage service, a file server or HDFS. It is in an `arc` built with the `opendal` feature. Its code lives in arc itself (`src/operator/opendal_put.rs`).

To send a table, write it to a file first, with `parquet_export` or an operation such as `write-delimited`. The step publishes: a check of `severity: error` on its file must come before it, and `arc run --no-publish` leaves it out. It runs on every run, and replaces a file already at the address.

<!-- arc:reference:start -->
<!-- arc:reference:end -->
