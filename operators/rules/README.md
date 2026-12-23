# rules

Finds rules that describe a group of rows, such as the customers who left. `op: rules@1` reads a Parquet file with a column that marks the group, and writes one row per rule: the rule as a SQL condition, how many rows it covers, and how well it picks out the group.

There are two methods:

- **`ripper`** (the default) learns a short set of rules that together pick out the group, with [wittgenstein](https://github.com/imoscovitz/wittgenstein)'s RIPPER. A row in the group should match at least one of them. Use it for "what tells these rows from the rest?".
- **`subgroups`** searches for the descriptions under which the group is most over-represented, with [pysubgroup](https://github.com/flemmerich/pysubgroup). Each stands alone and several may describe the same rows. Use it for "where is this most common?".

Each `condition` is DuckDB SQL over the columns of `input`, such as `"plan" = 'basic' AND "tenure_months" <= 6`, so a rule can be pasted into a `WHERE` to see its rows.

The measures come from the rows the rules were found in, so they flatter the rules. To see how a rule holds up, find rules in part of the table and run their conditions on the rest.

Two runs on the same rows, in the same order, with the same `seed` write the same bytes. `ripper` is much the slower of the two on a table with many numeric columns: name the `features` that matter, or lower `bins`.

This operator runs Python under `uv` because none of arc's vetted DuckDB extensions, and no Rust crate in wide use, learns rules for a label or searches for subgroups.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Finds rules that describe a labelled group in a Parquet file, by RIPPER or subgroup discovery, and writes one row per rule.

### What it wraps

- [wittgenstein](https://github.com/imoscovitz/wittgenstein): Learns the set of rules for `ripper`.
- [pysubgroup](https://github.com/flemmerich/pysubgroup): Searches for the best descriptions for `subgroups`.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet input and writes the rules.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | file | yes | The Parquet file the rules describe. |
| `label` | column of `input` | yes | The column that marks the group. |
| `features` | list of column of `input` | no | The columns a rule may test. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file of rules, one row for each. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `bins` | integer | no | `10` | How many ranges a number is cut into, each holding about as many rows as its repeated values allow. A column with no more different values than this is tested value by value. |
| `max_conditions` | integer | no | none | The most columns one rule tests. Unset, `ripper` has no limit and `subgroups` takes 3. The subgroup search grows steeply with it. |
| `max_rules` | integer | no | none | The most rules to write. Unset, `ripper` stops when another rule would not help, and `subgroups` writes 10. |
| `method` | one of `ripper`, `subgroups` | no | `ripper` | How rules are found. `ripper`: a short set of rules that together pick out the group, by RIPPER rule induction. `subgroups`: the single descriptions under which the group is most over-represented, each ranked by itself, by an exhaustive subgroup search. |
| `positive` | string | yes | none | The value of `label` that rows in the group hold, as text: quote a number or a boolean (`"1"`, `"true"`). |
| `seed` | integer | no | `123456` | The random seed for the rows `ripper` holds back to prune its rules. The same seed and the same rows in the same order find the same rules. `subgroups` draws nothing at random, so the seed does not change it. |

### Example step

```yaml
- name: describe_churn
  op: rules@1
  with:
    input: build/customers.parquet
    label: churned
    positive: "true"
    method: subgroups
    features: [plan, tenure_months, support_calls]
    max_conditions: 2
    out: build/churn_rules.parquet
```

<!-- arc:reference:end -->
