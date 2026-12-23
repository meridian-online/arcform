# opendal_list

Lists the files a storage service, a file server or HDFS holds, and writes a Parquet file with one row for each. It is in an `arc` built with the `opendal` feature. Its code lives in arc itself (`src/operator/opendal_list.rs`).

The step runs on every run, since what it lists can change when the Protocol does not. A link on an SFTP server is listed as the file it leads to; a link to a folder is not followed. A folder that cannot be listed ends the step in an error, except on an FTP server that answers for a folder you may not open as if it were empty.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Lists the files a storage service, file server or HDFS holds, one row each, with their size and date.

### What it wraps

- [Apache OpenDAL](https://opendal.apache.org): Reaches the storage service its address names, such as S3, Azure or FTP: every one but SFTP.
- [russh](https://github.com/Eugeny/russh): The SSH client that carries SFTP.

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `to` | file | yes | The Parquet file with a row per stored file, relative to the protocol directory, whose columns are `uri`, `path`, `name`, `size` in bytes, `last_modified` and `etag`, the last three null where the store does not give them. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `credential` | mapping | no | none | Explicit credential, naming the environment variables that hold it. Required for `r2://`, `azblob://` / `az://` / `azure://` and `sftp://` URLs. Optional elsewhere: `s3://` then uses the ambient AWS environment, and `ftp://` signs in as `anonymous`. Type `sftp` needs a username and one of a password, a private key's text (`private_key`) or the path of its file (`private_key_path`), and trusts a server whose key is in `~/.ssh/known_hosts` or is the `host_key` given, a fingerprint as `ssh-keygen -l` prints it (`SHA256:…`). Type `webhdfs` takes a username or a delegation `token`. FTP and `webhdfs://` send what they carry unencrypted. |
| `from` | string | yes | none | Where to look, as `opendal_fetch` addresses a store. In a bucket, the path is the start of a key: `s3://bucket/raw/2026-` lists every key starting so, and a folder ends in `/`. On a file server or HDFS it is a folder. `http://` and `https://` have no listing. |
| `recursive` | boolean | no | `true` | Whether to list the files in the folders below too. |

### Example step

```yaml
- name: list_deliveries
  op: opendal_list@1
  with:
    from: s3://example-bucket/raw/
    to: raw/deliveries.parquet
```

<!-- arc:reference:end -->
