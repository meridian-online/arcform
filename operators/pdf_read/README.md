# pdf_read

Loads the text of a PDF into a DuckDB table, a row for each page, and optionally its positioned words (`words`) and printed lines (`lines`) into separate tables so SQL steps can parse layout-driven PDFs without a script. Its code lives in arc itself (`src/operator/pdf_read.rs`) as a tier-2 Rust operator over `pdf-extract` and `lopdf`: no permissively licensed DuckDB extension reads PDFs, and compiling the reader into arc avoids a managed Python runtime.

## What is loaded

- `text` is the page's text layer. A page with none, such as a scan, has empty `text` and contributes no rows to `words` or `lines`: the operator does not recognise characters in images.
- `words` holds one row per word (`page`, `line`, `word`, `text`, `x0`, `x1`, `top`, `bottom`, `font_size`, `page_width`, `page_height`), ordered by page, printed line and left-to-right position. All coordinates are in PDF points measured from the visual top-left corner of the page's `MediaBox` after applying any inherited `/Rotate` and page `/UserUnit`.
- `lines` holds one row per printed line (`page`, `line`, `text`, `x0`, `x1`, `top`, `bottom`, `word_count`, `page_width`, `page_height`), joining each line's words with single spaces in left-to-right order.
- `line_tolerance` (default `2.0` points) controls how far apart vertically two words' `top` coordinates may sit and still belong to the same printed line.
- `created_at` and `modified_at` are in UTC, or `NULL` where the document gives no date or one that cannot be read. A date with no offset is taken as UTC.
- A PDF that needs a password to open is refused. One that only restricts printing or copying is read.
- Under `on_error: skip` a page that cannot be read keeps its row in `output`, with `NULL` text, and is omitted from `words` and `lines`. Under `on_error: fail`, a failing run leaves all earlier tables unchanged.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Reads the text of a PDF into a table, a row for each page with the document's title, author and dates beside it, and optionally its positioned words and printed lines as separate tables.

### What it wraps

- [pdf-extract](https://github.com/jrmuizel/pdf-extract): Turns each page's drawing instructions into plain text, positioned words and printed lines.
- [lopdf](https://github.com/J-F-Liu/lopdf): Opens the document and reads its pages, rotation and metadata.
- [DuckDB](https://duckdb.org): Holds the tables written, all of them replaced in one transaction.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `path` | file | yes | The PDF, which must open without a password. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database: `page` (from 1), `text`, `page_count`, `title`, `author`, `subject`, `keywords`, `creator`, `producer`, `created_at` and `modified_at` (UTC), with empty `text` for a page with no text layer, such as a scan. |
| `words` | table | no | Optional table with a row for each positioned word: `page`, `line`, `word`, `text`, `x0`, `x1`, `top`, `bottom`, `font_size`, `page_width` and `page_height` (all coordinates in points from the page's visual top-left corner). |
| `lines` | table | no | Optional table with a row for each printed line: `page`, `line`, `text`, `x0`, `x1`, `top`, `bottom`, `word_count`, `page_width` and `page_height`. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `line_tolerance` | number | no | `2.0` | Vertical distance in points within which words are grouped onto the same printed line when `words` or `lines` is set. |
| `on_error` | one of `fail`, `skip` | no | `fail` | What to do with a page whose text cannot be read: `fail` the step, or `skip` it, leaving its `text` NULL (and omitting its rows from `words` and `lines`) and naming the page in the step's output. |

### Example step

```yaml
- name: report_pages
  op: pdf_read@1
  with:
    path: raw/annual-report.pdf
    output: report_pages
    words: report_words
    lines: report_lines
```

<!-- arc:reference:end -->
