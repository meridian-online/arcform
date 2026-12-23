# pdf_read

Loads the text of a PDF into a DuckDB table, a row for each page. Its code lives in arc itself (`src/operator/pdf_read.rs`).

## What is loaded

- `text` is the page's text layer. A page with none, such as a scan, has empty `text`: the operator does not recognise characters in images.
- `created_at` and `modified_at` are in UTC, or `NULL` where the document gives no date or one that cannot be read. A date with no offset is taken as UTC.
- A PDF that needs a password to open is refused. One that only restricts printing or copying is read.
- Under `on_error: skip` a page that cannot be read keeps its row, with `NULL` text.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Reads the text of a PDF into a table, a row for each page with the document's title, author and dates beside it.

### What it wraps

- [pdf-extract](https://github.com/jrmuizel/pdf-extract): Turns each page's drawing instructions into plain text.
- [lopdf](https://github.com/J-F-Liu/lopdf): Opens the document and reads its pages and metadata.
- [DuckDB](https://duckdb.org): Holds the table written, replaced in one transaction.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `path` | file | yes | The PDF. One that needs a password to open is refused. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database: `page` (from 1), `text`, `page_count`, `title`, `author`, `subject`, `keywords`, `creator`, `producer`, `created_at` and `modified_at` (UTC). A page with no text layer, such as a scan, has empty `text`. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `on_error` | one of `fail`, `skip` | no | `fail` | What to do with a page whose text cannot be read: `fail` the step, or `skip` it, leaving its `text` NULL and naming the page in the step's output. |

### Example step

```yaml
- name: report_pages
  op: pdf_read@1
  with:
    path: raw/annual-report.pdf
    output: report_pages
```

<!-- arc:reference:end -->
