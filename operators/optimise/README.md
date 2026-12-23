# optimise

Solves an optimisation problem: the best values for a set of variables, under limits. `op: optimise@1` reads the problem from Parquet files, solves it with [HiGHS](https://highs.dev), and writes each variable's value to `out` and the solver's status to `summary`. It takes linear problems, problems where some variables must be whole numbers or yes/no choices, and quadratic objectives such as the variance of a portfolio.

A problem is up to four tables, which SQL steps make from your data:

- **`variables`**: a row for each quantity to decide, with what one unit of it adds to the objective, its bounds and its type.
- **`constraints`**: a row for each limit, with the least or the most its total may be. The same number in both makes the total exact.
- **`coefficients`**: a row for each constraint and variable that appear together, with how much one unit of the variable adds to that constraint's total.
- **`quadratic`**: a row for each pair of variables whose product counts towards the objective.

**An infeasible or unbounded problem does not fail the step.** No values meet the limits of an infeasible problem, and nothing stops the objective of an unbounded one from improving for ever. Both are answers: `status` in `summary` says which, and every `value` in `out` is NULL. Follow the step with a check that `status` is `optimal` where anything else should stop the run.

Two runs on the same problem write the same bytes, whatever order the rows are in, unless `time_limit` stops the solver early.

HiGHS does not solve a quadratic objective with whole-number variables, nor one that is not convex (to minimise) or concave (to maximise). The step refuses both.

This operator runs Python under `uv` because no vetted DuckDB extension solves these problems, and the Rust binding to HiGHS takes no quadratic objective.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Solves a linear, mixed-integer or quadratic optimisation problem stated in Parquet files with HiGHS and writes the solution and the solver's status.

### What it wraps

- [HiGHS](https://highs.dev): Solves the problem and says whether it is optimal, infeasible or unbounded.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet inputs and writes the solution.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `variables` | file | yes | The Parquet file of variables to decide. |
| `variable` | column of `variables` | yes | The column that names a variable. |
| `objective` | column of `variables` | no | What one unit of each variable adds to the objective. |
| `lower` | column of `variables` | no | Each variable's least value. |
| `upper` | column of `variables` | no | Each variable's greatest value. |
| `type` | column of `variables` | no | Each variable's type. |
| `constraints` | file | no | The Parquet file of constraints. |
| `constraint` | column of `constraints` | no | The column that names a constraint. |
| `constraint_lower` | column of `constraints` | no | The least each constraint's sum may be. |
| `constraint_upper` | column of `constraints` | no | The most each constraint's sum may be. |
| `coefficients` | file | no | The Parquet file of each variable's coefficient in each constraint. |
| `coefficient` | column of `coefficients` | no | The column holding the coefficient. |
| `quadratic` | file | no | The Parquet file of the objective's quadratic terms. |
| `other_variable` | column of `quadratic` | no | The column naming a quadratic term's second variable. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file of each variable's value in the solution. |
| `summary` | file | yes | The Parquet file of one row with the solver's status and the objective. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `mip_gap` | number | no | none | How far from the best possible, as a fraction of the objective, a solution with integer or binary variables may be and still count as `optimal`. Unset, HiGHS's default of 0.0001. |
| `sense` | one of `maximise`, `minimise` | yes | none | Whether to `maximise` or `minimise` the objective. |
| `time_limit` | integer | no | none | Seconds after which to stop, writing the best solution found so far, if any, with the status `time_limit`. What is found by then can differ from run to run. Unset, the solver runs until it is done. |

### Example step

```yaml
- name: plan_production
  op: optimise@1
  with:
    variables: build/products.parquet
    variable: product
    objective: profit_per_batch
    sense: maximise
    constraints: build/plants.parquet
    constraint: plant
    constraint_upper: hours_free
    coefficients: build/hours_per_batch.parquet
    coefficient: hours
    out: build/plan.parquet
    summary: build/plan_status.parquet
```

<!-- arc:reference:end -->
