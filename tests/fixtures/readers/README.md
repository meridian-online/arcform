# Reader fixtures

One small file for each format arc's file readers take. `tests/file_readers.rs` reads them.

| File | Where it came from |
|---|---|
| `stores.yaml`, `config.yaml`, `books.xml`, `tables.html`, `access.log`, `common.log`, `syslog.log`, `sheet.csv` | Written by hand for these tests. Addresses are from the ranges reserved for documentation. |
| `stock.ods` | Written for these tests: sheets `Stock` and `Sites`. |
| `survey.sav`, `survey.zsav`, `survey.dta`, `survey.xpt`, `survey.por` | The same three invented rows, written with pyreadstat. |
| `labels.dta` | Written with pyreadstat: a labelled variable with a missing and an extended missing value, and a month naming a label set the file does not define. |
| `periods.dta`, `no_rows.dta`, `elapsed.sav`, `elapsed.xpt` | Written with pyreadstat: each Stata date format with a missing and an extended missing (`.a`) value, a Stata file of no rows, and times under a day, over a day, negative and missing. |
| `sites.tar`, `sites.tar.gz`, `access.log.gz` | Written for these tests: two CSV files, a text file, a folder and a link; and `access.log`, compressed. `tests/archive_extract.rs` reads them. |
| `report.pdf` | Written for these tests: three pages, the second blank, with a UTF-16 author and a date with an offset. |
| `airline.sas7bdat` | From the pandas test suite (`pandas/tests/io/sas/data/airline.sas7bdat`), BSD-3-Clause. |
| `new-user-security.evtx` | From the samples of github.com/omerbenamram/evtx, MIT or Apache-2.0. |
