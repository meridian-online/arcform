# convert_charset

Transcodes a column of a DuckDB table or view between named character sets (WHATWG Encoding Standard) while keeping all other columns and row order intact. Its code lives in arc itself (`src/operator/convert_charset.rs`).

## Column types and error handling

- Decoding from a non-UTF-8 character set (`windows-1252`, `shift_jis`, `utf-16le`, `iso-2022-jp`, and others) reads a `BLOB` column because DuckDB `VARCHAR` is always UTF-8. Decoding from `utf-8` accepts either `VARCHAR` or `BLOB`.
- Encoding to `utf-8` writes a `VARCHAR` column; encoding to any other character set writes a `BLOB` column.
- `NULL` values remain `NULL`. Untouched columns keep their exact DuckDB types (`STRUCT`, `LIST`, `DECIMAL`, `TIMESTAMP`, and others), and the table replacement runs in a single transaction so a per-row failure under `on_error: fail` rolls back cleanly.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Transcodes one column of a table between named character sets while keeping untouched columns intact.

### What it wraps

- [encoding_rs](https://github.com/hsivonen/encoding_rs): Decodes and encodes text across WHATWG Encoding Standard character sets; UTF-16 output is encoded with Rust's standard library.
- [DuckDB](https://duckdb.org): Reads the source table and writes the converted table inside a single transaction while keeping untouched columns intact.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database holding the column to convert. |
| `column` | column of `input` | yes | The column of `input` to transcode. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database with the transcoded column. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `as` | string | no | none | Optional output column name. Omitted, replaces `column` in place. |
| `from` | one of `utf-8`, `windows-1252`, `utf-16le`, `utf-16be`, `ibm866`, `iso-8859-2`, `iso-8859-3`, `iso-8859-4`, `iso-8859-5`, `iso-8859-6`, `iso-8859-7`, `iso-8859-8`, `iso-8859-8-i`, `iso-8859-10`, `iso-8859-13`, `iso-8859-14`, `iso-8859-15`, `iso-8859-16`, `koi8-r`, `koi8-u`, `macintosh`, `windows-874`, `windows-1250`, `windows-1251`, `windows-1253`, `windows-1254`, `windows-1255`, `windows-1256`, `windows-1257`, `windows-1258`, `x-mac-cyrillic`, `gbk`, `gb18030`, `big5`, `euc-jp`, `iso-2022-jp`, `shift_jis`, `euc-kr` | no | `utf-8` | Source character set (WHATWG Encoding Standard canonical name; manifests also accept standard aliases such as `latin1`, `iso-8859-1`, `cp1252`, `sjis`, `utf8`). Non-UTF-8 inputs must be `BLOB`; `utf-8` accepts `VARCHAR` or `BLOB`. |
| `on_error` | one of `replace`, `fail` | no | `replace` | How to handle malformed input bytes or characters unrepresentable in `to`: `replace` substitutes U+FFFD on decode and `?` on encode; `fail` aborts the step naming the first failing row. |
| `to` | one of `utf-8`, `windows-1252`, `utf-16le`, `utf-16be`, `ibm866`, `iso-8859-2`, `iso-8859-3`, `iso-8859-4`, `iso-8859-5`, `iso-8859-6`, `iso-8859-7`, `iso-8859-8`, `iso-8859-8-i`, `iso-8859-10`, `iso-8859-13`, `iso-8859-14`, `iso-8859-15`, `iso-8859-16`, `koi8-r`, `koi8-u`, `macintosh`, `windows-874`, `windows-1250`, `windows-1251`, `windows-1253`, `windows-1254`, `windows-1255`, `windows-1256`, `windows-1257`, `windows-1258`, `x-mac-cyrillic`, `gbk`, `gb18030`, `big5`, `euc-jp`, `iso-2022-jp`, `shift_jis`, `euc-kr` | no | `utf-8` | Target character set (WHATWG Encoding Standard canonical name). `utf-8` writes `VARCHAR`; any other character set writes `BLOB`. |

### Example step

```yaml
- name: decode_notes
  op: convert_charset@1
  with:
    input: raw_records
    output: decoded_records
    column: raw_note
    as: note
    from: windows-1252
    to: utf-8
```

<!-- arc:reference:end -->
