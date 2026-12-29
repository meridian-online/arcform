# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "wittgenstein==0.3.5",
#   "pysubgroup==2.0.0",
#   "numpy==2.5.5",
#   "pandas==3.1.2",
#   "pyarrow==26.0.1",
#   "scikit-learn==1.7.2",
#   "scipy==1.18.1",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
#   "python-dateutil==4.0.0",
#   "threadpoolctl==3.8.0",
#   "tzdata==2026.6",
# ]
# ///
"""rules -- arcform operator `rules@1`: find rules that describe a labelled group.

Everything dataset-specific arrives from the Protocol's `with:`: the table, the label, the
value of it that marks the group, and the features. The script holds no source's columns.

    rules.py --input PATH --label COL --positive VALUE --out PATH [--method M]
             [--feature COL ...] [--max-rules N] [--max-conditions N] [--bins N] [--seed N]

`ripper` learns with wittgenstein a short set of rules that together pick out the group.
`subgroups` searches with pysubgroup for the single descriptions under which the group is
most over-represented, ranked by weighted relative accuracy. Either way `--out` gets one
row per rule: `rule` (its number, from 1), `condition` (the rule as a DuckDB SQL
predicate over the table's columns), `rows` (how many it covers), `positives` (how many of
those are in the group), `support`, `precision`, `recall`, `lift` and `quality`.

Exit 0 on success; exit 2 with one stderr line per refusal, before anything is written.
What can be refused from the settings and the column types, and how a condition is
written, are importable with the standard library alone, so they are tested without the
two libraries: the packages load inside `run()`.

Why this runs in Python under uv: no vetted DuckDB extension and no Rust crate in wide use
learns rules for a label or searches for subgroups.
"""
from __future__ import annotations

import argparse
import functools
import math
import os
import sys
import tempfile
import warnings
from collections import Counter

METHODS = ("ripper", "subgroups")
DEFAULT_METHOD = "ripper"
DEFAULT_BINS = 10
DEFAULT_SEED = 123456
# What `subgroups` takes when the step does not say. Its search tries every combination up
# to the limit, so it needs one; `ripper` stops by itself.
SUBGROUPS_MAX_RULES = 10
SUBGROUPS_MAX_CONDITIONS = 3
# A text feature with more different values than this is taken for an id: a rule that
# names one of them says nothing about the group.
MAX_TEXT_VALUES = 100


class Refusal(Exception):
    """No rules can be found as asked; each argument is one reason."""


def option_problems(*, label: str, features: list[str], max_rules: int | None, max_conditions: int | None,
                    bins: int, seed: int) -> list[str]:
    """One message per setting that can be refused without reading the table."""
    problems = []
    if not label:
        problems.append("label is empty")
    for f, n in Counter(features).items():
        if n > 1:
            problems.append(f"feature {f!r} is named more than once")
        if f == label:
            problems.append(f"feature {f!r} is the label; a rule that names it says nothing")
    for key, n in (("max_rules", max_rules), ("max_conditions", max_conditions)):
        if n is not None and n < 1:
            problems.append(f"{key} {n} must be at least 1")
    if bins < 2:
        problems.append(f"bins {bins} must be at least 2")
    if seed < 0:
        problems.append(f"seed {seed} must not be negative")
    return problems


def kind(type_name: str) -> str | None:
    """What a column of this Arrow type holds, as far as a rule can say something of it."""
    t = type_name.lower()
    if t == "bool":
        return "boolean"
    if t.startswith(("int", "uint")):
        return "integer"
    if t.startswith(("float", "double", "halffloat", "decimal")):
        return "number"
    if t.startswith(("string", "large_string", "string_view")):
        return "text"
    return None


def table_problems(table: dict[str, str], label: str, features: list[str]) -> list[str]:
    """One message per column that is missing or of a type no rule can use. `table` maps a
    column's name to its Arrow type, as text; `features` is the list as given."""
    problems = []
    if label not in table:
        problems.append(f"the table has no label column {label!r}")
    elif kind(table[label]) not in ("boolean", "integer", "text"):
        problems.append(f"label {label!r} is {table[label]}; a label names a group, so cast it to text, "
                        "an integer or a boolean in a SQL step first")
    used = features or [c for c in table if c != label]
    if not used:
        problems.append("the table has no column but the label to describe the group with")
    for f in used:
        if f not in table:
            problems.append(f"the table has no feature column {f!r}")
        elif kind(table[f]) is None:
            problems.append(f"feature {f!r} is {table[f]}; a rule is over numbers, booleans and text, so "
                            "cast it in a SQL step first or leave it out of features")
    return problems


def label_text(value) -> str:
    """A label's value as `positive` spells it: a boolean is `true` or `false`."""
    return str(value).lower() if isinstance(value, bool) else str(value)


def literal(value, single: bool = False) -> str:
    """A value as a DuckDB literal. `single` is for a FLOAT column, which DuckDB would
    otherwise compare with a decimal literal at the column's own lesser precision."""
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, str):
        return "'" + value.replace("'", "''") + "'"
    return f"CAST({value!r} AS DOUBLE)" if single else repr(value)


def predicate(column: str, test: tuple, single: bool = False) -> str:
    """One test of a rule as SQL: `("eq", value)`, `("missing",)`, or
    `("range", above, up_to)`, whose lower bound is left out and upper bound taken in, with
    None for a side that is open."""
    name = '"' + column.replace('"', '""') + '"'
    if test[0] == "missing":
        return f"{name} IS NULL"
    if test[0] == "eq":
        return f"{name} = {literal(test[1], single)}"
    _, above, up_to = test
    sides = []
    if above is not None:
        sides.append(f"{name} > {literal(above, single)}")
    if up_to is not None:
        sides.append(f"{name} <= {literal(up_to, single)}")
    return " AND ".join(sides)


def measures(rows: int, positives: int, all_rows: int, all_positives: int) -> dict:
    """What a rule that covers `rows` rows, `positives` of them in the group, is worth."""
    share = all_positives / all_rows
    precision = positives / rows if rows else 0.0
    return {
        "rows": rows,
        "positives": positives,
        "support": rows / all_rows,
        "precision": precision,
        "recall": positives / all_positives,
        "lift": precision / share,
        "quality": rows / all_rows * (precision - share),
    }


def _refuse(lines) -> int:
    for line in lines:
        print(f"rules: {line}", file=sys.stderr)
    return 2


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="rules.py")
    p.add_argument("--input", required=True)
    p.add_argument("--label", required=True)
    p.add_argument("--positive", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--method", choices=METHODS, default=DEFAULT_METHOD)
    p.add_argument("--feature", action="append", dest="features")
    p.add_argument("--max-rules", type=int)
    p.add_argument("--max-conditions", type=int)
    p.add_argument("--bins", type=int, default=DEFAULT_BINS)
    p.add_argument("--seed", type=int, default=DEFAULT_SEED)
    args = p.parse_args(argv)
    try:
        run(
            input_path=args.input,
            label=args.label,
            positive=args.positive,
            out=args.out,
            method=args.method,
            features=args.features,
            max_rules=args.max_rules,
            max_conditions=args.max_conditions,
            bins=args.bins,
            seed=args.seed,
        )
    except Refusal as refusal:
        return _refuse(refusal.args)
    return 0


def _plain(value):
    """A library's value as the Python one it stands for, for `literal`."""
    return value.item() if hasattr(value, "item") else value


def ripper(frame, in_group, max_rules, max_conditions, bins, seed) -> list[list[tuple]]:
    """wittgenstein's rules, in its order, each a list of (column number, test)."""
    import wittgenstein

    model = wittgenstein.RIPPER(max_rules=max_rules, max_rule_conds=max_conditions,
                                n_discretize_bins=bins, random_state=seed)
    # wittgenstein's `fit` leaves the limit out of the pass that regrows each rule.
    model._optimize_ruleset_cn = functools.partial(model._optimize_ruleset_cn, max_rule_conds=max_conditions)
    model.fit(frame, y=in_group.tolist(), pos_class=True)
    binned = model.bin_transformer_

    def test(cond) -> tuple:
        if cond.feature not in binned.bins_:
            return ("eq", _plain(cond.val))
        # A binned number's value is the text of its range, such as `1.5 - 2.25`.
        above, up_to = binned._str_to_floor_ceil(cond.val, cond.feature)
        return ("range", None if above == -math.inf else above, None if up_to == math.inf else up_to)

    return [[(int(c.feature[1:]), test(c)) for c in rule.conds] for rule in model.ruleset_.rules]


def subgroups(frame, in_group, max_rules, max_conditions, bins) -> list[list[tuple]]:
    """pysubgroup's best subgroups, best first, each a list of (column number, test)."""
    import pandas as pd
    import pysubgroup

    def test(c) -> tuple:
        if c.operator == "is_missing":
            return ("missing",)
        if c.operator == "interval":
            return ("range", _plain(c.lower), _plain(c.upper))
        return ("eq", _plain(c.value))

    labelled = pd.DataFrame({"group": in_group})
    task = pysubgroup.SubgroupDiscoveryTask(
        frame,
        pysubgroup.BinaryTarget().fit(labelled, "group", True),
        pysubgroup.generate_conditions(frame, n_bins=bins, max_categories=None),
        pysubgroup.WRAccQF(),
        result_set_size=max_rules,
        depth=max_conditions,
    )
    # A subgroup of quality 0 or less holds no more of the group than the table does.
    return [[(int(c.feature[1:]), test(c)) for c in rule.conditions]
            for quality, rule in pysubgroup.DFS().execute(task) if quality > 0]


def run(*, input_path, label, positive, out, method, features, max_rules, max_conditions, bins, seed) -> None:
    """Find the rules and write them; `features` is None for every column, and either
    limit None for the method's own."""
    features = features or []
    problems = option_problems(label=label, features=features, max_rules=max_rules,
                               max_conditions=max_conditions, bins=bins, seed=seed)
    if problems:
        raise Refusal(*problems)

    import numpy as np
    import pandas as pd
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.parquet as pq

    try:
        table = pq.read_table(input_path)
    except (OSError, pa.ArrowException) as e:
        raise Refusal(f"input {input_path} cannot be read as Parquet: {e}") from e
    # A category written by another tool comes back dictionary-encoded.
    types = {f.name: str(f.type.value_type if pa.types.is_dictionary(f.type) else f.type)
             for f in table.schema}
    problems = table_problems(types, label, features)
    if problems:
        raise Refusal(*problems)
    features = features or [c for c in table.column_names if c != label]

    labels = table.column(label)
    values = [label_text(v) for v in labels.unique().to_pylist() if v is not None]
    if table.num_rows == 0:
        problems.append("the table has no rows")
    elif labels.null_count:
        problems.append(f"{labels.null_count} rows have a NULL label {label!r}; filter them out in a SQL step first")
    elif positive not in values:
        shown = ", ".join(sorted(values)[:10]) + (", ..." if len(values) > 10 else "")
        problems.append(f"no row's {label!r} is {positive!r}; it holds {shown}")
    elif len(values) == 1:
        problems.append(f"every row's {label!r} is {positive!r}, so there is nothing to tell the group from")

    # The libraries see numbered columns, so no name can clash with one of their own or be
    # read as part of a rule.
    columns = {}
    for n, f in enumerate(features):
        column = table.column(f)
        held = kind(types[f])
        if column.null_count and method == "ripper":
            problems.append(f"{column.null_count} rows have a NULL {f!r}, which ripper cannot use; fill them in a "
                            "SQL step first, or use method subgroups, which can test for one")
            continue
        if held == "text":
            distinct = len(column.unique())
            if distinct > MAX_TEXT_VALUES:
                problems.append(f"text feature {f!r} has {distinct} different values; name the features without it, "
                                f"or group it into {MAX_TEXT_VALUES} or fewer")
            columns[f"f{n}"] = pd.Series(column.to_pylist(), dtype=object)
        elif held == "boolean":
            columns[f"f{n}"] = pd.Series(column.to_pylist(), dtype=object if column.null_count else bool)
        elif held == "integer" and not column.null_count and len(column.unique()) <= bins:
            # One tested value by value stays whole. pysubgroup would cut a longer one into
            # ranges of as many values, not as many rows, so that is taken as a number.
            columns[f"f{n}"] = pd.Series(column.to_numpy())
        else:
            numbers = column.cast(pa.float64(), safe=False)
            if not pc.all(pc.is_finite(numbers), min_count=0).as_py():
                problems.append(f"{f!r} has a NaN or infinite value; replace it or filter it out in a SQL step first")
            columns[f"f{n}"] = pd.Series(numbers.to_numpy())
    if problems:
        raise Refusal(*problems)
    frame = pd.DataFrame(columns)
    in_group = np.array([label_text(v) == positive for v in labels.to_pylist()])

    with warnings.catch_warnings():
        # wittgenstein warns of an empty rule set, which the empty output says.
        warnings.simplefilter("ignore")
        if method == "ripper":
            found = ripper(frame, in_group, max_rules, max_conditions, bins, seed)
        else:
            found = subgroups(frame, in_group, max_rules or SUBGROUPS_MAX_RULES,
                              max_conditions or SUBGROUPS_MAX_CONDITIONS, bins)

    def covered(n: int, test: tuple):
        column = frame[f"f{n}"]
        if test[0] == "missing":
            return column.isna().to_numpy()
        if test[0] == "eq":
            return (column == test[1]).to_numpy(dtype=bool)
        _, above, up_to = test
        inside = column.notna().to_numpy()
        if above is not None:
            inside = inside & (column > above).to_numpy()
        if up_to is not None:
            inside = inside & (column <= up_to).to_numpy()
        return inside

    rows = []
    for number, rule in enumerate(found, start=1):
        # In the table's own column order, so rules over the same columns read alike.
        rule = sorted(rule, key=lambda part: part[0])
        mask = np.ones(len(frame), dtype=bool)
        for n, test in rule:
            mask &= covered(n, test)
        condition = " AND ".join(
            predicate(features[n], test, types[features[n]] in ("float", "halffloat")) for n, test in rule)
        rows.append({
            "rule": number,
            "condition": condition or "true",
            **measures(int(mask.sum()), int((mask & in_group).sum()), len(frame), int(in_group.sum())),
        })
    schema = pa.schema([
        ("rule", pa.int64()), ("condition", pa.string()), ("rows", pa.int64()), ("positives", pa.int64()),
        ("support", pa.float64()), ("precision", pa.float64()), ("recall", pa.float64()),
        ("lift", pa.float64()), ("quality", pa.float64()),
    ])
    out_dir = os.path.dirname(os.path.abspath(out))
    os.makedirs(out_dir, exist_ok=True)
    fd, staged = tempfile.mkstemp(prefix=".rules-", suffix=".parquet", dir=out_dir)
    os.close(fd)
    try:
        pq.write_table(pa.Table.from_pylist(rows, schema=schema), staged, compression="zstd")
        os.replace(staged, out)
    except BaseException:
        if os.path.exists(staged):
            os.remove(staged)
        raise


if __name__ == "__main__":
    sys.exit(main())
