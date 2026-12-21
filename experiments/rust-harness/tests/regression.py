"""既存のテストを一時コピー上で実行する。既定は Rust、--python は比較元。"""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

EXPERIMENT = Path(__file__).resolve().parents[1]
ROOT = EXPERIMENT.parents[1]
SKILL = Path("skills/linear-workflow")


def adapt_fixture(path, old, new):
    """テスト本体の更新で接続箇所が変わったら、黙って飛ばさず止める。"""
    source = path.read_text(encoding="utf-8")
    if source.count(old) != 1:
        raise RuntimeError(f"{path.name} の実行方法を再確認してください")
    path.write_text(source.replace(old, new), encoding="utf-8")


def adapt_rust(tests):
    # 実行ビットが消えたコピーだけは、外にある同じバイナリから検査する。
    adapt_fixture(tests / "test_small.py", "[sys.executable, self.harness, *args]",
                  "[self.harness if os.access(self.harness, os.X_OK) else base.HARNESS, *args]")
    # GateBaseTest は書き込み可能な一時 Git のクローン先に障害を仕込む。
    adapt_fixture(tests / "test_audit.py", "load_harness().Repo(self.w.repo).store",
                  'self.w.repo, ".git", "harness"')

# Python の関数を直接モックする5件は、同じ境界で障害を注入する Rust 単体テストを実行する。
RUST_UNITS = {
    "tests.test_gone.GoneTest.test_a_timeout_is_still_reported_when_the_group_cannot_be_signalled":
        "process::tests::timeout_survives_permission_denied_and_already_gone",
    "tests.test_gone.GoneTest.test_the_acceptance_is_red_and_the_others_still_run":
        "process::tests::denied_signal_keeps_running_the_remaining_acceptances",
    "tests.test_gone.UnstoppableOldRunTest.test_it_waits_instead_of_crashing":
        "acceptance::tests::denied_cancellation_does_not_start_a_second_generation",
    "tests.test_audit.RunnerFailureTest.test_timeout_exception_and_missing_result_block_once_and_are_retried":
        "acceptance::tests::transient_worker_failures_block_and_allow_retry",
    "tests.test_named.NamedTest.test_the_key_goes_to_linear_and_nowhere_else":
        "linear::tests::direct_request_uses_only_linear_without_redirects",
}


def rust_cases(suite):
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            yield from rust_cases(test)
        elif test.id() in RUST_UNITS:
            unit = RUST_UNITS[test.id()]

            def run_unit(name=unit):
                result = subprocess.run(
                    ["cargo", "test", "--locked", "--release", "--bin", "harness", "--",
                     "--exact", name, "--format", "pretty"],
                    cwd=EXPERIMENT, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
                if result.returncode or f"test {name} ... ok" not in result.stdout:
                    raise AssertionError(f"{name} が通りませんでした\n{result.stdout}")

            yield unittest.FunctionTestCase(run_unit, description=f"{test.id()} → {unit}")
        else:
            yield test


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python", action="store_true", help="Python 版を全件検査")
    parser.add_argument("names", nargs="*", help="特定のテストだけ実行（例 tests.test_entry）")
    args = parser.parse_args()
    binary = ROOT / SKILL / "harness" if args.python else EXPERIMENT / "target/release/harness"
    if not binary.is_file():
        parser.error(f"{binary} がありません。先に cargo build --release を実行してください")

    for name in ("LINEAR_API_KEY", "HARNESS_ROOT"):
        os.environ.pop(name, None)
    with tempfile.TemporaryDirectory(prefix="harness-regression-") as folder:
        root = Path(folder)
        tests = root / "tests"
        shutil.copytree(ROOT / "tests", tests, ignore=shutil.ignore_patterns("__pycache__"))
        # 同名のインストール済みパッケージを拾わない。
        (tests / "__init__.py").touch()
        sys.path.insert(0, str(root))
        shutil.copy2(ROOT / "README.md", root)
        (root / SKILL).mkdir(parents=True)
        shutil.copy2(ROOT / SKILL / "SKILL.md", root / SKILL)
        shutil.copy2(binary, root / SKILL / "harness")
        if not args.python:
            adapt_rust(tests)
        loader = unittest.TestLoader()
        suite = (loader.loadTestsFromNames(args.names) if args.names
                 else loader.discover(str(tests), top_level_dir=str(root)))
        if not args.python:
            suite = unittest.TestSuite(rust_cases(suite))
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() and result.testsRun else 1


if __name__ == "__main__":
    raise SystemExit(main())
