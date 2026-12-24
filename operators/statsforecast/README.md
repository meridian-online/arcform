# statsforecast

Forecasts the next periods of one or many time series. `op: statsforecast@1` reads a Parquet file with a row for each series and period, fits a model to each series with [statsforecast](https://nixtlaverse.nixtla.io/statsforecast/), and writes a row for each future period: the forecast, and the range it is expected to fall in at each level asked for (80% and 95% unless the step says otherwise).

The model is ARIMA, ETS (exponential smoothing), Theta, or a baseline: the last value, the last season, the average, or the line from the first value to the last. Name one, or leave `model` out: `auto` holds back the last periods of each series, forecasts them with each candidate, and uses the one with the smallest mean absolute error. If that model then gives a forecast or interval that is not a number over the whole series, the next best is used. The `model` column of the output says which was used.

The step between periods is read from the data, so there is no frequency to set. The periods must be evenly spaced: a missing or repeated one is refused, because a model would count straight past it. Fill the gaps in the Protocol's SQL first. For times that skip on purpose, such as working days, number the rows and pass the number as `time`.

Two runs on the same input write the same bytes, whatever order the rows are in. There is no `seed`: no model draws on one the step could set.

Series are fitted one after another. `arima` on a long season is the slow case, about a minute for one hourly series with a daily season, so `auto` does not try it on a season longer than 12; name it to use it there. `auto` fits the other candidates up to four times each.

This operator runs Python under `uv` because arc's vetted DuckDB extensions hold no ARIMA, ETS and Theta forecasting, and no one Rust crate offers the three with automatic selection.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Forecasts the next periods of each time series in a Parquet file with statsforecast, with prediction intervals.

### What it wraps

- [statsforecast](https://nixtlaverse.nixtla.io/statsforecast/): Fits the ARIMA, ETS, Theta and baseline models and gives their forecasts and intervals.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet input and writes the forecasts.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | file | yes | The Parquet file of known values. |
| `series` | column of `input` | no | The column that says which series a row belongs to. |
| `time` | column of `input` | yes | The column that orders a series. |
| `value` | column of `input` | yes | The numeric column to forecast. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file of forecasts: one row for each series and future period. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `horizon` | integer | yes | none | How many periods to forecast after each series' last one. |
| `levels` | list of integer | no | none | The prediction intervals to write, as percentages. Unset, 80 and 95. `95` writes `lower_95` and `upper_95`, the range the model expects to hold the value 95 times in 100. |
| `model` | one of `auto`, `arima`, `drift`, `ets`, `mean`, `naive`, `seasonal_naive`, `theta` | no | `auto` | The model. `arima`, `ets` and `theta` each select their own form for a series. `naive` repeats the last value, `seasonal_naive` the last season, `mean` the average, and `drift` carries on the line from the first value to the last. `auto` chooses for each series between `arima` (with a season of 12 or less, since it is slow on a longer one), `ets`, `theta`, `seasonal_naive` (with a season) and `naive`, by the smallest mean absolute error over up to three of the series' own last horizons; a series too short to test on gets `seasonal_naive`, or `naive` when it has no season or too few rows for one. |
| `season_length` | integer | no | none | How many periods make a season; 1 is no season. Unset, it follows the time step: 12 for months, 4 for quarters, 7 for days, 24 for hours, and 1 for any other step or an integer time. |

### Example step

```yaml
- name: forecast_sales
  op: statsforecast@1
  with:
    input: build/monthly_sales.parquet
    series: shop
    time: month
    value: sales
    horizon: 12
    out: build/sales_forecast.parquet
```

<!-- arc:reference:end -->
