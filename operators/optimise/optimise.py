# /// script
# requires-python = ">=3.12,<3.13"
# dependencies = [
#   "highspy==1.16.1",
#   "numpy==2.5.5",
#   "pyarrow==26.0.1",
# ]
# ///
"""optimise -- arcform operator `optimise@1`: solve an optimisation problem held in tables.

Everything dataset-specific arrives from the Protocol's `with:`: the tables that state the
problem and the columns that hold its parts. The script holds no source's columns.

    optimise.py --variables PATH --variable COL --sense minimise|maximise
                [--objective COL] [--lower COL] [--upper COL] [--type COL]
                [--constraints PATH --constraint COL --coefficients PATH --coefficient COL
                 [--constraint-lower COL] [--constraint-upper COL]]
                [--quadratic PATH --other-variable COL --coefficient COL]
                [--time-limit SECONDS] [--mip-gap FRACTION]
                --out PATH --summary PATH

It writes to `--out` a row for each variable with its `value`, and to `--summary` one row
with the solver's `status`, the objective and the size of the problem. An infeasible or
unbounded problem is an answer, not a failure: every `value` is NULL and `status` says why.

Exit 0 when the solver answered; exit 2 with one stderr line per refusal. The refusals
decided from the settings and the column types are importable with the standard library
alone, so they are tested without HiGHS: the packages load inside `run()`.

Why this runs in Python under uv: no vetted DuckDB extension solves these problems, and
the Rust binding to HiGHS takes no quadratic objective.
"""
from __future__ import annotations

import argparse
import math
import os
import sys
import tempfile

SENSES = ("maximise", "minimise")
TYPES = ("binary", "continuous", "integer")
VALUE = "value"
# HiGHS reads a coefficient this small or smaller as 0 (its `small_matrix_value`).
NEGLIGIBLE = 1e-9
# How many times the smallest quadratic square the largest may be.
WIDEST = 1e12


class Refusal(Exception):
    """The problem cannot be solved as stated; the message says why."""


def option_problems(o: argparse.Namespace) -> list[str]:
    """One message per setting that can be refused without reading a table."""
    problems = []
    given = {k: v for k, v in vars(o).items() if v is not None}
    for key in ("variable", "objective", "lower", "upper", "type", "constraint",
                "constraint_lower", "constraint_upper", "coefficient", "other_variable"):
        if given.get(key) == "":
            problems.append(f"{key} is empty")
    if o.variable.lower() == VALUE:
        # DuckDB reads `Value` and `value` as one name, so case does not tell them apart.
        problems.append(f"column {o.variable!r} has the name of a column the step writes; "
                        "rename it in a SQL step first")
    if o.constraints is not None:
        for key in ("constraint", "coefficients", "coefficient"):
            if key not in given:
                problems.append(f"constraints is set without {key}")
        if o.constraint_lower is None and o.constraint_upper is None:
            problems.append("constraints is set without constraint_lower or constraint_upper, "
                            "so it would limit nothing")
    else:
        for key in ("constraint", "constraint_lower", "constraint_upper", "coefficients"):
            if key in given:
                problems.append(f"{key} is set without constraints")
    if o.quadratic is not None:
        for key in ("other_variable", "coefficient"):
            if key not in given:
                problems.append(f"quadratic is set without {key}")
    elif o.other_variable is not None:
        problems.append("other_variable is set without quadratic")
    if o.constraints is None and o.quadratic is None and o.coefficient is not None:
        problems.append("coefficient is set without constraints or quadratic")
    for table, keys in (
        ("variables", ("variable", "objective", "lower", "upper", "type")),
        ("constraints", ("constraint", "constraint_lower", "constraint_upper")),
        ("coefficients", ("constraint", "variable", "coefficient")),
        ("quadratic", ("variable", "other_variable", "coefficient")),
    ):
        named: dict[str, str] = {}
        for key in keys:
            col = given.get(key)
            if table in given and col:
                if col in named:
                    problems.append(f"{named[col]} and {key} both name column {col!r} of {table}")
                named.setdefault(col, key)
    if o.time_limit is not None and o.time_limit < 1:
        problems.append(f"time_limit {o.time_limit} must be at least 1 second")
    if o.mip_gap is not None and not 0 <= o.mip_gap < 1:
        problems.append(f"mip_gap {o.mip_gap} must be a fraction from 0 to below 1")
    return problems


def _family(type_name: str) -> str:
    """What a column of this Arrow type can hold: `number`, or a name as `text` or `integer`."""
    if type_name.startswith(("string", "large_string", "string_view")):
        return "text"
    if type_name.startswith(("int", "uint")):
        return "integer"
    if type_name.startswith(("float", "double", "halffloat", "decimal")):
        return "number"
    return type_name


def table_problems(o: argparse.Namespace, tables: dict[str, dict[str, str]]) -> list[str]:
    """One message per column that is missing or of the wrong type. `tables` maps each
    table given to its columns, and each column to its Arrow type as text."""
    problems = []

    def column(table: str, key: str) -> str | None:
        col = getattr(o, key)
        if col is None:
            return None
        if col not in tables[table]:
            problems.append(f"the {table} table has no {key} column {col!r}")
            return None
        return _family(tables[table][col])

    def name(table: str, key: str, like: str | None) -> str | None:
        family = column(table, key)
        if family is None:
            return like
        if family not in ("text", "integer"):
            problems.append(f"{key} {getattr(o, key)!r} of the {table} table is {family}; cast it "
                            "to text or an integer in a SQL step first")
        elif like is not None and family != like:
            problems.append(f"{key} {getattr(o, key)!r} is {family} in the {table} table and "
                            f"{like} elsewhere")
        return like or family

    def number(table: str, key: str) -> None:
        family = column(table, key)
        # An all-NULL column has the type null: no bound for any row.
        if family not in (None, "integer", "number", "null"):
            problems.append(f"{key} {getattr(o, key)!r} of the {table} table is {family}; "
                            "it must be a number")

    variable = name("variables", "variable", None)
    for key in ("objective", "lower", "upper"):
        number("variables", key)
    if column("variables", "type") not in (None, "text"):
        problems.append(f"type {o.type!r} of the variables table must be text")
    if "constraints" in tables:
        constraint = name("constraints", "constraint", None)
        number("constraints", "constraint_lower")
        number("constraints", "constraint_upper")
        name("coefficients", "constraint", constraint)
        name("coefficients", "variable", variable)
        number("coefficients", "coefficient")
    if "quadratic" in tables:
        name("quadratic", "variable", variable)
        name("quadratic", "other_variable", variable)
        number("quadratic", "coefficient")
    return problems


def _bounds(lows, highs, ids, what: str) -> None:
    """Refuse a bound that no number can meet, which is a slip and not an infeasible problem."""
    for name, low, high in zip(ids, lows, highs):
        if low == math.inf or high == -math.inf:
            raise Refusal(f"{what} {name!r} has a lower bound of infinity or an upper bound of "
                          "minus infinity")


def _terms(first, second, coefficients, rows: dict, cols: dict, table: str, row_word: str):
    """A table of (row, column, coefficient) as sorted `(row, column, number)` places."""
    terms = {}
    for r, c, a in zip(first, second, coefficients):
        if r not in rows:
            raise Refusal(f"the {table} table names {row_word} {r!r}, which has no row of its own")
        if c not in cols:
            raise Refusal(f"the {table} table names variable {c!r}, which the variables table "
                          "does not hold")
        at = (rows[r], cols[c])
        if at in terms:
            raise Refusal(f"the {table} table has more than one row for {r!r} and {c!r}; "
                          "add them up in a SQL step first")
        if not math.isfinite(a):
            raise Refusal(f"the {table} table holds NaN or infinity for {r!r} and {c!r}")
        terms[at] = a
    return sorted((r, c, a) for (r, c), a in terms.items())


def _refuse_non_convex(np, hessian: dict, sense: str) -> None:
    """HiGHS solves a quadratic problem only when its curve is a bowl (minimised) or a dome
    (maximised), and does not promise to notice every one that is neither. This does."""
    sign = 1.0 if sense == "minimise" else -1.0
    wrong = Refusal(f"the quadratic terms are not {'convex' if sign > 0 else 'concave'}, which "
                    f"HiGHS needs to {sense} them")
    coupled = sorted({i for (r, c), a in hessian.items() if r != c and a for i in (r, c)})
    place = {i: at for at, i in enumerate(coupled)}
    dense = np.zeros((len(coupled), len(coupled)))
    for (r, c), a in hessian.items():
        if r in place and c in place:
            dense[place[r], place[c]] = dense[place[c], place[r]] = sign * a
        elif r == c and sign * a < 0:
            raise wrong
    if coupled:
        # Each variable is judged at its own size, as a correlation matrix does, so that
        # small ones are not lost beside large ones.
        squares = dense.diagonal()
        if (squares <= 0).any():
            raise wrong
        own = np.sqrt(squares)
        try:
            # A covariance matrix is often singular, and rounding may leave it a hair below 0.
            np.linalg.cholesky(dense / own / own[:, None] + 1e-9 * np.eye(len(coupled)))
        except np.linalg.LinAlgError:
            raise wrong from None


def run(o: argparse.Namespace) -> int:
    problems = option_problems(o)
    if problems:
        return _refuse(problems)

    import numpy as np
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.parquet as pq

    def read(what: str):
        path = getattr(o, what)
        try:
            # partitioning=None: a folder named `year=2024` must not add a column.
            table = pq.read_table(path, partitioning=None)
        except (OSError, pa.ArrowException) as e:
            raise Refusal(f"the {what} table {path} cannot be read as Parquet: {e}")
        # Text a writer stored as a dictionary is still text.
        for at, field in enumerate(table.schema):
            if pa.types.is_dictionary(field.type):
                table = table.set_column(at, field.name,
                                         table.column(at).cast(field.type.value_type))
        return table

    try:
        tables = {what: read(what)
                  for what in ("variables", "constraints", "coefficients", "quadratic")
                  if getattr(o, what) is not None}
        problems = table_problems(o, {what: {f.name: str(f.type) for f in table.schema}
                                      for what, table in tables.items()})
        if problems:
            return _refuse(problems)

        def values(what: str, key: str, *, null=None, absent=None) -> list:
            """A column as a list. A NULL is `null`, or refused when that is None."""
            table, col = tables[what], getattr(o, key)
            if col is None:
                return [absent] * table.num_rows
            column = table.column(col)
            if null is None and column.null_count:
                raise Refusal(f"{column.null_count} rows of the {what} table have a NULL {col!r}; "
                              "fill or filter them in a SQL step first")
            if _family(str(column.type)) in ("integer", "number", "null") and key not in (
                    "variable", "constraint", "other_variable"):
                column = pc.cast(column, pa.float64(), safe=False)
            held = [null if v is None else v for v in column.to_pylist()]
            for v in held:
                if v != v:
                    raise Refusal(f"{key} {col!r} of the {what} table holds NaN")
            return held

        def named(what: str, key: str) -> dict:
            """Each name's place once sorted, so the order of the rows cannot matter."""
            names = values(what, key)
            places = {n: at for at, n in enumerate(sorted(set(names)))}
            if len(places) != len(names):
                seen: set = set()
                twice = next(n for n in names if n in seen or seen.add(n))
                raise Refusal(f"the {what} table has more than one row for {twice!r}")
            return places

        def placed(places: dict, names: list, held: list) -> list:
            out = [None] * len(places)
            for n, v in zip(names, held):
                out[places[n]] = v
            return out

        variables = named("variables", "variable")
        if not variables:
            raise Refusal("the variables table has no rows")
        ids = list(variables)
        rows = values("variables", "variable")
        cost = placed(variables, rows, values("variables", "objective", absent=0.0))
        lower = placed(variables, rows, values("variables", "lower", null=-math.inf, absent=0.0))
        upper = placed(variables, rows, values("variables", "upper", null=math.inf, absent=math.inf))
        types = placed(variables, rows, values("variables", "type", absent="continuous"))
        for n, a in zip(ids, cost):
            if not math.isfinite(a):
                raise Refusal(f"variable {n!r} has an infinite objective")
        _bounds(lower, upper, ids, "variable")
        for at, (n, kind) in enumerate(zip(ids, types)):
            if kind not in TYPES:
                raise Refusal(f"variable {n!r} has type {kind!r}, which is not one of "
                              f"{', '.join(TYPES)}")
            if kind == "binary":
                lower[at], upper[at] = max(lower[at], 0.0), min(upper[at], 1.0)
        whole = np.array([kind != "continuous" for kind in types])

        constraints: dict = {}
        matrix: list = []
        row_lower: list = []
        row_upper: list = []
        if o.constraints is not None:
            constraints = named("constraints", "constraint")
            rows = values("constraints", "constraint")
            row_lower = placed(constraints, rows, values(
                "constraints", "constraint_lower", null=-math.inf, absent=-math.inf))
            row_upper = placed(constraints, rows, values(
                "constraints", "constraint_upper", null=math.inf, absent=math.inf))
            _bounds(row_lower, row_upper, list(constraints), "constraint")
            matrix = _terms(values("coefficients", "constraint"), values("coefficients", "variable"),
                            values("coefficients", "coefficient"), constraints, variables,
                            "coefficients", "constraint")
            for r, c, a in matrix:
                if 0 < abs(a) <= NEGLIGIBLE:
                    raise Refusal(f"the coefficient {a:g} of variable {ids[c]!r} in constraint "
                                  f"{list(constraints)[r]!r} is so small that HiGHS would read it "
                                  "as 0; state the variable or the constraint in other units")

        quadratic: list = []
        if o.quadratic is not None:
            quadratic = _terms(values("quadratic", "variable"), values("quadratic", "other_variable"),
                               values("quadratic", "coefficient"), variables, variables,
                               "quadratic", "variable")
        # HiGHS reads half of x'Hx, and only the lower triangle of H. A term a * x * y is
        # then an entry of a off the diagonal, and 2a on it.
        hessian: dict = {}
        for r, c, a in quadratic:
            at = (max(r, c), min(r, c))
            hessian[at] = hessian.get(at, 0.0) + (2 * a if r == c else a)
        hessian = {at: a for at, a in hessian.items() if a}
        if hessian and whole.any():
            raise Refusal("a quadratic objective needs every variable to be continuous: HiGHS does "
                          "not solve mixed-integer quadratic problems")
        _refuse_non_convex(np, hessian, o.sense)

        status, solution, gap, bound = _solve(np, o, cost, lower, upper, whole, row_lower,
                                              row_upper, matrix, hessian)
        objective = None
        if solution is not None:
            # The solver meets a whole number within a tolerance; adding 0.0 turns -0.0 to 0.0.
            solution = np.where(whole, np.round(solution), solution) + 0.0
            objective = math.fsum([a * x for a, x in zip(cost, solution)]
                                  + [a * solution[r] * solution[c] for r, c, a in quadratic]) + 0.0

        id_type = tables["variables"].schema.field(o.variable).type
        one = {
            "status": pa.array([status], pa.string()),
            "objective": pa.array([objective], pa.float64()),
            "sense": pa.array([o.sense], pa.string()),
            "problem": pa.array(["mixed_integer" if whole.any() else
                                 "quadratic" if hessian else "linear"], pa.string()),
            "variables": pa.array([len(variables)], pa.int64()),
            "constraints": pa.array([len(constraints)], pa.int64()),
            "mip_gap": pa.array([gap], pa.float64()),
            "best_bound": pa.array([bound], pa.float64()),
        }
        writes = [
            (o.out, pa.table({
                o.variable: pa.array(ids, id_type),
                VALUE: pa.array([None] * len(ids) if solution is None else solution, pa.float64()),
            })),
            (o.summary, pa.table(one)),
        ]
    except Refusal as e:
        return _refuse([str(e)])

    _write(pq, writes)
    print(f"optimise: {status}" + ("" if objective is None else f", objective {objective:g}"))
    return 0


def _solve(np, o, cost, lower, upper, whole, row_lower, row_upper, matrix, hessian):
    """`(status, solution, mip_gap, best_bound)`, the last three None where there is none."""
    import highspy

    def starts(places, n):
        counts = np.bincount(np.array(places, dtype=np.int64), minlength=n)
        return np.concatenate([[0], np.cumsum(counts)]).astype(np.int32)

    n = len(cost)
    # HiGHS stops within fixed tolerances of the best objective, so numbers much below 1,
    # such as a covariance matrix of daily returns, are lost in them. Doubling the whole
    # objective until they are not moves no solution. In a quadratic one it is the smallest
    # square that must stand clear, or the variables of the small ones are split wrongly.
    squares = [abs(a) for (r, c), a in hessian.items() if r == c]
    if squares and max(squares) > WIDEST * min(squares):
        raise Refusal(f"the quadratic terms of a variable with itself run from {min(squares) / 2:g} "
                      f"to {max(squares) / 2:g}, too far apart to solve closely; state the "
                      "variables in other units")
    size = min(squares) if squares else max(map(abs, cost), default=0.0)
    scale = 2.0 ** -min(0, math.frexp(size)[1]) if size else 1.0
    cost = [a * scale for a in cost]
    hessian = {at: a * scale for at, a in hessian.items()}

    def solver(cost):
        h = highspy.Highs()
        # One thread and a fixed seed, so the same problem takes the same path every run.
        for option, value in (("output_flag", False), ("threads", 1), ("parallel", "off"),
                              ("random_seed", 0), ("time_limit", o.time_limit), ("mip_rel_gap", o.mip_gap)):
            # HiGHS takes a time limit as a float only.
            value = float(value) if option == "time_limit" and value is not None else value
            if value is not None and h.setOptionValue(option, value) != highspy.HighsStatus.kOk:
                raise Refusal(f"HiGHS refused {option} {value}")
        lp = highspy.HighsLp()
        lp.num_col_, lp.num_row_ = n, len(row_lower)
        lp.col_cost_ = np.array(cost, dtype=np.float64)
        lp.col_lower_ = np.array(lower, dtype=np.float64)
        lp.col_upper_ = np.array(upper, dtype=np.float64)
        lp.row_lower_ = np.array(row_lower, dtype=np.float64)
        lp.row_upper_ = np.array(row_upper, dtype=np.float64)
        lp.a_matrix_.format_ = highspy.MatrixFormat.kRowwise
        lp.a_matrix_.start_ = starts([r for r, _, _ in matrix], len(row_lower))
        lp.a_matrix_.index_ = np.array([c for _, c, _ in matrix], dtype=np.int32)
        lp.a_matrix_.value_ = np.array([a for _, _, a in matrix], dtype=np.float64)
        lp.sense_ = (highspy.ObjSense.kMaximize if o.sense == "maximise"
                     else highspy.ObjSense.kMinimize)
        if whole.any():
            lp.integrality_ = [highspy.HighsVarType.kInteger if w else
                               highspy.HighsVarType.kContinuous for w in whole]
        if h.passModel(lp) == highspy.HighsStatus.kError:
            raise Refusal("HiGHS refused the problem; look for a coefficient of 1e15 or more, or "
                          "an objective of 1e20 or more")
        return h

    h = solver(cost)
    if hessian:
        q = highspy.HighsHessian()
        q.dim_ = n
        q.format_ = highspy.HessianFormat.kTriangular
        entries = sorted((c, r, a) for (r, c), a in hessian.items())
        q.start_ = starts([c for c, _, _ in entries], n)
        q.index_ = np.array([r for _, r, _ in entries], dtype=np.int32)
        q.value_ = np.array([a for _, _, a in entries], dtype=np.float64)
        if h.passHessian(q) == highspy.HighsStatus.kError:
            raise Refusal("HiGHS refused the quadratic terms")
    h.run()
    Status = highspy.HighsModelStatus
    said = h.getModelStatus()
    if said == Status.kUnboundedOrInfeasible:
        # Presolve can stop knowing only that there is no best answer. With nothing to
        # optimise the problem is feasible or it is not, which tells the two apart.
        feasible = solver([0.0] * n)
        feasible.run()
        said = {Status.kOptimal: Status.kUnbounded}.get(feasible.getModelStatus(),
                                                        feasible.getModelStatus())
    names = {Status.kOptimal: "optimal", Status.kInfeasible: "infeasible",
             Status.kUnbounded: "unbounded", Status.kTimeLimit: "time_limit"}
    if said not in names:
        raise Refusal(f"HiGHS could not solve the problem: {h.modelStatusToString(said)}")
    status = names[said]
    info = h.getInfo()
    found = status == "optimal" or (
        status == "time_limit"
        and info.primal_solution_status == highspy.SolutionStatus.kSolutionStatusFeasible)
    solution = np.array(h.getSolution().col_value, dtype=np.float64) if found else None
    if not whole.any() or status not in ("optimal", "time_limit"):
        return status, solution, None, None

    def finite(x):
        return float(x) + 0.0 if math.isfinite(x) else None

    return status, solution, finite(info.mip_gap) if found else None, finite(info.mip_dual_bound / scale)


def _write(pq, writes: list[tuple]) -> None:
    """Write every table beside its path, then rename them all into place, so a failed
    write leaves the old files."""
    staged = []
    try:
        for path, table in writes:
            fd, temp = tempfile.mkstemp(prefix=".optimise-", suffix=".parquet",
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
        print(f"optimise: {line}", file=sys.stderr)
    return 2


def parse(argv=None) -> argparse.Namespace:
    p = argparse.ArgumentParser(prog="optimise.py")
    p.add_argument("--variables", required=True)
    p.add_argument("--variable", required=True)
    p.add_argument("--sense", choices=SENSES, required=True)
    p.add_argument("--objective")
    p.add_argument("--lower")
    p.add_argument("--upper")
    p.add_argument("--type")
    p.add_argument("--constraints")
    p.add_argument("--constraint")
    p.add_argument("--constraint-lower")
    p.add_argument("--constraint-upper")
    p.add_argument("--coefficients")
    p.add_argument("--coefficient")
    p.add_argument("--quadratic")
    p.add_argument("--other-variable")
    p.add_argument("--time-limit", type=int)
    p.add_argument("--mip-gap", type=float)
    p.add_argument("--out", required=True)
    p.add_argument("--summary", required=True)
    args = p.parse_args(argv)
    # Each option is handed on as it was given: none takes a default here or later.
    return argparse.Namespace(
        variables=args.variables, variable=args.variable, sense=args.sense,
        objective=args.objective, lower=args.lower, upper=args.upper, type=args.type,
        constraints=args.constraints, constraint=args.constraint,
        constraint_lower=args.constraint_lower, constraint_upper=args.constraint_upper,
        coefficients=args.coefficients, coefficient=args.coefficient,
        quadratic=args.quadratic, other_variable=args.other_variable,
        time_limit=args.time_limit, mip_gap=args.mip_gap, out=args.out, summary=args.summary)


if __name__ == "__main__":
    sys.exit(run(parse()))
