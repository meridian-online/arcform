# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "hmmlearn==0.3.3",
#   "numpy==2.5.5",
#   "pyarrow==26.0.1",
#   "scikit-learn==1.10.0",
#   "scipy==1.18.1",
#   "joblib==1.6.0",
#   "cloudpickle==3.1.3",
#   "narwhals==2.31.0",
#   "threadpoolctl==3.8.0",
# ]
# ///
"""hmmlearn -- arcform operator `hmmlearn@1`: fit a hidden Markov model to sequences.

Everything dataset-specific arrives from the Protocol's `with:`: the table, the columns
that hold the sequence, the order and the observed values, and the number of states. The
script holds no source's columns.

    hmmlearn_states.py --input PATH [--sequence COL] --order-by COL --value COL [--value COL ...]
           --states N [--emissions E] [--covariance C]
           [--restarts N] [--iterations N] [--seed N]
           --out PATH [--parameters PATH] [--log-likelihoods PATH]

One model is fitted to every sequence together, from `--restarts` starting points, and the
fit with the highest log-likelihood is kept. `--out` gets every row with its most likely
state (the Viterbi path), `--parameters` the model, one number to a row, and
`--log-likelihoods` one row for each sequence.

Exit 0 on success; exit 2 with one stderr line per refusal. The refusals decided from the
settings and the column types are importable with the standard library alone, so they are
tested without hmmlearn: the packages load inside `run()`.

Why this runs in Python under uv: none of arc's vetted DuckDB extensions fits a hidden
Markov model, and no Rust crate in wide use does.
"""
from __future__ import annotations

import argparse
import math
import os
import sys
import tempfile
from collections import Counter

EMISSIONS = ("categorical", "poisson", "gaussian")
DEFAULT_EMISSIONS = "gaussian"
COVARIANCES = ("diag", "full", "tied")
DEFAULT_COVARIANCE = "diag"
DEFAULT_RESTARTS = 10
DEFAULT_ITERATIONS = 1000
DEFAULT_SEED = 123456
# numpy's legacy generator, which hmmlearn draws from, takes a 32-bit seed.
MAX_SEED = 2**32 - 1
# A fit has settled when an iteration raises the log-likelihood by less than this.
TOLERANCE = 1e-4
# hmmlearn's own prior on a variance, which keeps a state from closing on one value.
VARIANCE_PRIOR = 1e-2
# Fewer rows than this, summed over their chances of being in a state, are rounding error.
NO_ROWS = 1e-6
STATE = "state"
ROWS = "rows"
LOG_LIKELIHOOD = "log_likelihood"


class Refusal(Exception):
    """The table cannot be fitted as asked; the message says why."""


def option_problems(sequence: str | None, order_by: str, values: list[str], states: int,
                    emissions: str, covariance: str | None, restarts: int, iterations: int,
                    seed: int) -> list[str]:
    """One message per setting that can be refused without reading a table."""
    problems = []
    if not values:
        problems.append("values names no column")
    named = [("sequence", sequence), ("order_by", order_by), *(("values", v) for v in values)]
    for key, col in named:
        if col == "":
            problems.append(f"{key} is empty")
    for col, n in Counter(col for _, col in named if col).items():
        if n > 1:
            problems.append(f"column {col!r} is named more than once in sequence, order_by "
                            "and values")
    # DuckDB reads `State` and `state` as one name, so case does not tell them apart.
    if sequence is not None and sequence.lower() in (ROWS, LOG_LIKELIHOOD):
        problems.append(f"sequence {sequence!r} has the name of a column the step writes; "
                        "rename it in a SQL step first")
    if emissions == "categorical" and len(values) > 1:
        problems.append(f"categorical emissions take one column in values, not {len(values)}")
    if covariance is not None and emissions != "gaussian":
        problems.append(f"covariance is set, but {emissions} emissions have none")
    for key, n in (("states", states), ("restarts", restarts), ("iterations", iterations)):
        if n < 1:
            problems.append(f"{key} {n} must be at least 1")
    if not 0 <= seed <= MAX_SEED:
        problems.append(f"seed {seed} must be between 0 and {MAX_SEED}")
    return problems


def _is_whole(type_name: str) -> bool:
    return type_name.startswith(("int", "uint"))


def _is_number(type_name: str) -> bool:
    return _is_whole(type_name) or type_name.startswith(("float", "double", "halffloat", "decimal"))


def table_problems(columns: dict[str, str], sequence: str | None, order_by: str,
                   values: list[str], emissions: str) -> list[str]:
    """One message per column that is missing or of the wrong type. `columns` maps a
    column's name to its Arrow type, as text."""
    problems = []

    def held(key: str, col: str) -> str | None:
        if col not in columns:
            problems.append(f"the input table has no {key} column {col!r}")
        return columns.get(col)

    kind = held("sequence", sequence) if sequence is not None else None
    if kind and kind.startswith(("float", "double", "halffloat", "list", "large_list",
                                 "fixed_size_list", "struct", "map", "null")):
        problems.append(f"sequence {sequence!r} is {kind}; cast it to text or an integer in a "
                        "SQL step first")
    kind = held("order_by", order_by)
    if kind and not (_is_number(kind) or kind.startswith(("date", "time"))):
        problems.append(f"order_by {order_by!r} is {kind}; it must be a number, a date or a time")
    for col in values:
        kind = held("values", col)
        if not kind:
            continue
        if emissions == "categorical":
            if not (_is_whole(kind) or kind in ("string", "large_string", "bool")):
                problems.append(f"values {col!r} is {kind}; categorical emissions need text, an "
                                "integer or a boolean")
        elif not _is_number(kind):
            problems.append(f"values {col!r} is {kind}; {emissions} emissions need a number")
    for col in columns:
        if col.lower() == STATE:
            problems.append(f"the input table already has a column {col!r}; rename it in a SQL "
                            "step first")
    return problems


def settled(history: list[float]) -> bool:
    """Whether a fit stopped because it had settled. hmmlearn's own `converged` is also true
    of one that only ran out of iterations."""
    return len(history) >= 2 and history[-1] - history[-2] < TOLERANCE


class Fit:
    """The best of the restarts, with its states numbered by what they emit.

    The number EM gives a state depends on where the fit started. Here state 0 has the
    lowest mean (or rate) of the first value column, or, for categorical emissions, is the
    likeliest to emit the first symbol; later columns or symbols settle a tie.
    """

    def __init__(self, x, lengths, *, states, emissions, covariance, restarts, iterations,
                 seed, symbols):
        import numpy as np

        self.np = np
        self.emissions = emissions
        self.shift = np.zeros(x.shape[1])
        self.scale = np.ones(x.shape[1])
        if emissions == "gaussian":
            # hmmlearn's prior on a variance is a fixed amount, which swamps a column whose
            # own variance is small, such as daily returns. In units of each column's
            # standard deviation it is slight whatever the column measures.
            self.shift, self.scale = x.mean(axis=0), x.std(axis=0)
            x = (x - self.shift) / self.scale
        best = None
        for k in range(restarts):
            model = self._model(x, states, covariance, iterations, (seed + k) % (MAX_SEED + 1),
                                symbols)
            found = self._fitted(model, x, lengths)
            if found is not None and (best is None or found > best[0]):
                best = (found, model)
        if best is None:
            raise Refusal(f"none of the {restarts} fits gave a usable model of {states} states; "
                          "try fewer states")
        self.model = model = best[1]
        self.settled = settled(list(model.monitor_.history))
        # A state that only ever ends a sequence has no transition to learn from. Rounding
        # leaves a trace of one, which hmmlearn scales up to a certainty; even odds say
        # instead that nothing is known.
        followed = np.ones(len(x), dtype=bool)
        followed[np.cumsum(lengths) - 1] = False
        self._even_odds(model, model.predict_proba(x, lengths)[followed].sum(axis=0) < NO_ROWS)

        if emissions == "gaussian":
            shown = model.means_ * self.scale + self.shift
            key = model.means_
        elif emissions == "poisson":
            shown = model.lambdas_
            key = shown
        else:
            shown = model.emissionprob_
            key = -shown
        self.emitted = shown
        # Rounded, so that two chances of nearly nothing tie and do not order the states.
        self.order = sorted(range(states), key=lambda s: tuple((key[s].round(6) + 0.0).tolist()))
        place = np.empty(states, dtype="int64")
        place[self.order] = np.arange(states)

        # Decoded and scored a sequence at a time: each is a path and a total of its own.
        path, self.log_likelihoods, start = [], [], 0
        for n in lengths:
            part = x[start:start + n]
            path.append(model.decode(part)[1])
            # Back from standard deviations to the columns' own units.
            self.log_likelihoods.append(float(model.score(part) - n * np.log(self.scale).sum()))
            start += n
        self.states = place[np.concatenate(path)]

    def _model(self, x, states, covariance, iterations, seed, symbols):
        from hmmlearn import hmm

        options = {"n_components": states, "n_iter": iterations, "tol": TOLERANCE,
                   "random_state": seed}
        if self.emissions == "poisson":
            # hmmlearn draws every column's first rates from the counts of all of them, which
            # puts a small column's rates out of reach. This makes the same draw a column at
            # a time. A shape under 1, from a column that is nearly always zero, would draw
            # rates of nothing, which no fit recovers from, so it is held at 1.
            model = hmm.PoissonHMM(init_params="st", **options)
            mean, var = x.mean(axis=0), x.var(axis=0)
            shape = self.np.maximum(mean**2 / var, 1)
            model.lambdas_ = self.np.random.RandomState(seed).gamma(
                shape, mean / shape, size=(states, x.shape[1]))
            return model
        if self.emissions == "categorical":
            return hmm.CategoricalHMM(n_features=symbols, **options)
        # hmmlearn adds the prior to every cell of a full covariance; on the diagonal alone
        # it also keeps the matrix invertible when two columns move together.
        prior = VARIANCE_PRIOR if covariance == "diag" else VARIANCE_PRIOR * self.np.eye(x.shape[1])
        return hmm.GaussianHMM(covariance_type=covariance, covars_prior=prior, **options)

    def _fitted(self, model, x, lengths) -> float | None:
        """Fit `model`, and give its log-likelihood, or None when it is no model at all: a
        state no row belongs to has no mean, and leaves the fit undefined."""
        np = self.np
        try:
            model.fit(x, lengths)
            # hmmlearn leaves a state it saw no transition from with a row of zeros, then
            # refuses to score the model.
            self._even_odds(model, model.transmat_.sum(axis=1) == 0)
            found = float(model.score(x, lengths))
        except (ValueError, np.linalg.LinAlgError):
            return None
        return found if math.isfinite(found) else None

    def _even_odds(self, model, unseen) -> None:
        """Make each next state as likely as any other after each `unseen` state."""
        if unseen.any():
            model.transmat_ = self.np.where(unseen[:, None], 1 / len(unseen), model.transmat_)

    def parameters(self, values: list[str], symbols: list[str] | None):
        """The model, one number to a row, as (parameter, state, to_state, value_column,
        other_column, symbol, value)."""
        m = self.model
        for i, s in enumerate(self.order):
            yield "initial", i, None, None, None, None, m.startprob_[s]
        for i, s in enumerate(self.order):
            for j, t in enumerate(self.order):
                yield "transition", i, j, None, None, None, m.transmat_[s, t]
        for i, s in enumerate(self.order):
            if self.emissions == "categorical":
                for symbol, p in zip(symbols, self.emitted[s]):
                    yield "emission", i, None, values[0], None, symbol, p
                continue
            name = "rate" if self.emissions == "poisson" else "mean"
            for col, v in zip(values, self.emitted[s]):
                yield name, i, None, col, None, None, v
        if self.emissions != "gaussian":
            return
        for i, s in enumerate(self.order):
            covariance = m.covars_[s] * self.np.outer(self.scale, self.scale)
            for a, col in enumerate(values):
                for b, other in enumerate(values):
                    if a == b or m.covariance_type != "diag":
                        yield "covariance", i, None, col, other, None, covariance[a, b]


def run(*, input_path, sequence, order_by, values, states, emissions, covariance, restarts,
        iterations, seed, out, parameters_path, log_likelihoods_path) -> int:
    problems = option_problems(sequence, order_by, values, states, emissions, covariance,
                               restarts, iterations, seed)
    if problems:
        return _refuse(problems)

    # One thread for the arithmetic under numpy and scikit-learn, set before they load: a
    # sum split between threads can round differently from run to run.
    for name in ("OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS",
                 "VECLIB_MAXIMUM_THREADS"):
        os.environ[name] = "1"
    import logging
    import warnings

    import numpy as np
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.parquet as pq

    # A restart that goes nowhere is expected and passed over; its complaints are not news.
    logging.getLogger("hmmlearn").setLevel(logging.CRITICAL)

    def sortable(column):
        """A column's values as Python can order them, times as whole numbers."""
        kind = column.type
        if pa.types.is_date32(kind) or pa.types.is_time32(kind):
            column = column.cast(pa.int32())
        elif pa.types.is_temporal(kind):
            column = column.cast(pa.int64())
        return column.to_pylist()

    def numbers(table, col):
        """One value column as float64, refusing what its emissions cannot hold."""
        held = pc.cast(table.column(col), pa.float64(), safe=False).to_numpy()
        if not np.isfinite(held).all():
            raise Refusal(f"values {col!r} holds NaN or infinity; filter it out in a SQL step first")
        if emissions == "poisson" and ((held < 0) | (held != np.floor(held)) | (held > 2**53)).any():
            raise Refusal(f"values {col!r} holds a number that is not a count; poisson emissions "
                          "need whole numbers of 0 or more")
        if (held == held[0]).all():
            raise Refusal(f"values {col!r} holds one value throughout, so it says nothing about "
                          "a state; leave it out")
        if emissions == "gaussian":
            with np.errstate(all="ignore"):
                spread = held.std()
            if not (math.isfinite(spread) and spread > 0):
                raise Refusal(f"values {col!r} is too large or too small to work with; rescale "
                              "it in a SQL step first")
        return held

    try:
        try:
            # partitioning=None: a folder named `year=2024` must not add a column.
            table = pq.read_table(input_path, partitioning=None)
        except (OSError, pa.ArrowException) as e:
            raise Refusal(f"{input_path} cannot be read as Parquet: {e}")
        # Text a writer stored as a dictionary is still text.
        for at, field in enumerate(table.schema):
            if pa.types.is_dictionary(field.type) and field.name in (sequence, *values):
                table = table.set_column(at, field.name,
                                         table.column(at).cast(field.type.value_type))
        problems = table_problems({f.name: str(f.type) for f in table.schema}, sequence,
                                  order_by, values, emissions)
        if problems:
            return _refuse(problems)
        if table.num_rows == 0:
            raise Refusal("the input table has no rows")
        for col in (sequence, order_by, *values):
            nulls = table.column(col).null_count if col is not None else 0
            if nulls:
                raise Refusal(f"{nulls} rows have a NULL {col!r}; filter or fill them in a SQL "
                              "step first")

        # The rows in order, whatever order the file holds them in.
        place = sortable(table.column(order_by))
        if any(isinstance(p, float) and not math.isfinite(p) for p in place):
            raise Refusal(f"order_by {order_by!r} holds NaN or infinity; filter it out in a SQL "
                          "step first")
        group = sortable(table.column(sequence)) if sequence is not None else [0] * len(place)
        order = sorted(range(len(place)), key=lambda n: (group[n], place[n]))
        lengths = []
        for before, at in zip([None, *order], order):
            if before is None or group[before] != group[at]:
                lengths.append(0)
            elif place[before] == place[at]:
                where = f" of sequence {group[at]!r}" if sequence is not None else ""
                if sequence is not None and pa.types.is_temporal(table.schema.field(sequence).type):
                    named = table.column(sequence).slice(at, 1).cast(pa.string())
                    where = f" of sequence {named[0].as_py()}"
                raise Refusal(f"two rows{where} have the same {order_by!r}, so their order is "
                              "not known; make it unique in a SQL step first")
            lengths[-1] += 1
        if max(lengths) < 2:
            raise Refusal("no sequence has two rows, so there is no transition to learn from")
        if len(order) < states:
            raise Refusal(f"{len(order)} rows cannot tell {states} states apart")
        table = table.take(pa.array(order, pa.int64()))

        symbols = None
        if emissions == "categorical":
            held = table.column(values[0])
            known = pc.unique(held)
            known = known.take(pc.sort_indices(known.cast(pa.uint8())
                                               if pa.types.is_boolean(known.type) else known))
            if len(known) < 2:
                raise Refusal(f"values {values[0]!r} holds one value throughout, so it says "
                              "nothing about a state")
            x = pc.index_in(held, value_set=known).to_numpy().astype("int64")[:, None]
            symbols = known.cast(pa.string()).to_pylist()
        else:
            x = np.column_stack([numbers(table, col) for col in values])
            if emissions == "poisson":
                x = x.astype("int64")

        with warnings.catch_warnings(), np.errstate(all="ignore"):
            warnings.simplefilter("ignore")
            fit = Fit(x, lengths, states=states, emissions=emissions,
                      covariance=covariance or DEFAULT_COVARIANCE, restarts=restarts,
                      iterations=iterations, seed=seed, symbols=len(symbols or ()))
    except Refusal as e:
        return _refuse([str(e)])

    writes = [(out, table.append_column(STATE, pa.array(fit.states, pa.int64())))]
    if parameters_path is not None:
        rows = list(fit.parameters(values, symbols))
        text, whole = pa.string(), pa.int64()
        schema = [("parameter", text), (STATE, whole), ("to_state", whole),
                  ("value_column", text), ("other_column", text), ("symbol", text),
                  ("value", pa.float64())]
        writes.append((parameters_path, pa.table({
            name: pa.array([row[at] for row in rows], kind)
            for at, (name, kind) in enumerate(schema)
        })))
    if log_likelihoods_path is not None:
        columns = {}
        if sequence is not None:
            firsts = np.cumsum([0, *lengths[:-1]])
            columns[sequence] = table.column(sequence).take(pa.array(firsts, pa.int64()))
        columns[ROWS] = pa.array(lengths, pa.int64())
        columns[LOG_LIKELIHOOD] = pa.array(fit.log_likelihoods, pa.float64())
        writes.append((log_likelihoods_path, pa.table(columns)))
    _write(pq, writes)
    if not fit.settled:
        print(f"hmmlearn: the best fit had not settled after {iterations} iterations; raise "
              "iterations for a closer one", file=sys.stderr)
    return 0


def _write(pq, writes: list[tuple]) -> None:
    """Write every table beside its path, then rename them all into place, so a failed
    write leaves the old files."""
    staged = []
    try:
        for path, table in writes:
            fd, temp = tempfile.mkstemp(prefix=".hmmlearn-", suffix=".parquet",
                                        dir=os.path.dirname(os.path.abspath(path)))
            os.close(fd)
            staged.append((temp, path))
            pq.write_table(table, temp, compression="zstd")
        for temp, path in staged:
            os.replace(temp, path)
    finally:
        for temp, _ in staged:
            if os.path.exists(temp):
                os.remove(temp)


def _refuse(lines: list[str]) -> int:
    for line in lines:
        print(f"hmmlearn: {line}", file=sys.stderr)
    return 2


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="hmmlearn_states.py")
    p.add_argument("--input", required=True)
    p.add_argument("--sequence")
    p.add_argument("--order-by", required=True)
    p.add_argument("--value", action="append", required=True)
    p.add_argument("--states", type=int, required=True)
    p.add_argument("--emissions", choices=EMISSIONS, default=DEFAULT_EMISSIONS)
    p.add_argument("--covariance", choices=COVARIANCES)
    p.add_argument("--restarts", type=int, default=DEFAULT_RESTARTS)
    p.add_argument("--iterations", type=int, default=DEFAULT_ITERATIONS)
    p.add_argument("--seed", type=int, default=DEFAULT_SEED)
    p.add_argument("--out", required=True)
    p.add_argument("--parameters")
    p.add_argument("--log-likelihoods")
    args = p.parse_args(argv)
    return run(input_path=args.input, sequence=args.sequence, order_by=args.order_by,
               values=args.value, states=args.states, emissions=args.emissions,
               covariance=args.covariance, restarts=args.restarts, iterations=args.iterations,
               seed=args.seed, out=args.out, parameters_path=args.parameters,
               log_likelihoods_path=args.log_likelihoods)


if __name__ == "__main__":
    sys.exit(main())
