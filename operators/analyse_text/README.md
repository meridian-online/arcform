# analyse_text

Scores sentiment and detects the language of each row of a text column, writing the results into a new table in the pipeline's database. Its code lives in arc itself (`src/operator/analyse_text.rs`), with no network call, no Python environment and no model to download.

## Columns added

All added column names are prefixed with `prefix` when set.

| Column | Type | Group | Description |
|---|---|---|---|
| `sentiment_compound` | `DOUBLE` | `sentiment: true` (default) | VADER compound score in `[-1.0, 1.0]`. |
| `sentiment_positive`, `sentiment_negative`, `sentiment_neutral` | `DOUBLE` | `sentiment: true` (default) | Proportions of the text's sentiment in `[0.0, 1.0]`. |
| `sentiment_label` | `VARCHAR` | `sentiment: true` (default) | `"positive"` when `sentiment_compound >= 0.05`, `"negative"` when `<= -0.05`, and `"neutral"` otherwise. |
| `language_code` | `VARCHAR` | `language: true` (default) | ISO 639-3 three-letter code (`eng`, `fra`, `deu`, `spa`, `jpn`, and others). |
| `language_name` | `VARCHAR` | `language: true` (default) | Language name in English. |
| `language_script` | `VARCHAR` | `language: true` (default) | Detected writing script (`Latin`, `Cyrillic`, `Hiragana`, and others). |
| `language_confidence` | `DOUBLE` | `language: true` (default) | Confidence score in `[0.0, 1.0]`. |
| `language_reliable` | `BOOLEAN` | `language: true` (default) | Whether `whatlang` considers the detection reliable. |

VADER uses an English sentiment lexicon and rule set (boosters, negation, punctuation emphasis and emoji descriptions). Non-English rows still receive numeric scores, so filter by `language_code = 'eng'` before relying on VADER scores in a multilingual table.

NULL and blank cells produce NULL across every added column; strings with no recognisable script or language (such as digits or punctuation alone) produce NULL across the language columns.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Adds VADER sentiment scores and detected language columns for each row of a text column.

### What it wraps

- [vader-sentimental](https://github.com/bosun-ai/vader-sentimental): Scores English text sentiment with the VADER lexicon and intensity rules.
- [whatlang](https://github.com/greyblake/whatlang-rs): Detects each row's natural language, writing script and confidence from trigram profiles.
- [DuckDB](https://duckdb.org): Reads the source table and writes it with the new columns inside a single transaction.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database holding the text column. |
| `column` | column of `input` | yes | The column of `input` holding text to score or detect the language of. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database: every input column followed by the sentiment and language columns. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `language` | boolean | no | `true` | Add detected language columns (`language_code` as ISO 639-3, `language_name`, `language_script`, `language_confidence` and `language_reliable`). |
| `prefix` | string | no | `` | Optional text prepended to every added column name, for avoiding a clash with an existing column or analysing two text columns in separate steps. |
| `sentiment` | boolean | no | `true` | Add VADER sentiment columns (`sentiment_compound`, `sentiment_positive`, `sentiment_negative`, `sentiment_neutral` and `sentiment_label`). Scored against VADER's English lexicon. |

### Example step

```yaml
- name: score_reviews
  op: analyse_text@1
  with:
    input: reviews
    output: reviews_analysed
    column: body
```

<!-- arc:reference:end -->
