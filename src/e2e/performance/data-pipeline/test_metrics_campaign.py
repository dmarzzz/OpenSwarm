"""Condition and real operator command selection; mocks are not Linux proof."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch


def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


c = load("metrics_campaign")
m = load("metrics_pilot_remote")


class Conditions(unittest.TestCase):
    def test_conditions_are_distinct_experiments(self):
        self.assertEqual(c.conditions({}, "off"), (True, False))
        self.assertEqual(c.conditions({}, "on"), (True, True))
        self.assertEqual(c.conditions({"experiment": c.CONFIRMATION}, "off"), (False, False))
        self.assertEqual(c.conditions({"experiment": c.CONFIRMATION}, "on"), (True, False))
        with self.assertRaisesRegex(ValueError, "unknown metrics experiment"):
            c.conditions({"experiment": "typo"}, "on")
        with self.assertRaisesRegex(ValueError, "unknown metrics condition"):
            c.conditions({}, "typo")

    def test_confirmation_is_fixed_and_balanced(self):
        rows = c.allocation({"experiment": c.CONFIRMATION})
        self.assertEqual(len(rows), 48)
        self.assertEqual(len({r["run"] for r in rows}), 48)
        for pair in range(24):
            self.assertEqual(
                [r["mode"] for r in rows[2 * pair : 2 * pair + 2]],
                ["off", "on"] if pair % 2 == 0 else ["on", "off"],
            )

    def test_actual_arm_selects_stack_and_observer_without_host_wrappers(self):
        for mode in ("off", "on"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary).resolve()
                stage = root / "campaign"
                stage.mkdir()
                (stage / "history.json").write_text("[]")
                (stage / "campaign.json").write_text("{}")
                drop = root / "etc/systemd/system/openswarm-exporter.service.d"
                drop.parent.mkdir(parents=True)
                row = {"mode": mode, "run": "metricsconfirm-p1-" + mode}
                run = root / "var/lib/openswarm" / row["run"]
                run.mkdir(parents=True)
                config = {
                    "experiment": c.CONFIRMATION,
                    "expires_at": 10**12,
                    "history_sha256": m.digest(stage / "history.json"),
                    "files": {"/opt/openswarm-metrics/exporter.py": "source"},
                    "boot_id": "boot",
                }
                calls = []
                running = False

                def command(argv):
                    nonlocal running
                    calls.append(argv)
                    if argv[:2] == ["systemctl", "start"]:
                        running = True

                def status(_):
                    return {
                        "ActiveState": "active" if running else "inactive",
                        "MainPID": "123" if running else "0",
                        "MemoryMax": str(192 << 20),
                        "TasksMax": "64",
                    }

                def path(value):
                    p = Path(value)
                    if str(p).startswith(("/var/lib/openswarm", "/etc/systemd/")):
                        return root / str(p).lstrip("/")
                    return p

                socket = Mock()
                socket.__enter__ = Mock(return_value=socket)
                socket.__exit__ = Mock(return_value=False)
                socket.connect_ex.return_value = 0 if mode == "on" else 111
                with (
                    patch.object(m, "ROOT", stage),
                    patch.object(m, "Path", side_effect=path),
                    patch.object(m, "command", side_effect=command),
                    patch.object(m, "status", side_effect=status),
                    patch.object(m, "sender_processes", return_value=[]),
                    patch.object(m, "wait_for", return_value=True),
                    patch.object(m.socket, "socket", return_value=socket),
                ):
                    armed = m.arm(config, row, stage / row["run"])
                self.assertIs(armed["metrics_enabled"], mode == "on")
                self.assertFalse(armed["host_diagnostics"])
                self.assertIsNone(armed["sender_config_sha256"])
                self.assertEqual(running, mode == "on")
                launched = [v for v in calls if v[0] == "systemd-run"]
                self.assertEqual(len(launched), 1)
                self.assertEqual(launched[0][-1], mode)
                self.assertIn(
                    "/usr/bin/python3 -I /opt/openswarm-metrics/exporter.py",
                    (drop / "pilot.conf").read_text(),
                )
                self.assertNotIn("metrics_trace.py", (drop / "pilot.conf").read_text())
                self.assertEqual(json.loads((stage / row["run"] / "armed.json").read_text()), armed)


if __name__ == "__main__":
    unittest.main()
