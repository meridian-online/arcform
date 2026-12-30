# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "ydf==0.17.0",
#   "pyarrow==26.0.1",
#   "absl-py==2.5.1",
#   "numpy==2.6.0",
#   "protobuf==7.37.1",
# ]
# ///
"""ydf_analyze -- arcform operator `ydf_analyze@1`: explain a saved YDF decision forest.

    ydf_analyze.py --model DIR --mode M --out PATH
                   [--data PATH] [--feature COL ...] [--num-bins N]
                   [--permutation-rounds N] [--max-trees N] [--max-depth N]

Loads a saved YDF model directory (`--model`, written by `ydf@1`) and writes a Parquet
table explaining it in one of four modes:

  importance          Variable importances from the model, plus permutation importances
                      when `--data` (with the model's label) is given.
  partial_dependence  Mean model prediction over a grid of values for each feature on
                      `--data` (label not required).
  shap                Per-row TreeSHAP values (`model.predict_shap`) for every row of
                      `--data` (label not required).
  structure           One row per node across the forest's trees, with split conditions,
                      leaf values and a readable text diagram on each tree's root row.

Exit 0 on success; exit 2 with one stderr line per refusal, before anything is written.
What can be refused from the options and column types is importable with the standard
library alone: ydf, numpy and pyarrow load inside `run()`.
"""
from __future__ import annotations

import argparse
import os
import sys
import tempfile

MODES = ("partial_dependence", "shap", "structure", "importance")
DEFAULT_NUM_BINS = 20
DEFAULT_PERMUTATION_ROUNDS = 1

# Files a directory YDF saved a model into always holds.
MODEL_MARKERS = ("data_spec.pb", "header.pb")


def _fits(kind: str, type_name: str) -> bool:
    """Whether a column of Arrow type `type_name` can feed a feature YDF holds as `kind`."""
    t = type_name.lower()
    if kind == "NUMERICAL":
        return t.startswith(("int", "uint", "float", "double", "halffloat", "decimal"))
    if kind == "BOOLEAN":
        return t == "bool"
    if kind == "CATEGORICAL":
        return not t.startswith(("float", "double", "halffloat", "decimal", "list", "struct"))
    if kind == "LIST":
        return t.startswith(("fixed_size_list", "list", "large_list"))
    return True


def option_problems(
    *,
    mode: str,
    data_path: str | None,
    features: list[str],
    num_bins: int | None,
    permutation_rounds: int | None,
    max_trees: int | None,
    max_depth: int | None,
) -> list[str]:
    """Refusals decidable from CLI options alone, without touching disk or importing ydf."""
    problems: list[str] = []
    if mode not in MODES:
        problems.append(f"mode {mode!r} is not one of {', '.join(MODES)}")
        return problems
    if mode in ("partial_dependence", "shap") and data_path is None:
        problems.append(f"mode {mode!r} requires `data`")
    if mode == "structure" and data_path is not None:
        problems.append("mode 'structure' takes no `data`")
    if features:
        seen: set[str] = set()
        for f in features:
            if not f:
                problems.append("`features` holds an empty column name")
            elif f in seen:
                problems.append(f"feature {f!r} is named more than once")
            seen.add(f)
    if num_bins is not None and num_bins < 2:
        problems.append(f"num_bins {num_bins} must be at least 2")
    if permutation_rounds is not None and permutation_rounds < 1:
        problems.append(f"permutation_rounds {permutation_rounds} must be at least 1")
    if max_trees is not None and max_trees < 1:
        problems.append(f"max_trees {max_trees} must be at least 1")
    if max_depth is not None and max_depth < 1:
        problems.append(f"max_depth {max_depth} must be at least 1")
    return problems


def data_problems(
    *,
    mode: str,
    model_features: dict[str, str],
    label: str | None,
    data_schema: dict[str, str],
    requested_features: list[str],
    num_rows: int,
) -> list[str]:
    """Refusals decidable from the model's feature specs and the Parquet schema of `data`."""
    problems: list[str] = []
    for name, kind in model_features.items():
        if name not in data_schema:
            problems.append(f"data has no feature column {name!r}")
        elif not _fits(kind, data_schema[name]):
            problems.append(
                f"feature {name!r} is {data_schema[name]} in data and the model "
                f"learned it as {kind.lower()}"
            )
    if mode == "importance" and label is not None and label not in data_schema:
        problems.append(
            f"data has no label column {label!r}; permutation importance needs the model's label"
        )
    if mode == "partial_dependence":
        for f in requested_features:
            if f not in model_features:
                problems.append(f"feature {f!r} is not an input feature of the model")
    if mode in ("importance", "partial_dependence") and num_rows == 0:
        problems.append(f"data has no rows; mode {mode!r} needs at least one row")
    return problems


def _refuse(lines: list[str]) -> int:
    for line in lines:
        print(f"ydf_analyze: {line}", file=sys.stderr)
    return 2


def _write_parquet(table, out_path: str) -> None:
    import pyarrow.parquet as pq

    out_dir = os.path.dirname(os.path.abspath(out_path))
    os.makedirs(out_dir, exist_ok=True)
    fd, staged = tempfile.mkstemp(prefix=".ydf-analyze-", suffix=".parquet", dir=out_dir)
    os.close(fd)
    try:
        pq.write_table(table, staged, compression="zstd")
        os.replace(staged, out_path)
    except BaseException:
        if os.path.exists(staged):
            os.remove(staged)
        raise


def _source_features(
    model, data_schema: dict[str, str] | None = None
) -> tuple[dict[str, str], set[str]]:
    """Map each Parquet source column the model reads to its expected kind, and list
    which of those source columns are unstacked fixed-length list features."""
    from ydf.dataset.io import dataset_io

    ds = model.data_spec()
    unstacked_cols: dict[int, str] = {}
    for u in ds.unstackeds:
        for idx in range(u.begin_column_idx, u.begin_column_idx + u.size):
            unstacked_cols[idx] = u.original_name
    col_idx_by_name = {col.name: i for i, col in enumerate(ds.columns)}

    source_map: dict[str, str] = {}
    list_sources: set[str] = set()
    for feat in model.input_features():
        idx = col_idx_by_name.get(feat.name)
        if idx is not None and idx in unstacked_cols:
            base = unstacked_cols[idx]
            source_map[base] = "LIST"
            list_sources.add(base)
            continue
        if data_schema is not None and feat.name not in data_schema:
            parsed = dataset_io.parse_unrolled_feature_name(feat.name)
            if (
                parsed is not None
                and parsed[0] in data_schema
                and _fits("LIST", data_schema[parsed[0]])
            ):
                base = parsed[0]
                source_map[base] = "LIST"
                list_sources.add(base)
                continue
        source_map[feat.name] = feat.semantic.name
    return source_map, list_sources


def _null_column_for_spec(pa, col_spec, n_rows: int):
    """Synthesise an all-NULL column matching an unused data_spec column's type."""
    from yggdrasil_decision_forests.dataset import data_spec_pb2

    if col_spec.type in (
        data_spec_pb2.NUMERICAL,
        data_spec_pb2.DISCRETIZED_NUMERICAL,
    ):
        return pa.nulls(n_rows, type=pa.float64())
    if col_spec.type == data_spec_pb2.BOOLEAN:
        return pa.array([False] * n_rows, type=pa.bool_())
    return pa.nulls(n_rows, type=pa.string())


def _analyze_dataset(pa, model, data, source_feature_names: list[str]):
    """Build the table `model.analyze` expects: every source feature, the label, and any
    unused column kept in `model.data_spec()` (for example an all-NULL column dropped
    from the model's inputs during training)."""
    from ydf.dataset.io import dataset_io

    ds = model.data_spec()
    unstacked_idx = {
        idx
        for u in ds.unstackeds
        for idx in range(u.begin_column_idx, u.begin_column_idx + u.size)
    }
    selected: list[str] = []
    seen: set[str] = set()
    for name in [*source_feature_names, model.label()]:
        if name not in seen:
            selected.append(name)
            seen.add(name)

    data_cols = set(data.column_names)
    synthetic: list[tuple[str, object]] = []
    for idx, col_spec in enumerate(ds.columns):
        name = col_spec.name
        if name in seen or idx in unstacked_idx:
            continue
        parsed = dataset_io.parse_unrolled_feature_name(name)
        if parsed is not None:
            base = parsed[0]
            if base in seen:
                continue
            if base in data_cols:
                selected.append(base)
                seen.add(base)
                continue
        if name in data_cols:
            selected.append(name)
            seen.add(name)
        else:
            synthetic.append((name, _null_column_for_spec(pa, col_spec, data.num_rows)))
            seen.add(name)

    table = data.select(selected)
    for name, arr in synthetic:
        table = table.append_column(name, arr)
    return table


def _importance_table(pa, model, data, source_feature_names: list[str], permutation_rounds: int):
    rows: list[tuple[str, str, str, float, int]] = []
    if data is None:
        raw_vis = {f"[In model] {k}": v for k, v in model.variable_importances().items()}
    else:
        analysis = model.analyze(
            _analyze_dataset(pa, model, data, source_feature_names),
            partial_dependence_plot=False,
            conditional_expectation_plot=False,
            permutation_variable_importance=True,
            shap_values=False,
            permutation_variable_importance_rounds=permutation_rounds,
            num_threads=1,
            maximum_duration=None,
        )
        raw_vis = analysis.variable_importances()

    grouped: list[tuple[str, str, list[tuple[float, str]]]] = []
    for raw_name, entries in raw_vis.items():
        if raw_name.startswith("[In model] "):
            source = "model"
            metric = raw_name[len("[In model] "):]
        else:
            source = "permutation"
            metric = raw_name
        grouped.append((source, metric, [(float(score), str(feat)) for score, feat in entries]))

    grouped.sort(key=lambda item: (item[0], item[1]))
    for source, metric, entries in grouped:
        ordered = sorted(entries, key=lambda item: (-item[0], item[1]))
        for rank, (score, feat) in enumerate(ordered, start=1):
            rows.append((source, metric, feat, score, rank))

    return pa.table({
        "source": pa.array([r[0] for r in rows], pa.string()),
        "metric": pa.array([r[1] for r in rows], pa.string()),
        "feature": pa.array([r[2] for r in rows], pa.string()),
        "importance": pa.array([r[3] for r in rows], pa.float64()),
        "rank": pa.array([r[4] for r in rows], pa.int64()),
    })


def _cat_text(value) -> str:
    """Format a categorical value as YDF stores it: Python booleans become 'true'/'false'."""
    if isinstance(value, bool):
        return "true" if value else "false"
    return str(value)


def _categorical_replacement(pa, value: str, n_rows: int, col_type):
    if pa.types.is_boolean(col_type):
        return pa.array([value == "true"] * n_rows, pa.bool_())
    return pa.array([value] * n_rows, pa.string()).cast(col_type)


def _categorical_vocabulary(model, feat: str) -> set[str] | None:
    """Return the model's known categorical vocabulary for `feat` (excluding '<OOD>'), if any."""
    from ydf.dataset import dataspec

    for col in model.data_spec().columns:
        if col.name == feat and col.HasField("categorical"):
            return set(dataspec.categorical_column_dictionary_to_list(col)) - {"<OOD>"}
    return None


def _partial_dependence_table(
    pa, np, model, data, source_features: dict[str, str], target_features: list[str],
    num_bins: int, classification: bool,
):
    all_features = list(source_features)
    base = data.select(all_features)
    n_rows = base.num_rows
    classes = model.label_classes() if classification else None

    out_feature: list[str] = []
    out_grid_idx: list[int] = []
    out_value: list[str] = []
    out_numeric: list[float | None] = []
    out_class: list[str | None] = []
    out_prediction: list[float] = []

    for feat in target_features:
        col_idx = all_features.index(feat)
        col = base.column(col_idx)
        kind = source_features[feat]
        if kind == "NUMERICAL":
            raw_vals = [float(v) for v in col.to_pylist() if v is not None]
            finite = [v for v in raw_vals if np.isfinite(v)]
            if not finite:
                raise ValueError(f"feature {feat!r} has no finite numeric values in data")
            quantiles = np.quantile(np.array(finite, dtype=np.float64), np.linspace(0.0, 1.0, num_bins))
            grid_vals = [float(v) for v in np.unique(quantiles)]
            grid_entries = [(str(v), v, pa.array([v] * n_rows, pa.float64())) for v in grid_vals]
        elif kind == "BOOLEAN":
            distinct = sorted({bool(v) for v in col.to_pylist() if v is not None})
            if not distinct:
                raise ValueError(f"feature {feat!r} has no non-null values in data")
            grid_entries = [
                ("true" if v else "false", None, pa.array([v] * n_rows, pa.bool_()))
                for v in distinct
            ]
        else:
            # YDF treats empty strings as missing categorical values, not as out-of-vocabulary
            # tokens, and stores nullable booleans as lowercase 'true'/'false'.
            distinct = sorted(
                {_cat_text(v) for v in col.to_pylist() if v is not None and _cat_text(v) != ""}
            )
            if not distinct:
                raise ValueError(f"feature {feat!r} has no non-empty values in data")
            col_type = col.type
            vocab = _categorical_vocabulary(model, feat)
            if vocab is not None:
                # Score only categories the model distinguishes, plus at most one '<OOD>'
                # entry when out-of-vocabulary values appear in `data`, so high-cardinality
                # id or text columns do not trigger one full-table pass per unique value.
                in_vocab = [v for v in distinct if v in vocab]
                oov = [v for v in distinct if v not in vocab]
                grid_entries = [
                    (v, None, _categorical_replacement(pa, v, n_rows, col_type))
                    for v in in_vocab
                ]
                if oov:
                    grid_entries.append(
                        ("<OOD>", None, _categorical_replacement(pa, oov[0], n_rows, col_type))
                    )
            else:
                grid_entries = [
                    (v, None, _categorical_replacement(pa, v, n_rows, col_type))
                    for v in distinct
                ]

        for grid_idx, (val_text, num_val, replacement) in enumerate(grid_entries):
            modified = base.set_column(col_idx, feat, replacement)
            preds = np.asarray(model.predict(modified, num_threads=1), dtype=np.float64)
            if classes is None:
                out_feature.append(feat)
                out_grid_idx.append(grid_idx)
                out_value.append(val_text)
                out_numeric.append(num_val)
                out_class.append(None)
                out_prediction.append(float(np.mean(preds)))
            elif preds.ndim == 1:
                p1 = float(np.mean(preds))
                for cls, prob in ((classes[0], 1.0 - p1), (classes[1], p1)):
                    out_feature.append(feat)
                    out_grid_idx.append(grid_idx)
                    out_value.append(val_text)
                    out_numeric.append(num_val)
                    out_class.append(cls)
                    out_prediction.append(prob)
            else:
                means = np.mean(preds, axis=0)
                for cls_idx, cls in enumerate(classes):
                    out_feature.append(feat)
                    out_grid_idx.append(grid_idx)
                    out_value.append(val_text)
                    out_numeric.append(num_val)
                    out_class.append(cls)
                    out_prediction.append(float(means[cls_idx]))

    return pa.table({
        "feature": pa.array(out_feature, pa.string()),
        "grid_index": pa.array(out_grid_idx, pa.int64()),
        "value": pa.array(out_value, pa.string()),
        "numeric_value": pa.array(out_numeric, pa.float64()),
        "class": pa.array(out_class, pa.string()),
        "prediction": pa.array(out_prediction, pa.float64()),
    })


def _shap_table(pa, model, data, source_feature_names: list[str], classification: bool):
    feature_names = [f.name for f in model.input_features()]
    classes = model.label_classes() if classification else None
    n_rows = data.num_rows
    if n_rows == 0:
        cols = {
            "row_index": pa.array([], pa.int64()),
            "class": pa.array([], pa.string()),
            "base_value": pa.array([], pa.float64()),
        }
        for feat in feature_names:
            cols[f"shap_{feat}"] = pa.array([], pa.float64())
        return pa.table(cols)

    shap_values, initial_values = model.predict_shap(
        data.select(source_feature_names), num_threads=1
    )
    row_indices: list[int] = []
    out_classes: list[str | None] = []
    base_values: list[float] = []
    feat_cols: dict[str, list[float]] = {feat: [] for feat in feature_names}

    if initial_values.ndim == 0:
        cls_label = classes[1] if classes is not None else None
        base = float(initial_values)
        for r in range(n_rows):
            row_indices.append(r)
            out_classes.append(cls_label)
            base_values.append(base)
            for feat in feature_names:
                feat_cols[feat].append(float(shap_values[feat][r]))
    else:
        n_classes = int(initial_values.shape[0])
        for r in range(n_rows):
            for c in range(n_classes):
                row_indices.append(r)
                out_classes.append(classes[c] if classes is not None else None)
                base_values.append(float(initial_values[c]))
                for feat in feature_names:
                    feat_cols[feat].append(float(shap_values[feat][r, c]))

    cols = {
        "row_index": pa.array(row_indices, pa.int64()),
        "class": pa.array(out_classes, pa.string()),
        "base_value": pa.array(base_values, pa.float64()),
    }
    for feat in feature_names:
        cols[f"shap_{feat}"] = pa.array(feat_cols[feat], pa.float64())
    return pa.table(cols)


def _condition_feature_name(cond, data_spec) -> str | None:
    if hasattr(cond, "attribute"):
        attr = cond.attribute
        if isinstance(attr, int) and 0 <= attr < len(data_spec.columns):
            return data_spec.columns[attr].name
        return str(attr)
    if hasattr(cond, "attributes") and cond.attributes:
        names = [
            data_spec.columns[a].name if isinstance(a, int) and 0 <= a < len(data_spec.columns) else str(a)
            for a in cond.attributes
        ]
        return ", ".join(names)
    return None


def _structure_table(pa, model, max_trees: int | None, max_depth: int | None):
    data_spec = model.data_spec()
    total_trees = model.num_trees()
    limit = total_trees if max_trees is None else min(total_trees, max_trees)

    trees: list[int] = []
    node_ids: list[int] = []
    parent_ids: list[int | None] = []
    branches: list[str | None] = []
    depths: list[int] = []
    is_leaves: list[bool] = []
    features: list[str | None] = []
    conditions: list[str | None] = []
    missing_pos: list[bool | None] = []
    scores: list[float | None] = []
    num_examples: list[float | None] = []
    values: list[str | None] = []
    tree_texts: list[str | None] = []

    for tree_idx in range(limit):
        tree = model.get_tree(tree_idx)
        pretty = tree.pretty(data_spec, max_depth=max_depth)
        next_id = 0

        def visit(node, parent_id: int | None, branch: str | None, depth: int) -> None:
            nonlocal next_id
            my_id = next_id
            next_id += 1
            leaf = not hasattr(node, "condition")
            cond = None if leaf else node.condition
            val = getattr(node, "value", None)

            trees.append(tree_idx)
            node_ids.append(my_id)
            parent_ids.append(parent_id)
            branches.append(branch)
            depths.append(depth)
            is_leaves.append(leaf)
            features.append(None if cond is None else _condition_feature_name(cond, data_spec))
            conditions.append(None if cond is None else cond.pretty(data_spec))
            missing_pos.append(None if cond is None else bool(cond.missing))
            scores.append(
                None
                if cond is None or getattr(cond, "score", None) is None
                else float(cond.score)
            )
            num_examples.append(
                None
                if val is None or getattr(val, "num_examples", None) is None
                else float(val.num_examples)
            )
            values.append(None if val is None else val.pretty())
            tree_texts.append(pretty if depth == 0 else None)

            if not leaf and (max_depth is None or depth < max_depth):
                visit(node.pos_child, my_id, "positive", depth + 1)
                visit(node.neg_child, my_id, "negative", depth + 1)

        visit(tree.root, None, None, 0)

    return pa.table({
        "tree": pa.array(trees, pa.int64()),
        "node_id": pa.array(node_ids, pa.int64()),
        "parent_id": pa.array(parent_ids, pa.int64()),
        "branch": pa.array(branches, pa.string()),
        "depth": pa.array(depths, pa.int64()),
        "is_leaf": pa.array(is_leaves, pa.bool_()),
        "feature": pa.array(features, pa.string()),
        "condition": pa.array(conditions, pa.string()),
        "missing_goes_positive": pa.array(missing_pos, pa.bool_()),
        "score": pa.array(scores, pa.float64()),
        "num_examples": pa.array(num_examples, pa.float64()),
        "value": pa.array(values, pa.string()),
        "tree_text": pa.array(tree_texts, pa.string()),
    })


def _parse_args(argv):
    p = argparse.ArgumentParser(prog="ydf_analyze.py")
    p.add_argument("--model", required=True)
    p.add_argument("--mode", choices=MODES, required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--data")
    p.add_argument("--feature", action="append", dest="features")
    p.add_argument("--num-bins", type=int)
    p.add_argument("--permutation-rounds", type=int)
    p.add_argument("--max-trees", type=int)
    p.add_argument("--max-depth", type=int)
    return p.parse_args(argv)


def main(argv=None) -> int:
    args = _parse_args(argv)
    return run(
        model_path=args.model,
        mode=args.mode,
        out=args.out,
        data_path=args.data,
        features=args.features,
        num_bins=args.num_bins,
        permutation_rounds=args.permutation_rounds,
        max_trees=args.max_trees,
        max_depth=args.max_depth,
    )


def run(
    *,
    model_path: str,
    mode: str,
    out: str,
    data_path: str | None = None,
    features: list[str] | None = None,
    num_bins: int | None = None,
    permutation_rounds: int | None = None,
    max_trees: int | None = None,
    max_depth: int | None = None,
) -> int:
    """Explain the YDF model at `model_path` in `mode` and write the Parquet table `out`."""
    features = features or []
    refusals = option_problems(
        mode=mode,
        data_path=data_path,
        features=features,
        num_bins=num_bins,
        permutation_rounds=permutation_rounds,
        max_trees=max_trees,
        max_depth=max_depth,
    )
    if not all(os.path.isfile(os.path.join(model_path, m)) for m in MODEL_MARKERS):
        refusals.append(f"model {model_path} is not a directory holding a YDF model")
    if refusals:
        return _refuse(refusals)

    import numpy as np
    import pyarrow as pa
    import pyarrow.parquet as pq
    import ydf

    ydf.verbose(0)
    try:
        model = ydf.load_model(model_path)
    except Exception as e:
        return _refuse([f"model {model_path} cannot be loaded: {e}"])

    task = model.task()
    if task not in (ydf.Task.CLASSIFICATION, ydf.Task.REGRESSION):
        return _refuse(
            [f"the model's task is {task.name}, and only classification and regression are analysed"]
        )
    classification = task == ydf.Task.CLASSIFICATION
    data = None
    data_schema: dict[str, str] | None = None
    if data_path is not None:
        try:
            data = pq.read_table(data_path)
        except (OSError, pa.ArrowException) as e:
            return _refuse([f"data {data_path} cannot be read as Parquet: {e}"])
        data_schema = {f.name: str(f.type) for f in data.schema}

    source_features, list_sources = _source_features(model, data_schema)
    source_feature_names = list(source_features)

    if data is not None and data_schema is not None:
        problems = data_problems(
            mode=mode,
            model_features=source_features,
            label=model.label(),
            data_schema=data_schema,
            requested_features=features,
            num_rows=data.num_rows,
        )
        if not problems and mode == "importance":
            label_col = data.column(model.label())
            if label_col.null_count:
                problems.append(
                    f"{label_col.null_count} rows in data have a NULL label {model.label()!r}; "
                    "filter them out in a SQL step first"
                )
        if not problems and mode == "partial_dependence":
            target_check = features or source_feature_names
            for feat in target_check:
                if feat in list_sources:
                    problems.append(
                        f"partial_dependence does not support list feature {feat!r}; "
                        "name scalar features with `features`"
                    )
        if problems:
            return _refuse(problems)

    try:
        if mode == "importance":
            rounds = permutation_rounds if permutation_rounds is not None else DEFAULT_PERMUTATION_ROUNDS
            result = _importance_table(pa, model, data, source_feature_names, rounds)
        elif mode == "partial_dependence":
            target_features = features or source_feature_names
            bins = num_bins if num_bins is not None else DEFAULT_NUM_BINS
            result = _partial_dependence_table(
                pa, np, model, data, source_features, target_features, bins, classification
            )
        elif mode == "shap":
            result = _shap_table(pa, model, data, source_feature_names, classification)
        else:
            if not hasattr(model, "get_tree") or not hasattr(model, "num_trees"):
                return _refuse(["model is not a decision forest and has no tree structure"])
            result = _structure_table(pa, model, max_trees, max_depth)
    except Exception as e:
        return _refuse([f"{mode} failed: {e}"])

    _write_parquet(result, out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
