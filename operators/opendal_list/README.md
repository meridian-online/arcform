# opendal_list

Lists the files a storage service, a file server or HDFS holds, and writes a Parquet file with one row for each. It is in an `arc` built with the `opendal` feature. Its code lives in arc itself (`src/operator/opendal_list.rs`).

The step runs on every run, since what it lists can change when the Protocol does not. A link on an SFTP server is listed as the file it leads to; a link to a folder is not followed.

<!-- arc:reference:start -->
<!-- arc:reference:end -->
