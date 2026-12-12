"""MAT-1945: 完了した Issue の受入が、実装の前の版でも緑だったら名指しする。

着手前から緑の受入は、何も確かめていない。いまは、Todo で緑のときのヒント文にしか無く、完了にすれば消える。
完了したあとでも、実装の前の版で受入を走らせて、赤だったことを確かめる。
実装の前の版は、main の第1親の並びで Issue ID を書いた最初の commit の、第1親。所在の版ではない
（所在は、実装のあとの commit に書き直されることがある）。
"""
import fcntl
import json
import os
import re
import shutil
import subprocess
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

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


SHORT = r"(?<![0-9a-f])[0-9a-f]{7,40}(?![0-9a-f])"


def named(out, ident, sha):
    """ID と版だけの一覧では、何が食い違うのか分からない。"""
    matches = []
    for line in problems(out):
        commits = re.findall(SHORT, line)
        if (set(re.findall(r"DEMO-\d+", line)) == {ident}
                and re.search(r"前|当初|最初から", line) and "緑" in line
                and len(commits) == 1 and sha.startswith(commits[0]) and commits[0] != sha):
            matches.append(line)
    return matches


def entry(w, command):
    path = Path(w.repo, "AGENTS.md")
    w.write("AGENTS.md", re.sub(r"(?m)^- 受入: .*$", lambda _: f"- 受入: `{command}`",
                               path.read_text(encoding="utf-8")))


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
        # この試験の受入はクローンの外に実行履歴を書き、外の harness を呼ぶ。
        self.env = {"RUNS": self.runs, "OLD": "", "HARNESS_TRUST_HISTORY": "1"}
        acceptance(w, "DEMO-2", "grep -qx v2 app/main.txt")      # 実装で緑になる
        acceptance(w, "DEMO-3", 'test -f app/three.txt || test "$OLD" = yes')  # 当時の入口なら実装前も緑
        acceptance(w, "DEMO-4", "test -f app/main.txt")          # 確定仕様。置いたときから緑で、実装の commit は無い
        acceptance(w, "DEMO-5", "exit 0")                        # いつも緑。ただし Issue はアーカイブ済み
        acceptance(w, "DEMO-6", "test -f app/six.txt")           # マージで実装して、緑になる
        acceptance(w, "DEMO-7", "exit 0")                        # いつも緑。マージで実装した
        acceptance(w, "DEMO-8", "test -f app/eight.txt")         # 1つ目の commit で緑になる。2つ目は後始末
        acceptance(w, "DEMO-30", "exit 0")                       # 3 と同じ版。ID の前方一致も区別する
        acceptance(w, "DEMO-10", "exit 0")                       # 実装前は入口が壊れている
        placed = w.commit("受入を置く")
        self.before = {"DEMO-2": placed}
        w.write("app/main.txt", "v2\n")
        entry(w, f"OLD=yes {base.HARNESS} accept")
        self.before["DEMO-3"] = self.before["DEMO-30"] = w.commit("DEMO-2 を実装")
        entry(w, f"{base.HARNESS} accept")
        w.write("app/three.txt", "3\n")
        self.before["DEMO-5"] = w.commit("DEMO-30 と DEMO-3 を実装")
        w.write("app/five.txt", "5\n")
        w.commit("DEMO-5 と DEMO-40 を実装")  # DEMO-4 の着手ではない
        self.before["DEMO-6"] = self.merge("demo-6-impl", "app/six.txt")
        self.before["DEMO-7"] = self.merge("demo-7-impl", "app/seven.txt", mention_on_branch=True)
        self.before["DEMO-8"] = w.git("rev-parse", "HEAD")
        w.write("app/eight.txt", "8\n")
        w.commit("DEMO-8 を実装")
        w.write("app/eight-notes.txt", "後始末\n")
        w.commit("DEMO-8 の後始末")
        w.write("broken.sh", 'echo "$(git rev-parse HEAD) failed" >> "$RUNS"\nexit 1\n')
        entry(w, "sh broken.sh")
        self.before["DEMO-10"] = w.commit("入口が壊れた版")
        entry(w, f"{base.HARNESS} accept")
        self.before["DEMO-9"] = w.commit("DEMO-10 を実装")
        acceptance(w, "DEMO-9", "test -f app/nine.txt")          # 受入と実装を同じ commit で入れた（前の版に受入が無い）
        w.write("app/nine.txt", "9\n")
        head = w.commit("DEMO-9 を実装し、受入を置く")
        # 所在は、置いたときの版とは限らない。DEMO-2 は、実装のあとの main に書き直してある
        anchor = {"DEMO-2": head, "DEMO-9": head}
        self.issues = [base.issue(ident, "completed", w.auto(ident, anchor.get(ident, placed)),
                                  archived=(ident == "DEMO-5"))
                       for ident in ("DEMO-2", "DEMO-3", "DEMO-4", "DEMO-5", "DEMO-6", "DEMO-7", "DEMO-8", "DEMO-9", "DEMO-10", "DEMO-30")]
        w.linear(self.issues)

    def merge(self, branch, path, mention_on_branch=False):
        """6 はマージだけ、7 は枝の commit にも ID がある。返すのはマージ直前の main。"""
        w = self.w
        w.git("checkout", "-q", "-b", branch)
        w.write(path, "x\n")
        w.commit("実装する " + branch if mention_on_branch else "実装する")
        w.git("checkout", "-q", "main")
        w.write(path + ".notes", "main も進める\n")
        before = w.commit("分岐点とマージの第1親を分ける")
        w.git("merge", "-q", "--no-ff", "-m", f"Merge branch '{branch}'", branch)
        return before

    def status(self):
        rc, out = self.w.run("status", env=self.env)
        self.assertEqual(rc, 0, out)
        return out

    def check_names(self, out, expected, opened=None):
        for ident in expected:
            with self.subTest(ident=ident):
                self.assertEqual(len(named(out, ident, self.before[ident])), 1, out)
        # 前に赤（2, 6, 8）、確定仕様（4）、アーカイブ（5）、行なし（9）、実行不能（10）。
        # 食い違いの外に誤って出した場合も拾う。
        ids = set(re.findall(r"DEMO-\d+", out))
        if opened:
            # 前線や「着手前から緑なら」というヒントには、過去の版の指摘はない。
            ids.discard(opened)
            for line in out.splitlines():
                if opened in line:
                    self.assertNotRegex(line, SHORT)
        self.assertEqual(ids, expected, out)

    def test_each_version_runs_once_and_names_survive_a_new_main(self):
        w = self.w
        expected = {"DEMO-3", "DEMO-7", "DEMO-30"}
        # 作業中の枝にしか無い ID は main の着手には数えない。
        w.git("checkout", "-q", "-b", "work")
        w.write("app/local.txt", "x\n")
        w.commit("DEMO-4 を試す")
        first = self.status()
        runs = Path(self.runs).read_text().splitlines()
        with self.subTest(call=1):
            self.check_names(first, expected)
        with self.subTest(call=2):
            self.check_names(self.status(), expected)
            self.assertEqual(Path(self.runs).read_text().splitlines(), runs)
        w.git("checkout", "-q", "main")
        w.write("app/notes.txt", "追記\n")
        new = w.commit("説明を足す")
        with self.subTest(call=3):
            self.check_names(self.status(), expected)
        # 9 は当時まだ無いので、同じコマンドの別の受入で実行を確かめる。
        for ident, version in self.before.items():
            if ident != "DEMO-5":
                with self.subTest(version=ident):
                    probe = {"DEMO-9": "DEMO-2", "DEMO-10": "failed"}.get(ident, ident)
                    self.assertIn(f"{version} {probe}", runs)
        all_runs = Path(self.runs).read_text().splitlines()
        self.assertEqual(len(all_runs), len(set(all_runs)), "同じ版の同じ受入を再実行した")
        self.assertIn(f"{new} DEMO-3", all_runs)

    def test_cached_results_follow_current_linear_state(self):
        with self.subTest(state="変更前"):
            self.check_names(self.status(), {"DEMO-3", "DEMO-7", "DEMO-30"})
        issues = {i["identifier"]: i for i in self.issues}
        issues["DEMO-3"]["archivedAt"] = issues["DEMO-5"]["archivedAt"]
        issues["DEMO-5"]["archivedAt"] = None
        issues["DEMO-7"]["state"] = {"type": "started", "name": "In Progress"}
        self.w.linear(self.issues)
        self.check_names(self.status(), {"DEMO-5", "DEMO-30"}, opened="DEMO-7")


class HookTest(unittest.TestCase):
    """main の受入が、フックの待つ時間（2秒）に終わらない。その間に、別の版の実行を始めて、main の実行を止めない。"""

    def setUp(self):
        w = self.w = base.World()
        self.addCleanup(w.close)
        self.runs = os.path.join(w.dir, "runs")
        self.release = os.path.join(w.dir, "release")
        self.addCleanup(lambda: open(self.release, "a").close())
        self.env = {"HARNESS_TIMEOUT": "2", "RUNS": self.runs, "RELEASE": self.release, "HARNESS_TRUST_HISTORY": "1"}
        entry(w, f"HARNESS_TIMEOUT=60 {base.HARNESS} accept")
        # DEMO-1 は、走り始めたことを書いてから、人が解放するまで終わらない（確定仕様）
        w.write("accept/DEMO-1_check",
                "#!/bin/sh\n# DEMO-1 の観測できる結果\n"
                'echo "$(git rev-parse HEAD) start" >> "$RUNS"\n'
                'while [ ! -f "$RELEASE" ]; do sleep 0.1; done\n'
                'echo "$(git rev-parse HEAD) finish" >> "$RUNS"\n', True)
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
        def runs():
            return Path(self.runs).read_text().splitlines()

        self.assertIn(slow.GOING, self.context())
        self.assertIn(f"{self.head} start", runs())
        self.assertIn(slow.GOING, self.context())  # まだ解放せず、もう一度フックを呼ぶ
        self.assertNotIn(f"{self.head} finish", runs())
        Path(self.release).touch()
        # 次の status が再起動しなくても、元の main が最後まで走る。
        self.until(lambda: f"{self.head} DEMO-3" in runs(), 10)
        self.until(lambda: "受入  緑 2 ／ 赤 0" in self.context())
        for mark in ("start", "finish", "DEMO-3"):
            self.assertEqual(runs().count(f"{self.head} {mark}"), 1, runs())
        self.until(lambda: named(self.context(), "DEMO-3", self.placed))
        self.assertEqual(runs().count(f"{self.placed} DEMO-3"), 1, runs())
        self.assertEqual(runs().count(f"{self.head} start"), 1, runs())


class HistorySafetyTest(unittest.TestCase):
    def setUp(self):
        self.w = base.World()
        self.addCleanup(self.w.close)
        self.root = Path(self.w.repo)
        self.cache = self.root / ".git/harness/accept"
        self.trusted = {"HARNESS_TRUST_HISTORY": "1"}

    def history(self, old, new="echo green DEMO-1"):
        w = self.w
        w.accept("DEMO-1")
        entry(w, old)
        self.before = w.commit("受入")
        entry(w, new)
        w.write("app/main.txt", "v2\n")
        self.head = w.commit("DEMO-1 実装")
        self.done()

    def done(self):
        self.w.linear([base.issue("DEMO-1", "completed", self.w.auto("DEMO-1", self.head))], status="completed")

    def test_checkout_cannot_use_the_callers_git_dir_or_index(self):
        self.history("echo green DEMO-1")
        w = self.w
        w.run("check")                   # main は検査済み。残るのは過去版だけ。
        w.write("app/main.txt", "staged\n")
        w.git("add", "app/main.txt")
        w.write("app/main.txt", "unstaged\n")
        for name, path in (("GIT_DIR", ".git"), ("GIT_INDEX_FILE", ".git/index")):
            with self.subTest(name=name):
                rc, out = w.run("status", "--fresh", env={**self.trusted, name: str(self.root / path)})
                self.assertEqual(rc, 0, out)
                self.assertIn("実装の前", out)
                self.assertEqual(w.git("symbolic-ref", "HEAD"), "refs/heads/main")
                self.assertEqual(w.git("show", ":app/main.txt"), "staged")
                self.assertEqual((self.root / "app/main.txt").read_text(), "unstaged\n")

    def test_untrusted_history_cannot_touch_the_original_or_inherit_credentials(self):
        marker = Path(self.w.dir, "marker")
        self.history(f'test -z "$EXAMPLE_TOKEN" && test ! -e "{self.root}/AGENTS.md" && '
                     f'! touch "{marker}" 2>/dev/null && git rev-parse --verify HEAD && echo green DEMO-1')
        env = {"HARNESS_TRUST_HISTORY": "", "EXAMPLE_TOKEN": "dummy"}
        rc, out = self.w.run("status", hook=START, env=env)
        self.assertEqual(rc, 0, out)
        self.assertFalse(marker.exists())
        sandbox = shutil.which("bwrap", path=os.defpath)
        if sandbox and subprocess.run([sandbox, "--unshare-all", "--ro-bind", "/", "/", "--", "/bin/true"],
                                      capture_output=True).returncode == 0:
            self.assertIn("実装の前", out)
        else:
            self.assertIn("未検査", out)

    def test_failed_historical_run_does_not_erase_a_gate_baseline(self):
        ready = Path(self.w.dir, "ready")
        cmd = ('if grep -qx v1 app/main.txt; then test -e "' + str(ready) + '" || exit 1; '
               'echo green DEMO-1; else echo red DEMO-1; exit 1; fi')
        self.history(cmd, cmd)
        self.assertIn("未検査", self.w.run("status", env=self.trusted)[1])
        ready.touch()
        self.assertFalse((self.cache / (self.before + ".json")).exists())
        # 更新前の harness が、過去版の実行失敗を通常の結果の置き場に残していても守る。
        (self.cache / (self.before + ".json")).write_text(json.dumps({"absent": True, "error": "busy"}))
        rc, out = self.w.run("gate", self.before)
        self.assertEqual(rc, 1, out)
        self.assertIn("緑だった受入が赤になった", out)

    def test_gate_waits_for_an_active_historical_run_of_the_same_revision(self):
        busy, ready = (Path(self.w.dir, n) for n in ("busy", "ready"))
        cmd = (f'if grep -qx v1 app/main.txt; then mkdir "{busy}" || exit 1; '
               f'while ! test -f "{ready}"; do sleep .05; done; rmdir "{busy}"; '
               'echo green DEMO-1; else echo red DEMO-1; exit 1; fi')
        self.history(cmd, cmd)
        with ThreadPoolExecutor() as pool:
            status = pool.submit(self.w.run, "status", env=self.trusted)
            try:
                slow.SlowAcceptanceTest.until(self, busy.exists, 10)
                gate = pool.submit(self.w.run, "gate", self.before)
                time.sleep(.3)
                self.assertFalse(gate.done())
            finally:
                ready.touch()
            self.assertIn("実装の前", status.result()[1])
            self.assertEqual(gate.result()[0], 1, gate.result())

    def test_old_store_collision_does_not_lose_the_start_of_the_session(self):
        self.history("echo green DEMO-1")
        self.cache.mkdir(parents=True)
        (self.cache / self.before).write_text("occupied")
        rc, out = self.w.run("status", hook=START, env=self.trusted)
        self.assertEqual(rc, 0, out)
        self.assertIn("実装の前", out)
        self.w.write("app/uncommitted", "work")
        stop = {"hook_event_name": "Stop", "session_id": START["session_id"]}
        self.assertIn("app/uncommitted", self.w.run("check", hook=stop)[1])

    def test_held_lock_cannot_keep_a_hook_waiting_forever(self):
        self.history("echo green DEMO-1")
        self.cache.mkdir(parents=True)
        lock = os.open(self.cache, os.O_RDONLY)
        with ThreadPoolExecutor() as pool:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX)
                call = pool.submit(self.w.run, "status", hook=START, env={"HARNESS_TIMEOUT": "1"})
                rc, out = call.result(timeout=5)
            finally:
                os.close(lock)
        self.assertEqual(rc, 0, out)
        self.assertIn("未検査", out)
        self.assertNotIn("食い違い  なし", out)

    def test_pending_history_is_not_reported_as_clean(self):
        self.history("sleep 1.5 && echo green DEMO-1")
        env = {**self.trusted, "HARNESS_TIMEOUT": "1"}
        self.w.run("check")
        rc, out = self.w.run("status", hook=START, env=env)
        self.assertEqual(rc, 0, out)
        self.assertIn("未検査", out)
        self.assertNotIn("食い違い  なし", out)
        self.assertIn("実装の前", self.w.run("status", env=env)[1])

    def test_exhausted_hook_reads_known_versions_only_for_the_same_main(self):
        self.history("echo green DEMO-1")
        env = {**self.trusted, "HARNESS_TIMEOUT": "0"}
        self.assertIn("実装の前", self.w.run("status", env=self.trusted)[1])
        self.assertIn("実装の前", self.w.run("status", hook=START, env=env)[1])
        self.w.write("note", "new main")
        self.w.commit("説明")
        self.w.run("check")
        out = self.w.run("status", hook=START, env=env)[1]
        self.assertIn("未検査", out)
        self.assertNotIn("から緑", out)

    def test_shallow_clone_does_not_treat_a_followup_as_the_first_implementation(self):
        self.history("echo red DEMO-1")
        self.w.write("note", "1")
        self.w.commit("説明")
        self.w.write("note", "2")
        self.head = self.w.commit("DEMO-1 後始末")
        self.done()
        clone = Path(self.w.dir, "short")
        self.w.git("clone", "-q", "--depth=2", self.root.as_uri(), str(clone))
        out = self.w.run("status", cwd=clone, env=self.trusted)[1]
        self.assertIn("浅いクローン", out)
        self.assertNotIn("から緑", out)
        self.w.git("-C", str(clone), "fetch", "--unshallow")
        self.assertIn("食い違い  なし", self.w.run("status", cwd=clone, env=self.trusted)[1])


if __name__ == "__main__":
    unittest.main()
