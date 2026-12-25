#!/usr/bin/env python3
"""基准流水线回归：真实脚本、报告文件及工作流中的基线轮转命令。"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]


def report(latency=10, throughput=100, date="2026-12-01"):
    return {
        "title": "测试报告", "os": "linux", "arch": "x86_64",
        "rustc": "rustc test", "date": date,
        "metrics": [
            {"metric": "latency", "value": latency, "unit": "µs"},
            {"metric": "throughput", "value": throughput, "unit": "msg/s"},
            {"metric": "plan", "value": "8 批量 + 0 逐点", "unit": "请求/周期"},
        ],
    }


class BenchPipelineTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)

    def write_report(self, name, data):
        path = self.root / name
        path.write_text(json.dumps(data), encoding="utf-8")
        return path

    def run_script(self, name, *args, env=None):
        return subprocess.run(
            [sys.executable, str(ROOT / "scripts" / name), *map(str, args)],
            capture_output=True, text=True, env=env, check=False,
        )

    def test_three_runs_median_preserves_text_and_latest_metadata(self):
        paths = [self.write_report(f"run{i}.json", report(v, t, str(i)))
                 for i, (v, t) in enumerate([(10, 300), (30, 100), (20, 200)], 1)]
        result = self.run_script("bench_median.py", *paths)
        self.assertEqual(result.returncode, 0, result.stderr)
        merged = json.loads(result.stdout)
        values = {m["metric"]: m["value"] for m in merged["metrics"]}
        self.assertEqual(values, {"latency": 20, "throughput": 200,
                                  "plan": "8 批量 + 0 逐点"})
        self.assertEqual(merged["date"], "3")

    def test_missing_run_has_path_diagnostic_and_no_baseline(self):
        good = self.write_report("run1.json", report())
        missing = self.root / "run2.json"
        result = self.run_script("bench_median.py", good, missing)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(str(missing), result.stderr)
        self.assertIn("ERROR", result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_invalid_reports_fail_without_emitting_baseline(self):
        for invalid in ["not json", "{}", '{"metrics": []}',
                        '{"metrics": [{"metric": "x", "value": null, "unit": "ms"}]}',
                        '{"metrics": [{"metric": "x", "value": NaN, "unit": "ms"}]}',
                        '{"metrics": [{"metric": "x", "value": true, "unit": "ms"}]}',
                        '{"metrics": [{"metric": "x", "value": 1}]}',
                        '{"metrics": [null]}',
                        json.dumps({"metrics": [report()["metrics"][0]] * 2})]:
            with self.subTest(invalid=invalid):
                path = self.root / "invalid.json"
                path.write_text(invalid, encoding="utf-8")
                result = self.run_script("bench_median.py", path)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(str(path), result.stderr)
                self.assertIn("ERROR", result.stderr)
                self.assertNotIn("Traceback", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_compare_directions_and_github_outputs(self):
        base = self.write_report("base.json", report())
        for latency, throughput, alert in [(10, 100, "false"), (20, 100, "true"),
                                            (10, 40, "true"), (5, 200, "false")]:
            with self.subTest(latency=latency, throughput=throughput):
                current = self.write_report("cur.json", report(latency, throughput))
                output = self.root / "github-output"
                output.write_text("", encoding="utf-8")
                result = self.run_script("bench_compare.py", base, current,
                                         env={**os.environ, "GITHUB_OUTPUT": str(output)})
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f"alert={alert}\n", output.read_text(encoding="utf-8"))
                self.assertIn("plan", result.stdout)

    def test_workflow_always_compares_with_last_completed_baseline(self):
        workflow = (ROOT / ".github/workflows/bench-nightly.yml").read_text(encoding="utf-8")
        step = workflow.split("- name: Shift current baseline to previous\n", 1)[1]
        command = textwrap.dedent(step.split("run: |\n", 1)[1].split("\n      - ", 1)[0])
        latest = self.root / "docs/bench/latest.json"
        previous = self.root / "prev/latest.json"
        # 首次运行无历史文件，不能伪造 previous。
        result = subprocess.run(["bash", "-e", "-c", command], cwd=self.root,
                                capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(previous.exists())
        latest.parent.mkdir(parents=True)
        # 连续多轮恢复最新基线；已有 prev 时也必须向前轮转。
        for date in ["first", "second", "third"]:
            latest.write_text(json.dumps(report(date=date)), encoding="utf-8")
            result = subprocess.run(["bash", "-e", "-c", command], cwd=self.root,
                                    capture_output=True, text=True, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(previous.read_text())["date"], date)

    def test_workflow_alert_issue_does_not_depend_on_missing_label(self):
        workflow = (ROOT / ".github/workflows/bench-nightly.yml").read_text(encoding="utf-8")
        step = workflow.split("- name: Open alert issue on regression\n", 1)[1]
        command = textwrap.dedent(step.split("run: |\n", 1)[1].split("\n      - ", 1)[0])
        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        calls = self.root / "gh-calls"
        gh = bin_dir / "gh"
        gh.write_text(textwrap.dedent(f"""\
            #!/usr/bin/env bash
            echo "$*" >> {calls}
            if [ "$1 $2" = "issue list" ]; then
              exit 0
            fi
            if [ "$1 $2" = "issue create" ]; then
              for arg in "$@"; do
                if [ "$arg" = "--label" ]; then
                  echo "could not add label: not found" >&2
                  exit 1
                fi
              done
            fi
            exit 0
        """), encoding="utf-8")
        gh.chmod(0o755)
        env = {
            **os.environ,
            "PATH": f"{bin_dir}:{os.environ['PATH']}",
            "GH_TOKEN": "test",
            "SUMMARY": "bus throughput regressed",
            "RUN_URL": "https://example.test/runs/1",
        }
        result = subprocess.run(["bash", "-euo", "pipefail", "-c", command], cwd=self.root,
                                capture_output=True, text=True, env=env, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("issue create", calls.read_text(encoding="utf-8"))
        self.assertIn("bus throughput regressed", calls.read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
