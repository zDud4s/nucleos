"""CARGO_BUILD_JOBS must not be learned only from runs the cap itself limited."""

import importlib.util
import os
import time
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).resolve().parents[1]


def _load(name: str, file: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / file)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


heavy = _load("heavy_jobs_under_test", "heavy.py")
hc = _load("heavy_cost_jobs_under_test", "heavy_cost.py")

CARGO = ["cargo", "nextest", "run", "--workspace"]
CLS = "cargo|nextest|ws|a|c"


class CargoJobs(unittest.TestCase):
    def jobs(self, pred, cargo_held, logical=32):
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("NUCLEOS_HEAVY_CARGO_JOBS", None)
            return heavy.apply_cargo_jobs({}, CARGO, pred, logical, cargo_held=cargo_held)

    def test_history_of_capped_runs_does_not_drive_jobs_to_the_floor(self) -> None:
        ts = time.strftime("%Y-%m-%dT%H:%M:%S%z")
        rows = [{"ts": ts, "cls": CLS, "run_s": 900.0, "cores_p90": 1.4,
                 "peak_mem_mb": 4000.0, "cargo_jobs": 4} for _ in range(20)]
        pred, _mem = hc.predict(hc.build_costs(rows), CLS)
        self.assertEqual(pred, 1.4)
        self.assertEqual(self.jobs(pred, 1), 32)

    def test_free_machine_gets_more_than_the_floor(self) -> None:
        self.assertEqual(self.jobs(1.4, 0), 32)  # nobody counted: the whole machine
        self.assertEqual(self.jobs(1.4, 2), 16)
        self.assertEqual(self.jobs(1.4, 5), 6)

    def test_floor_and_prediction_still_apply_when_the_share_is_small(self) -> None:
        self.assertEqual(self.jobs(1.4, 16), 4)
        self.assertEqual(self.jobs(9.2, 16), 10)
        self.assertEqual(self.jobs(1.4, 1, logical=2), 2)


if __name__ == "__main__":
    unittest.main()
