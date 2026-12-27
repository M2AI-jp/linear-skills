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
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", EXPERIMENT / "target")).resolve()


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

# Python の関数を直接モックする検査には、同じ箇所で障害を起こす Rust 単体テストを使う。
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


def python_only():
    raise unittest.SkipTest("linear-api は Python 版のみ。--python で検査する")


class RustUnit(unittest.FunctionTestCase):
    """Python 版のテストに対応する Rust 単体テスト。"""


class RegressionResult(unittest.TextTestResult):
    rust_units = 0

    def wasSuccessful(self):
        return super().wasSuccessful() and self.testsRun > len(self.skipped)

    def startTest(self, test):
        super().startTest(test)
        if isinstance(test, RustUnit):
            self.rust_units += 1


def rust_cases(suite):
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            yield from rust_cases(test)
        elif test.id().startswith("tests.test_linear_api"):
            yield unittest.FunctionTestCase(python_only, description=test.id())
        elif test.id() in RUST_UNITS:
            unit = RUST_UNITS[test.id()]

            def run_unit(name=unit):
                result = subprocess.run(
                    ["cargo", "test", "--offline", "--locked", "--release", "--bin", "harness", "--",
                     "--exact", name, "--format", "pretty"],
                    cwd=EXPERIMENT, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
                if result.returncode or f"test {name} ... ok" not in result.stdout:
                    raise AssertionError(f"{name} が通りませんでした（終了コード {result.returncode}）")

            yield RustUnit(run_unit, description=f"{test.id()} → {unit}")
        else:
            yield test


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python", action="store_true", help="Python 版を全件検査")
    parser.add_argument("names", nargs="*", help="特定のテストだけ実行（例 tests.test_entry）")
    args = parser.parse_args()
    binary = ROOT / SKILL / "harness" if args.python else TARGET / "release/harness"
    if not binary.is_file():
        parser.error(f"{binary} がありません。先に cargo build --release を実行してください")

    keep = {"PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ",
            "CARGO_HOME", "CARGO_TARGET_DIR", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"}
    for name in set(os.environ) - keep:
        del os.environ[name]
    os.environ.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1", CARGO_NET_OFFLINE="true")
    with tempfile.TemporaryDirectory(prefix="harness-regression-") as folder:
        root = Path(folder)
        tests = root / "tests"
        shutil.copytree(ROOT / "tests", tests, ignore=shutil.ignore_patterns("__pycache__"))
        # 同名のインストール済みパッケージを拾わない。
        (tests / "__init__.py").touch()
        sys.path.insert(0, str(root))
        shutil.copy2(ROOT / "README.md", root)
        shutil.copy2(ROOT / "linear_api.py", root)
        shutil.copy2(ROOT / "linear-api", root, follow_symlinks=False)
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
        selected = suite.countTestCases()
        result = unittest.TextTestRunner(verbosity=2, resultclass=RegressionResult).run(suite)
        skipped = len(result.skipped)
        executed = result.testsRun - skipped
        print(f"対象 {selected} 件、実行 {executed} 件（うち Rust 単体テストで代替 {result.rust_units} 件）、"
              f"スキップ {skipped} 件、失敗 {len(result.failures)} 件、エラー {len(result.errors)} 件")
        if not args.python and not args.names and result.rust_units != len(RUST_UNITS):
            print("対応する Rust 単体テストをすべて実行できなかった", file=sys.stderr)
            return 1
        return 0 if result.wasSuccessful() and result.testsRun == selected else 1


if __name__ == "__main__":
    raise SystemExit(main())
