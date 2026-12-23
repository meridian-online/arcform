# opendal_put

Copies a file of the Protocol, byte for byte, to a storage service, a file server or HDFS. It is in an `arc` built with the `opendal` feature. Its code lives in arc itself (`src/operator/opendal_put.rs`).

To send a table, write it to a file first, with `parquet_export` or an operation such as `write-delimited`. The step publishes: a check of `severity: error` on its file must come before it, and `arc run --no-publish` leaves it out. It runs on every run, and replaces a file already at the address.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Copies a file, as it is, to a storage service, a file server or HDFS.

### What it wraps

- [Apache OpenDAL](https://opendal.apache.org): Reaches the storage service its address names, such as S3, Azure or FTP: every one but SFTP.
- [russh](https://github.com/Eugeny/russh): The SSH client that carries SFTP.
- [suppaftp](https://github.com/veeso/suppaftp): The FTP client that sends a file to an FTP server.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `from` | file | yes | The file to copy, relative to the protocol directory. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `credential` | mapping | no | none | Explicit credential, naming the environment variables that hold it. Required for `r2://`, `azblob://` / `az://` / `azure://` and `sftp://` URLs. Optional elsewhere: `s3://` then uses the ambient AWS environment, and `ftp://` signs in as `anonymous`. Type `sftp` needs a username and one of a password, a private key's text (`private_key`) or the path of its file (`private_key_path`), and trusts a server whose key is in `~/.ssh/known_hosts` or is the `host_key` given, a fingerprint as `ssh-keygen -l` prints it (`SHA256:…`). Type `webhdfs` takes a username or a delegation `token`. FTP and `webhdfs://` send what they carry unencrypted. |
| `to` | string | yes | none | Where to put it, as `opendal_fetch` addresses a store: a file, not a folder. A file already there is replaced, and missing folders are made. `http://` and `https://` cannot be written to. |

### Example step

```yaml
- name: send_breweries
  op: opendal_put@1
  with:
    from: build/breweries.parquet
    to: s3://example-bucket/published/breweries.parquet
```

<!-- arc:reference:end -->
