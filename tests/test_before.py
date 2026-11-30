"""MAT-1945: 完了した Issue の受入が、実装の前の版でも緑だったら名指しする。

着手前から緑の受入は、何も確かめていない。いまは、Todo で緑のときのヒント文にしか無く、完了にすれば消える。
完了したあとでも、実装の前の版で受入を走らせて、赤だったことを確かめる。
実装の前の版は、main の第1親の並びで Issue ID を書いた最初の commit の、第1親。所在の版ではない
（所在は、実装のあとの commit に書き直されることがある）。
"""
import collections
import json
import os
import re
import unittest

import tests.test_harness as base
import tests.test_slow as slow

START = {"hook_event_name": "SessionStart", "session_id": "bf1"}


def problems(out):
    """現在地の「食い違い」の行だけ。"""
    lines, inside = [], False
    for line in out.splitlines():
        if line.startswith("食い違い"):
            inside = True
            continue
        if inside and line.startswith("  直し方は"):
            break
        if inside and line.startswith("  "):
            lines.append(line.strip())
        elif inside:
            break
    return lines


def acceptance(w, ident, body):
    """受入は、走った版と自分の ID を $RUNS に書いてから、body で合否を決める。"""
    w.write(f"accept/{ident}_check",
            f"#!/bin/sh\n# {ident} の観測できる結果\n"
            f'echo "$(git rev-parse HEAD) {ident}" >> "$RUNS"\n{body}\n', True)


class BeforeTest(unittest.TestCase):
    def setUp(self):
        w = self.w = base.World()
        self.addCleanup(w.close)
        self.runs = os.path.join(w.dir, "runs")
        self.env = {"RUNS": self.runs}
        acceptance(w, "DEMO-2", "grep -qx v2 app/main.txt")      # 実装で緑になる
        acceptance(w, "DEMO-3", "exit 0")                        # いつも緑。何も確かめていない
        acceptance(w, "DEMO-4", "test -f app/main.txt")          # 確定仕様。置いたときから緑で、実装の commit は無い
        acceptance(w, "DEMO-5", "exit 0")                        # いつも緑。ただし Issue はアーカイブ済み
        acceptance(w, "DEMO-6", "test -f app/six.txt")           # マージで実装して、緑になる
        acceptance(w, "DEMO-7", "exit 0")                        # いつも緑。マージで実装した
        acceptance(w, "DEMO-8", "test -f app/eight.txt")         # 1つ目の commit で緑になる。2つ目は後始末
        placed = w.commit("受入を置く")
        self.before = {"DEMO-2": placed}
        w.write("app/main.txt", "v2\n")
        self.before["DEMO-3"] = w.commit("DEMO-2 を実装")
        w.write("app/three.txt", "3\n")
        self.before["DEMO-5"] = w.commit("DEMO-3 を実装")
        w.write("app/five.txt", "5\n")
        w.commit("DEMO-5 を実装")
        self.before["DEMO-6"] = self.merge("demo-6-impl", "app/six.txt")
        self.before["DEMO-7"] = self.merge("demo-7-impl", "app/seven.txt")
        self.before["DEMO-8"] = w.git("rev-parse", "HEAD")
        w.write("app/eight.txt", "8\n")
        w.commit("DEMO-8 を実装")
        w.write("app/eight-notes.txt", "後始末\n")
        w.commit("DEMO-8 の後始末")
        acceptance(w, "DEMO-9", "test -f app/nine.txt")          # 受入と実装を同じ commit で入れた（前の版に受入が無い）
        w.write("app/nine.txt", "9\n")
        head = w.commit("DEMO-9 を実装し、受入を置く")
        # 所在は、置いたときの版とは限らない。DEMO-2 は、実装のあとの main に書き直してある
        anchor = {"DEMO-2": head, "DEMO-9": head}
        self.issues = [base.issue(ident, "completed", w.auto(ident, anchor.get(ident, placed)),
                                  archived=(ident == "DEMO-5"))
                       for ident in ("DEMO-2", "DEMO-3", "DEMO-4", "DEMO-5", "DEMO-6", "DEMO-7", "DEMO-8", "DEMO-9")]
        w.linear(self.issues)

    def merge(self, branch, path):
        """Issue ID はブランチ名にだけ書き、マージの commit で main に入れる。返すのは、マージの前の main。"""
        w = self.w
        before = w.git("rev-parse", "HEAD")
        w.git("checkout", "-q", "-b", branch)
        w.write(path, "x\n")
        w.commit("実装する")
        w.git("checkout", "-q", "main")
        w.git("merge", "-q", "--no-ff", "-m", f"Merge branch '{branch}'", branch)
        return before

    def status(self):
        rc, out = self.w.run("status", env=self.env)
        self.assertEqual(rc, 0, out)
        return out

    def test_acceptances_green_before_the_work_are_named_with_that_version(self):
        out = self.status()
        lines = problems(out)
        for ident in ("DEMO-3", "DEMO-7"):
            self.assertTrue([l for l in lines if ident in l and self.before[ident][:7] in l], (ident, out))

    def test_others_are_not_named(self):
        lines = problems(self.status())
        # DEMO-2: 実装の前は赤（所在の版は実装のあとだが、そこでは走らせない）
        # DEMO-4: Issue ID を書いた commit が無い（確定仕様）
        # DEMO-5: アーカイブ済み
        # DEMO-6: マージの前は赤
        # DEMO-8: 最初の commit の前は赤（後始末の commit の前は、もう緑）
        # DEMO-9: 実装の前の版に、受入が無い
        for ident in ("DEMO-2", "DEMO-4", "DEMO-5", "DEMO-6", "DEMO-8", "DEMO-9"):
            self.assertFalse([l for l in lines if ident in l], (ident, lines))

    def test_each_earlier_version_runs_once(self):
        self.status()
        self.status()
        with open(self.runs, encoding="utf-8") as f:
            runs = collections.Counter(f.read().split("\n")[:-1])
        self.assertTrue(runs, "受入が走っていない")
        self.assertEqual([line for line, n in runs.items() if n > 1], [])      # 同じ版の同じ受入を、2回走らせない
        versions = {line.split()[0] for line in runs}
        self.assertIn(self.before["DEMO-3"], versions)                           # 実装の前の版でも走らせている


class HookTest(unittest.TestCase):
    """main の受入が、フックの待つ時間（2秒）に終わらない。その間に、別の版の実行を始めて、main の実行を止めない。"""

    def setUp(self):
        w = self.w = base.World()
        self.addCleanup(w.close)
        self.runs = os.path.join(w.dir, "runs")
        self.release = os.path.join(w.dir, "release")
        self.addCleanup(lambda: open(self.release, "a").close())
        self.env = {"HARNESS_TIMEOUT": "2", "RUNS": self.runs, "RELEASE": self.release}
        with open(os.path.join(w.repo, "AGENTS.md"), encoding="utf-8") as f:
            text = f.read()
        w.write("AGENTS.md", re.sub(r"(?m)^- 受入: .*$", lambda _: f"- 受入: `HARNESS_TIMEOUT=60 {base.HARNESS} accept`", text))
        # DEMO-1 は、走り始めたことを書いてから、人が解放するまで終わらない（確定仕様）
        w.write("accept/DEMO-1_check",
                "#!/bin/sh\n# DEMO-1 の観測できる結果\n"
                'echo "$(git rev-parse HEAD) start" >> "$RUNS"\n'
                'while [ ! -f "$RELEASE" ]; do sleep 0.1; done\n', True)
        acceptance(w, "DEMO-3", "exit 0")
        self.placed = w.commit("受入を置く")
        w.write("app/three.txt", "3\n")
        self.head = w.commit("DEMO-3 を実装")
        w.linear([base.issue(ident, "completed", w.auto(ident, self.placed)) for ident in ("DEMO-1", "DEMO-3")])

    def context(self):
        rc, out = self.w.run("status", hook=START, env=self.env)
        self.assertEqual(rc, 0, out)
        return json.loads(out)["hookSpecificOutput"]["additionalContext"]

    def until(self, check, seconds=90):
        return slow.SlowAcceptanceTest.until(self, check, seconds)

    def test_the_main_run_is_not_stopped_and_the_earlier_version_is_named_later(self):
        first = self.context()
        self.assertIn(slow.GOING, first)                                          # main の受入は、まだ走っている
        open(self.release, "a").close()
        self.until(lambda: "受入  緑 2 ／ 赤 0" in self.context())
        named = self.until(lambda: [l for l in problems(self.context()) if "DEMO-3" in l and self.placed[:7] in l])
        self.assertTrue(named)
        with open(self.runs, encoding="utf-8") as f:
            starts = [line for line in f.read().splitlines() if line == f"{self.head} start"]
        self.assertEqual(len(starts), 1, "main の受入が止められて、最初から走らせ直された")


if __name__ == "__main__":
    unittest.main()
