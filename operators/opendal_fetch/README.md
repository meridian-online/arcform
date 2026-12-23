# opendal_fetch

Copies one file from a storage service such as S3, an FTP or SFTP server, HDFS or a plain HTTPS address to a file in the Protocol directory. It is in an `arc` built with the `opendal` feature. Its code lives in arc itself (`src/operator.rs`).

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Copies one object from a storage backend, such as S3 or HTTPS, to a file.

### What it wraps

- [Apache OpenDAL](https://opendal.apache.org): Reads the object through the storage service its address names, such as S3 or HTTP.

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `to` | file | yes | The file the object is written to, relative to the protocol directory. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `credential` | mapping | no | none | Explicit storage or HTTP credential referencing environment-variable names. Required at manifest load for `r2://` and `azblob://` / `az://` / `azure://` URLs; optional on `s3://` (keeps the ambient AWS environment fallback), `gcs://` / `gs://`, and `http://` / `https://`. Credentialed http/https fetches refuse redirects and fail on 3xx responses. |
| `from` | string | yes | none | Scheme-dispatched source: https://host/key, s3://bucket/key, r2://bucket/key, gcs://bucket/key, azblob://container/key. |
| `headers` | mapping | no | none | Extra non-secret request headers (a default User-Agent is set unless overridden). Literal Authorization and Cookie headers are refused; use `headers_env` instead. |
| `headers_env` | mapping | no | none | Secret-backed request headers (http/https only). Each value is an environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`) or `{ env, prefix?, suffix? }`. Credentialed http/https fetches refuse redirects and fail on 3xx responses. |

### Example step

```yaml
- name: fetch_breweries
  op: opendal_fetch@1
  with:
    from: s3://example-bucket/raw/breweries.csv
    to: raw/breweries.csv
```

<!-- arc:reference:end -->
