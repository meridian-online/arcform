# stata_write

Writes a table or view to a Stata data file (`.dta`). Its code lives in arc itself (`src/operator/stata_write.rs`).

## How values are written

| DuckDB type | In Stata |
|---|---|
| whole numbers | the smallest of `byte`, `int`, `long` and `double` that holds the column |
| `FLOAT`, `DOUBLE`, `DECIMAL` | `double` |
| `VARCHAR`, `ENUM`, `UUID` | text; a missing value becomes empty text, since Stata has no missing text |
| `BOOLEAN` | 0 or 1 |
| `DATE` | a date (`%td`) |
| `TIMESTAMP` | a date and time (`%tc`), to the millisecond, in UTC when it has a time zone |

The step fails, naming the column, on what Stata would lose: a whole number past 2^53, a decimal with more digits than a double keeps (about 15), NaN or an infinity, any other type such as a list or a time of day, and a column name that is not up to 32 letters, digits and `_`. Rename or cast the column in an earlier step.

The table is held in memory while it is written.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Writes a table to a Stata data file (.dta).

### What it wraps

- [polars-readstat-rs](https://github.com/jrothbaum/polars_readstat): Writes the `.dta` file, in the format Stata 14 and later read.
- [DuckDB](https://duckdb.org): Reads the table.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database to write. A column whose name or type Stata cannot hold fails the step, naming the column. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `dest` | file | yes | The Stata file. Stata has no missing text, so a missing value in a text column is written as empty text; a boolean is written as 0 or 1, and a timestamp to the millisecond, in UTC when it has a time zone. |

### Example step

```yaml
- name: export_survey
  op: stata_write@1
  with:
    input: survey_clean
    dest: build/survey.dta
```

<!-- arc:reference:end -->
