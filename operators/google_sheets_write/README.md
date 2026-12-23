# google_sheets_write

Replaces what one sheet of a Google Sheets spreadsheet holds with a table, over the Sheets API. Its code lives in arc itself (`src/operator/google_sheets_write.rs`).

## Signing in

`credentials_env` names an environment variable that arc's local secrets supply. It holds one of two things:

- **A service account's JSON key.** Turn on the Google Sheets API in a Google Cloud project, make a service account there with a JSON key, and share the spreadsheet with the account's email address as an editor. This suits a scheduled run.
- **An OAuth access token** with the `https://www.googleapis.com/auth/spreadsheets` scope. It lasts about an hour, so it suits a run by hand.

## What it does to the spreadsheet

- The sheet named by `sheet` is emptied and holds the column names and rows afterwards. It is added when the spreadsheet has none of that name, and made larger when the table needs it. No other sheet is touched.
- Formatting is kept, apart from date and timestamp columns, which are set to show dates.
- Text stays text: a value that starts with `=` does not become a formula.
- A table of up to 100,000 cells is replaced in one request, which Google applies whole or not at all. A larger one takes several, so a run that fails part-way leaves the sheet part-written until the next run.
- A whole number past 2^53, a decimal with more digits than a double keeps (about 15), NaN, an infinity, a list, a struct or a time of day fails the step, naming the column. Cast it to `VARCHAR` first.

The step publishes: `arc run --no-publish` skips it, though arc still checks that the credential is set before a run starts, and a failing error check stops it. It runs again when its table changes, not when someone edits the sheet.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Replaces what a sheet of a Google Sheets spreadsheet holds with a table.

### What it wraps

- [Google Sheets API](https://developers.google.com/workspace/sheets/api): Holds the spreadsheet, and takes the table's cells.
- [ureq](https://github.com/algesten/ureq): The HTTP client that sends the cells.
- [ring](https://github.com/briansmith/ring): Signs a service account's request for an access token.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database to write. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `spreadsheet` | remote | yes | The spreadsheet holding the sheet that is replaced, as its id or its address in the browser. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `credentials_env` | string | yes | none | Environment variable holding the credential, supplied through local secrets management and never stored in `arcform.yaml`: a Google service account's JSON key, or an OAuth access token for the Sheets API, which lasts about an hour. |
| `sheet` | string | yes | none | Name of the sheet (tab) to write. Everything it holds is replaced; its formatting is kept, apart from date columns, which are set to show dates. It is added when the spreadsheet has none of that name. |

### Example step

```yaml
- name: share_totals
  op: google_sheets_write@1
  with:
    input: monthly_totals
    spreadsheet: https://docs.google.com/spreadsheets/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit
    sheet: Totals
    credentials_env: GOOGLE_SHEETS_KEY
```

<!-- arc:reference:end -->
