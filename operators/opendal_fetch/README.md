# opendal_fetch

Copies one file from a storage service such as S3, an FTP or SFTP server, HDFS or a plain HTTPS address to a file in the Protocol directory. When the storage service or web server gives the file a tag, arc keeps the tag and downloads the file again only once the tag, the step's address or headers, or the local copy has changed. It is in an `arc` built with the `opendal` feature. Its code lives in arc itself (`src/operator/opendal_fetch.rs`).

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Copies one file from a storage service, a file server, HDFS or an HTTPS address.

### What it wraps

- [Apache OpenDAL](https://opendal.apache.org): Reaches the storage service its address names, such as S3, Azure or HDFS.
- [russh](https://github.com/Eugeny/russh): The SSH client that carries SFTP.
- [suppaftp](https://github.com/veeso/suppaftp): The FTP client that sends a file to an FTP server or fetches one.

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `to` | file | yes | The file the object is written to, relative to the protocol directory and inside it. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `credential` | mapping | no | none | Explicit credential, naming the environment variables that hold it. Required for `r2://`, `azblob://` / `az://` / `azure://` and `sftp://` URLs. Optional elsewhere: `s3://` then uses the ambient AWS environment, and `ftp://` signs in as `anonymous`. Type `sftp` needs a username and one of a password, a private key's text (`private_key`) or the path of its file (`private_key_path`), and trusts a server whose key is in `~/.ssh/known_hosts` or is the `host_key` given, a fingerprint as `ssh-keygen -l` prints it (`SHA256:…`). Type `webhdfs` takes a username or a delegation `token`. FTP and `webhdfs://` send what they carry unencrypted. Credentialed http/https fetches refuse redirects and fail on 3xx responses. |
| `from` | string | yes | none | Scheme-dispatched source: https://host/key, s3://bucket/key, r2://bucket/key, gcs://bucket/key, azblob://container/key, ftp://host/path, sftp://host/path, webhdfs://host/path (HDFS over HTTP) or swebhdfs://host/path (over HTTPS). A host may give a port. The path on a file server or HDFS is from its root folder, not the folder the user signs in to. |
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
