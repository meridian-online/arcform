"""hmmlearn_states.py's refusals, with the standard library alone: `python3 operators/hmmlearn/test_hmmlearnlearn_states.py`."""
from __future__ import annotations

import contextlib
import io
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import hmmlearn_states as h


class Options(unittest.TestCase):
    def problems(self, **over) -> str:
        given = dict(sequence="run", order_by="step", values=["x", "y"], states=2,
                     emissions="gaussian", covariance=None, restarts=1, iterations=1, seed=0)
        return "\n".join(h.option_problems(**{**given, **over}))

    def test_a_sound_step_has_no_problems(self):
        self.assertEqual(self.problems(), "")
        self.assertEqual(self.problems(sequence=None, covariance="full", seed=2**32 - 1), "")
        self.assertEqual(self.problems(emissions="categorical", values=["x"]), "")

    def test_each_refusal(self):
        for over, says in (
            ({"values": []}, "values names no column"),
            ({"values": ["x", ""]}, "values is empty"),
            ({"sequence": ""}, "sequence is empty"),
            ({"order_by": ""}, "order_by is empty"),
            ({"values": ["x", "x"]}, "'x' is named more than once"),
            ({"values": ["step"]}, "'step' is named more than once"),
            ({"sequence": "Rows"}, "'Rows' has the name"),
            ({"sequence": "log_likelihood"}, "'log_likelihood' has the name"),
            ({"emissions": "categorical"}, "take one column in values, not 2"),
            ({"emissions": "poisson", "covariance": "full"}, "poisson emissions have none"),
            ({"states": 0}, "states 0"),
            ({"restarts": 0}, "restarts 0"),
            ({"iterations": 0}, "iterations 0"),
            ({"seed": 2**32}, "seed 4294967296"),
            ({"seed": -1}, "seed -1"),
        ):
            self.assertIn(says, self.problems(**over), over)

    def test_main_exits_2_before_any_package_loads(self):
        said = io.StringIO()
        with contextlib.redirect_stderr(said):
            code = h.main(["--input", "absent", "--order-by", "t", "--value", "x",
                           "--states", "0", "--out", "o"])
        self.assertEqual(code, 2)
        self.assertEqual(said.getvalue(), "hmmlearn: states 0 must be at least 1\n")

    def test_a_fit_that_ran_out_of_iterations_has_not_settled(self):
        self.assertFalse(h.settled([-10.0]))
        self.assertFalse(h.settled([-10.0, -9.0]))
        self.assertTrue(h.settled([-10.0, -9.0, -9.0 + h.TOLERANCE / 2]))


class Tables(unittest.TestCase):
    GOOD = {"run": "string", "step": "int64", "x": "double", "word": "string"}

    def problems(self, columns=None, sequence="run", order_by="step", values=("x",),
                 emissions="gaussian") -> str:
        return "\n".join(h.table_problems(columns or self.GOOD, sequence, order_by,
                                          list(values), emissions))

    def test_sound_tables_have_no_problems(self):
        self.assertEqual(self.problems(), "")
        self.assertEqual(self.problems(sequence=None), "")
        self.assertEqual(self.problems(values=["word"], emissions="categorical"), "")
        self.assertEqual(self.problems({**self.GOOD, "step": "timestamp[us, tz=UTC]"}), "")

    def test_each_refusal(self):
        self.assertIn("no sequence column 'who'", self.problems(sequence="who"))
        self.assertIn("no order_by column 'at'", self.problems(order_by="at"))
        self.assertIn("no values column 'z'", self.problems(values=["z"]))
        self.assertIn("'run' is double", self.problems({**self.GOOD, "run": "double"}))
        self.assertIn("'word' is string; it must be a number", self.problems(order_by="word"))
        self.assertIn("gaussian emissions need a number", self.problems(values=["word"]))
        self.assertIn("need text, an integer", self.problems(emissions="categorical"))
        self.assertIn("already has a column 'State'",
                      self.problems({**self.GOOD, "State": "int64"}))


if __name__ == "__main__":
    unittest.main()
