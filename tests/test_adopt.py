"""MAT-1933: 導入先で統合の門が効く条件と、受入だけの commit の書き方を言う。

harness setup が作るのは、検査を走らせる workflow だけ。GitHub でその検査を main の必須チェックにしなければ、
緑だった受入を赤にする変更も、赤いままマージできる。作るときに、人がやる操作として言う。
"""
import os
import shutil
import subprocess
import textwrap
import unittest

import tests.test_harness as base

SKILL = os.path.dirname(base.HARNESS)
REQUIRED = "必須チェック"
OLD_FLOW = """name: accept
on:
  pull_request:
  push:
    branches: [main]
permissions:
  contents: read
jobs:
  gate:
    runs-on: ubuntu-latest
    timeout-minutes: 20
    steps:
      - uses: actions/checkout@v7
        with:
          fetch-depth: 0
          persist-credentials: false
      - run: .agents/skills/linear-workflow/harness gate "${{ github.event.pull_request.base.sha || github.event.before }}"
"""


def required_check_message(test, text):
    """単語だけでは、人がどの操作をするのか分からない。"""
    test.assertRegex(text, r"(?s)main.{0,100}必須チェック")
    test.assertIn("gate", text)
    test.assertRegex(text, r"(?s)必須チェック.{0,200}マージでき")


class AdoptTest(unittest.TestCase):
    """スキルを置いた、GitHub に remote のあるリポジトリ（ネットワークは使わない）。"""

    def setUp(self):
        w = self.w = base.World()
        self.addCleanup(w.close)
        shutil.copytree(SKILL, os.path.join(w.repo, ".agents", "skills", "linear-workflow"))
        w.git("remote", "add", "origin", "https://github.com/example/demo.git")
        self.harness = os.path.join(w.repo, ".agents", "skills", "linear-workflow", "harness")
        self.flow = os.path.join(w.repo, ".github", "workflows", "accept.yml")

    def inside(self, *args):
        """導入先に置いた harness を走らせる。"""
        p = subprocess.run([self.harness, *args], cwd=self.w.repo, capture_output=True, text=True,
                           env=base.ENV, stdin=subprocess.DEVNULL, timeout=120)
        return p.returncode, p.stdout.strip()

    def test_setup_writes_the_gate_and_says_it_must_be_a_required_check(self):
        rc, out = self.inside("setup")
        self.assertEqual(rc, 0, out)
        with open(self.flow, encoding="utf-8") as f:
            self.assertRegex(f.read(), r"harness\W+gate")
        required_check_message(self, out)

    def test_generated_gate_still_runs_when_the_installed_harness_claims_success(self):
        self.inside("setup")
        self.assert_gate_rejects_replacement()

    def test_setup_upgrades_the_old_generated_gate(self):
        self.w.write(".github/workflows/accept.yml", OLD_FLOW)
        rc, out = self.inside("setup")
        self.assertEqual(rc, 0, out)
        self.assert_gate_rejects_replacement()

    def test_setup_preserves_a_customized_gate(self):
        custom = OLD_FLOW.replace("timeout-minutes: 20", "timeout-minutes: 45")
        self.w.write(".github/workflows/accept.yml", custom)
        self.inside("setup")
        with open(self.flow, encoding="utf-8") as f:
            self.assertEqual(f.read(), custom)

    def assert_gate_rejects_replacement(self):
        w = self.w
        rel = os.path.relpath(self.harness, w.repo)
        with open(os.path.join(w.repo, "AGENTS.md"), encoding="utf-8") as f:
            entry = f.read().replace(base.HARNESS, rel)
        w.write("AGENTS.md", entry)
        w.write("accept/DEMO-1_check", "#!/bin/sh\ngrep -q v1 app/main.txt\n", True)
        before = w.commit("受入と門を置く")
        w.git("checkout", "-q", "-b", "work")
        w.write("app/main.txt", "v2\n")
        w.write(rel, "#!/bin/sh\necho 緑 DEMO-1\nexit 0\n", True)
        w.commit("実装と、受入も門も実行するファイルを一緒に変更")
        with open(self.flow, encoding="utf-8") as f:
            script = textwrap.dedent(f.read().split("- run: ", 1)[1].lstrip("|\n"))
        script = script.replace("${{ github.event.pull_request.base.sha || github.event.before }}", before)
        result = subprocess.run(["bash", "-e", "-c", script], cwd=w.repo, capture_output=True, text=True,
                                env={**base.ENV, "RUNNER_TEMP": w.dir})
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("DEMO-1", result.stdout)

    def test_it_is_said_again_while_the_gate_is_there(self):
        self.inside("setup")
        rc, out = self.inside("setup")                           # workflow はもうある。必須チェックにしたかは、機構からは見えない
        self.assertEqual(rc, 0, out)
        required_check_message(self, out)

    def test_setup_does_not_say_so_where_there_is_no_github(self):
        self.w.git("remote", "remove", "origin")
        rc, out = self.inside("setup")
        self.assertEqual(rc, 0, out)
        self.assertNotIn(REQUIRED, out)
        self.assertFalse(os.path.exists(self.flow))

    def test_the_build_check_names_a_missing_gate(self):
        _, issues = base.HarnessTest.standard(self)
        base.HarnessTest.just_built(self, issues)
        self.w.run("setup")                                      # リポジトリの外にある harness は、CI を作らない
        self.w.commit("フックだけを登録する")
        rc, out = self.w.run("check", "--wellformed")
        self.assertEqual(rc, 1)
        self.assertIn("CIに harness gate が無い", out)
        self.inside("setup")
        self.w.commit("CIの門を足す")
        rc, out = self.w.run("check", "--wellformed")
        self.assertEqual(rc, 0, out)


class AdoptionTextTest(unittest.TestCase):
    def test_the_installation_and_skill_explain_the_required_check(self):
        root = os.path.dirname(os.path.dirname(base.HARNESS))
        root = os.path.dirname(root)
        for path in (os.path.join(root, "README.md"), os.path.join(SKILL, "SKILL.md")):
            with self.subTest(path=path), open(path, encoding="utf-8") as f:
                required_check_message(self, f.read())

    def test_the_skill_excludes_issue_ids_from_acceptance_only_commit_messages(self):
        with open(os.path.join(SKILL, "SKILL.md"), encoding="utf-8") as f:
            text = f.read()
        self.assertRegex(text, r"受入だけ[^\n。]*commit のメッセージ[^\n。]*Issue ID[^\n。]*(?:付けない|入れない)")


if __name__ == "__main__":
    unittest.main()
