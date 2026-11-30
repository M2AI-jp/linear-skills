"""MAT-1944: Issue のブランチが、ほかのモジュールのディレクトリを変えたら名指しする。

Milestone 1つがディレクトリ1つ。そのディレクトリとその受入の中で仕事が完結するように切る（SKILL.md「建てる」の2）。
Issue ID を名前に持つブランチが、ほかのモジュールのディレクトリを変えていれば、それは分けるべき仕事か、
頼まれていない変更。モデルを使わずに、git と入口のモジュール表だけで分かる。
"""
import json
import os
import unittest

import tests.test_harness as base

START = {"hook_event_name": "SessionStart", "session_id": "sc1"}
STOP = {"hook_event_name": "Stop", "session_id": "sc1"}
MILESTONES = ("予約", "共通", "通知", "つなぎ")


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


class ScopeTest(unittest.TestCase):
    """モジュールは app = 予約、lib = 共通、lib/mail = 通知（lib の中に入れ子）、. = つなぎ。"""

    def setUp(self):
        w = self.w = base.World()
        self.addCleanup(w.close)
        with open(os.path.join(w.repo, "AGENTS.md"), encoding="utf-8") as f:
            text = f.read()
        w.write("AGENTS.md", text.replace("- モジュール: app = 予約",
                                          "- モジュール: app = 予約、lib = 共通、lib/mail = 通知、. = つなぎ"))
        w.write("lib/util.txt", "v1\n")
        w.write("lib/mail/send.txt", "v1\n")
        w.write("README.md", "demo\n")
        for ident in ("DEMO-2", "DEMO-4", "DEMO-5", "DEMO-6", "DEMO-7"):
            w.accept(ident, False)
        sha = w.commit("モジュールと受入を置く")
        review = {"DEMO-0": "completed"}
        self.issues = [self.issue("DEMO-2", "予約", sha, review), self.issue("DEMO-4", "共通", sha, review),
                       self.issue("DEMO-5", "つなぎ", sha, review), self.issue("DEMO-6", None, sha, review),
                       self.issue("DEMO-7", "通知", sha, review),
                       base.issue("DEMO-0", "completed", "受入（見直し）: 受入の抜け道を挙げて直した https://example.com/review")]
        with open(w.fixture, "w", encoding="utf-8") as f:
            json.dump({"issues": self.issues,
                       "project": {"id": "p1", "name": "デモ", "status": {"type": "started", "name": "started"},
                                   "projectMilestones": {"nodes": [{"name": n} for n in MILESTONES]}}},
                      f, ensure_ascii=False)

    def issue(self, ident, milestone, sha, review):
        i = base.issue(ident, "unstarted", self.w.auto(ident, sha), blocked_by=review)
        i["projectMilestone"] = {"name": milestone} if milestone else None
        return i

    def branch(self, name, files):
        """main から name のブランチを切り、files を変えて commit する（メッセージに Issue ID は書かない）。"""
        self.w.git("checkout", "-q", "-b", name, "main")
        for path, text in files.items():
            self.w.write(path, text)
        sha = self.w.commit("変更")
        self.w.git("checkout", "-q", "main")
        return sha

    def status(self):
        rc, out = self.w.run("status")
        self.assertEqual(rc, 0, out)
        return out

    def named(self, out, ident, path):
        return [line for line in problems(out) if ident in line and path in line]

    def test_a_branch_changing_another_modules_directory_is_named(self):
        self.branch("demo-2-list", {"app/main.txt": "v2\n", "lib/util.txt": "v2\n"})
        out = self.status()
        self.assertTrue(self.named(out, "DEMO-2", "lib/util.txt"), out)          # 共通（lib）は、予約の Issue の外
        self.assertFalse(self.named(out, "DEMO-2", "app/main.txt"), out)        # 自分のモジュールの中は、名指ししない

    def test_a_new_file_in_another_modules_directory_is_named(self):
        self.branch("demo-2-list", {"app/main.txt": "v2\n", "lib/added.txt": "new\n"})
        self.assertTrue(self.named(self.status(), "DEMO-2", "lib/added.txt"))

    def test_the_longest_matching_directory_owns_the_path(self):
        # lib/mail は lib の中にあるが、持ち主は通知。共通の Issue が変えれば、ほかのモジュール
        self.branch("demo-4-shared", {"lib/util.txt": "v2\n", "lib/mail/send.txt": "v2\n"})
        out = self.status()
        self.assertTrue(self.named(out, "DEMO-4", "lib/mail/send.txt"), out)
        self.assertFalse(self.named(out, "DEMO-4", "lib/util.txt"), out)
        # 通知の Issue が lib/mail の中だけを変えるのは、自分のモジュール。lib の直下は共通のもの
        self.branch("demo-7-mail", {"lib/mail/send.txt": "v3\n", "lib/util.txt": "v3\n"})
        out = self.status()
        self.assertFalse(self.named(out, "DEMO-7", "lib/mail/send.txt"), out)
        self.assertTrue(self.named(out, "DEMO-7", "lib/util.txt"), out)

    def test_unowned_files_the_joint_issue_and_issues_without_a_module_are_not_named(self):
        self.branch("demo-2-docs", {"README.md": "v2\n", "docs/new.txt": "new\n"})     # どのモジュールにも属さない
        self.branch("demo-5-joint", {"app/main.txt": "v2\n", "lib/util.txt": "v2\n"})  # つなぎは、どこを変えてもよい
        self.branch("demo-6-loose", {"lib/util.txt": "v2\n"})                          # Milestone の無い Issue は見ない
        out = self.status()
        for ident, path in (("DEMO-2", "README.md"), ("DEMO-2", "docs/new.txt"), ("DEMO-5", "app/main.txt"),
                            ("DEMO-5", "lib/util.txt"), ("DEMO-6", "lib/util.txt")):
            self.assertFalse(self.named(out, ident, path), (ident, path, out))

    def test_a_remote_tracking_branch_is_named(self):
        sha = self.branch("demo-2-pushed", {"lib/util.txt": "v2\n"})
        self.w.git("update-ref", "refs/remotes/origin/demo-2-pushed", sha)
        self.w.git("branch", "-q", "-D", "demo-2-pushed")
        self.assertTrue(self.named(self.status(), "DEMO-2", "lib/util.txt"))

    def test_a_branch_already_in_main_is_not_named(self):
        self.branch("demo-2-list", {"lib/util.txt": "v2\n"})
        self.assertTrue(self.named(self.status(), "DEMO-2", "lib/util.txt"))
        self.w.git("merge", "-q", "--no-ff", "-m", "Merge branch 'demo-2-list'", "demo-2-list")
        self.assertFalse(self.named(self.status(), "DEMO-2", "lib/util.txt"))

    def test_the_stop_gate_stops_the_session_that_made_the_branch(self):
        rc, out = self.w.run("status", hook=START)
        self.assertEqual(rc, 0, out)
        self.assertNotIn("lib/util.txt", out)
        self.branch("demo-2-list", {"app/main.txt": "v2\n", "lib/util.txt": "v2\n"})
        rc, out = self.w.run("check", hook=STOP)
        self.assertEqual(rc, 0, out)
        decision = json.loads(out)
        self.assertEqual(decision.get("decision"), "block", out)
        self.assertTrue([line for line in decision["reason"].splitlines() if "DEMO-2" in line and "lib/util.txt" in line],
                        decision["reason"])


if __name__ == "__main__":
    unittest.main()
