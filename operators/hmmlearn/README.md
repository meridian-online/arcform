# hmmlearn

Finds the hidden states behind sequences. `op: hmmlearn@1` reads a Parquet file with a row for each step of one or more sequences, fits a hidden Markov model to them all with [hmmlearn](https://hmmlearn.readthedocs.io), and writes every row back with the state it was most likely in: whether a market was calm or turbulent, a machine idle or working, a sleeper in deep or light sleep.

A state gives off numbers (`gaussian`), counts (`poisson`) or symbols such as words or page names (`categorical`). You choose how many states there are. To compare two choices, run a step for each and set their log-likelihoods against the number of parameters each has: more states almost always fit the same rows better.

`parameters` writes the model one number to a row, so a query picks out what it needs. This gives the chance of moving between each pair of states:

```sql
SELECT state, to_state, value FROM 'build/machine_model.parquet' WHERE parameter = 'transition'
```

States count from 0, in order of the first of `values`: state 0 has its lowest mean or rate. For `categorical`, state 0 is the likeliest to give the first symbol in alphabetical (or numerical) order.

The model sees the order of the rows and not the time between them, so fill or split a sequence with long gaps in the Protocol's SQL first.

Two runs with the same `seed` write the same bytes, whatever order the rows are in.

Every restart reads every row many times. One sequence of 50,000 rows took about 20 seconds on a Mac, and 20,000 rows in 1,000 sequences about a minute, since each sequence is worked through on its own. A smaller `restarts` is quicker, and likelier to miss the best model.

This operator runs Python under `uv` because none of arc's vetted DuckDB extensions fits a hidden Markov model, and no Rust crate in wide use does.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Fits a hidden Markov model to the sequences in a Parquet file with hmmlearn and writes the most likely state of each row, and the model's parameters and each sequence's log-likelihood when asked.

### What it wraps

- [hmmlearn](https://hmmlearn.readthedocs.io): Fits the model, finds the most likely path of states and scores each sequence.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet input and writes the states, parameters and log-likelihoods.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | file | yes | The Parquet file of observations. |
| `sequence` | column of `input` | no | The column that says which sequence a row belongs to. |
| `order_by` | column of `input` | yes | The column that orders the rows of a sequence. |
| `values` | list of column of `input` | yes | The observed columns. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file of the input's rows, each with its state. |
| `parameters` | file | no | The Parquet file of the model's parameters. |
| `log_likelihoods` | file | no | The Parquet file of each sequence's log-likelihood. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `covariance` | one of `diag`, `full`, `tied` | no | none | How `gaussian` columns vary together. `diag`, used when unset: each state has a variance for each column. `full`: each state has a whole covariance matrix. `tied`: every state shares one. Refused with other emissions. |
| `emissions` | one of `categorical`, `poisson`, `gaussian` | no | `gaussian` | What a state gives off. `gaussian`: numbers around a mean, with a covariance. `poisson`: counts at a rate. `categorical`: symbols, each with a probability. |
| `iterations` | integer | no | `1000` | The most passes one fit makes. A fit stops sooner once a pass raises the log-likelihood by less than 0.0001; the step says so when the best fit never did. |
| `restarts` | integer | no | `10` | How many starting points to fit from. Fitting finds the best model near where it starts, so the one with the highest log-likelihood of them all is kept. |
| `seed` | integer | no | `123456` | The random seed of the first restart; each later one takes the next number. The same seed and data write the same bytes, whatever order the rows are in. |
| `states` | integer | yes | none | How many hidden states the model has. |

### Example step

```yaml
- name: find_machine_states
  op: hmmlearn@1
  with:
    input: build/readings.parquet
    sequence: machine
    order_by: read_at
    values: [temperature, vibration]
    states: 3
    out: build/machine_states.parquet
    parameters: build/machine_model.parquet
    log_likelihoods: build/machine_fit.parquet
```

<!-- arc:reference:end -->
