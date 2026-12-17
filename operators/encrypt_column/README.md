# encrypt_column

Deterministically encrypts or decrypts a column of a DuckDB table or view with RFC 5297 AES-256-SIV authenticated encryption, reading its key from an environment variable declared in `with.key_env`. Its code lives in arc itself (`src/operator/encrypt_column.rs`).

## Key handling and determinism

- `key_env` names a logical environment variable resolved through arc's local secrets pipeline (process environment, `--secrets-stdin`, `--secrets-file`, or `dotenv:`), never a literal secret in `arcform.yaml`. The resolved value must be at least 16 bytes and is expanded into a 64-byte AES-256-SIV key via domain-separated SHA-256.
- AES-256-SIV is deterministic and authenticated: re-running a Protocol over unchanged data with the same key produces identical ciphertext bytes, while decryption rejects a wrong key or tampered value without echoing keys or cell data.
- Secret values are never stored or hashed into `_arcform_state`; after rotating a key under the same `key_env` name, run with `arc run --force` to re-encrypt the output table.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Deterministically encrypts or decrypts one column of a table with AES-256-SIV using a key supplied through local secrets management.

### What it wraps

- [aes-siv](https://github.com/RustCrypto/AEADs): Encrypts and decrypts each value deterministically with RFC 5297 AES-256-SIV authenticated encryption.
- [DuckDB](https://duckdb.org): Reads the source table and writes the encrypted or decrypted table inside a single transaction while keeping untouched columns intact.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database holding the column to encrypt or decrypt. |
| `column` | column of `input` | yes | The column of `input` to encrypt or decrypt. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database with the encrypted or decrypted column. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `as` | string | no | none | Optional output column name. Omitted, replaces `column` in place. |
| `encoding` | one of `base64`, `hex`, `blob` | no | `base64` | Ciphertext representation: `base64` (`VARCHAR`), `hex` (lowercase `VARCHAR`), or `blob` (raw `BLOB` bytes). |
| `key_env` | string | yes | none | Logical environment-variable name supplying the encryption key through local secrets management (at least 16 bytes; never stored in `arcform.yaml`). |
| `mode` | one of `encrypt`, `decrypt` | no | `encrypt` | Whether to encrypt plaintext values or decrypt ciphertext values using deterministic AES-256-SIV. |
| `plaintext_type` | one of `varchar`, `blob` | no | `varchar` | Output column type when `mode` is `decrypt`: `varchar` (validates UTF-8) or `blob` (raw bytes). Ignored when `mode` is `encrypt`, which reads either `VARCHAR` or `BLOB`. |

### Example step

```yaml
- name: encrypt_emails
  op: encrypt_column@1
  with:
    input: customers
    output: customers_encrypted
    column: email
    as: email_enc
    key_env: PII_ENCRYPTION_KEY
    mode: encrypt
    encoding: base64
```

<!-- arc:reference:end -->
