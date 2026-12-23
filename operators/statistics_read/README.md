# statistics_read

Loads a SAS, SPSS or Stata data file into a DuckDB table. Its code lives in arc itself (`src/operator/statistics_read.rs`).

## What is loaded

- A column keeps the type the file gives it. A value the file declares missing becomes `NULL`. So does empty text, which these formats use for missing text.
- Missing values declared in a `.por` file are not read. A code such as 99 for "no answer" loads as the number 99, and the step's output says so. Save the file as `.sav` to have them loaded as `NULL`.
- A date or a date with a time becomes `DATE` or `TIMESTAMP`. A Stata week, month, quarter or half-year (`%tw`, `%tm`, `%tq`, `%th`) becomes the `DATE` it starts on. A Stata year (`%ty`), a time counting leap seconds (`%tC`) and a business-calendar date (`%tb`) are loaded as the numbers stored.
- An SPSS or SAS time is a length of time in seconds, which may pass a day or be negative, so it becomes an `INTERVAL`. Where it is a time of day, `TIME '00:00:00' + <column>` gives it as a `TIME`. SPSS times and dates with a time are loaded to the whole second.
- `values: codes`, the default, loads a coded value as stored. `values: labels` loads its label instead, which makes the column text. Labels can be read from `.sav`, `.zsav` and `.dta` files only: SAS keeps them in a separate catalogue file, which is not read, and the labels in a `.por` file are not read either.
- Two columns whose names differ only in case, which Stata allows and DuckDB does not, are told apart by a number, and the step's output says so.
- A SAS transport file (`.xpt`) holding several datasets is refused.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Reads a SAS, SPSS or Stata data file into a table, with its variables' labels and formats as a second table when asked.

### What it wraps

- [polars-readstat-rs](https://github.com/jrothbaum/polars_readstat): Reads the rows, labels and formats of `.sas7bdat`, `.xpt`, `.sav`, `.zsav`, `.por` and `.dta` files.
- [DuckDB](https://duckdb.org): Holds the tables written, all of them replaced in one transaction.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `path` | file | yes | The SAS, SPSS or Stata data file, its format told by its extension. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database, a row for each case and a column for each variable. |
| `variables` | table | no | Optional table with a row for each variable: `position`, `column_name`, `label`, `format` and `value_labels`, a JSON object from each code to its label. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `values` | one of `codes`, `labels` | no | `codes` | What a value with a label is loaded as: `codes` keeps the stored value and the column's type; `labels` loads the label, which makes the column text (`.sav`, `.zsav` and `.dta` only). |

### Example step

```yaml
- name: load_survey
  op: statistics_read@1
  with:
    path: raw/survey.sav
    output: survey
    variables: survey_variables
    values: labels
```

<!-- arc:reference:end -->
