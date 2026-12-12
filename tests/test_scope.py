"""MAT-1944: Issue のブランチが、ほかのモジュールのディレクトリを変えたら名指しする。

Milestone 1つがディレクトリ1つ。そのディレクトリとその受入の中で仕事が完結するように切る（SKILL.md「建てる」の2）。
Issue ID を名前に持つブランチが、ほかのモジュールのディレクトリを変えていれば、それは分けるべき仕事か、
頼まれていない変更。モデルを使わずに、git と入口のモジュール表だけで分かる。
"""
import json
import os
import re
import unittest
from pathlib import Path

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
        self.linear()

    def linear(self, *started, milestones=MILESTONES):
        for issue in self.issues:
            if issue["identifier"] in started:
                issue["state"] = {"name": "In Progress", "type": "started"}
        with open(self.w.fixture, "w", encoding="utf-8") as f:
            json.dump({"issues": self.issues,
                       "project": {"id": "p1", "name": "デモ", "status": {"type": "started", "name": "started"},
                                   "projectMilestones": {"nodes": [{"name": n} for n in milestones]}}},
                      f, ensure_ascii=False)

    def issue(self, ident, milestone, sha, review):
        i = base.issue(ident, "unstarted", self.w.auto(ident, sha), blocked_by=review)
        i["projectMilestone"] = {"name": milestone} if milestone else None
        return i

    def branch(self, name, files, message="変更"):
        """main から name のブランチを切り、files を変えて commit する（既定ではメッセージに Issue ID は書かない）。"""
        self.w.git("checkout", "-q", "-b", name, "main")
        for path, text in files.items():
            self.w.write(path, text)
        sha = self.w.commit(message)
        self.w.git("checkout", "-q", "main")
        return sha

    def status(self):
        rc, out = self.w.run("status")
        self.assertEqual(rc, 0, out)
        return out

    def assert_named(self, lines, ident, path):
        # 別の ID（DEMO-20）や別のパス（old/lib/util.txt、lib/util.txt.bak）では通さない。
        def contains(line, value):
            return re.search(r"(?<![a-zA-Z0-9_./-])" + re.escape(value) + r"(?![a-zA-Z0-9_./-])", line)

        self.assertTrue(any(contains(line, ident) and contains(line, path) for line in lines),
                        (ident, path, lines))

    def assert_clean(self):
        out = self.status()
        self.assertIn("食い違い  なし", out)
        self.assertEqual(problems(out), [])

    def start(self):
        rc, out = self.w.run("status", hook=START)
        self.assertEqual(rc, 0, out)
        return json.loads(out)["hookSpecificOutput"]["additionalContext"]

    def assert_blocked(self, ident, path):
        rc, out = self.w.run("check", hook=STOP)
        self.assertEqual(rc, 0, out)
        self.assertTrue(out, "越境しても停止の門が通した")
        decision = json.loads(out)
        self.assertEqual(decision["decision"], "block", out)
        self.assert_named(decision["reason"].splitlines(), ident, path)

    def test_every_foreign_path_since_the_fork_is_named(self):
        self.branch("dev/DEMO-2-list", {"app/main.txt": "v2\n", "lib/util.txt": "v2\n"})
        self.w.git("checkout", "-q", "dev/DEMO-2-list")
        self.w.write("lib/new/added.txt", "new\n")
        self.w.git("rm", "-q", "lib/mail/send.txt")
        self.w.commit("追加と削除")
        self.w.git("checkout", "-q", "main")
        self.w.write("lib/main-only.txt", "main だけの変更\n")
        self.w.commit()
        out = self.status()
        for path in ("lib/util.txt", "lib/new/added.txt", "lib/mail/send.txt"):
            with self.subTest(path=path):
                self.assert_named(problems(out), "DEMO-2", path)
        for path in ("app/main.txt", "lib/main-only.txt"):
            self.assertNotIn(path, out)

    def test_the_longest_matching_directory_owns_the_path(self):
        # lib/mailbox は lib の中。lib/mail の中ではない。
        self.branch("demo-4-shared", {"lib/mail/send.txt": "v2\n", "lib/mailbox/a.txt": "new\n"})
        self.branch("demo-7-mail", {"lib/mail/local.txt": "new\n", "lib/util.txt": "v3\n"})
        out = self.status()
        self.assertNotIn("lib/mailbox/a.txt", out)
        self.assertNotIn("lib/mail/local.txt", out)
        for ident, path, other in (("DEMO-4", "lib/mail/send.txt", "DEMO-7"),
                                   ("DEMO-7", "lib/util.txt", "DEMO-4")):
            with self.subTest(ident=ident):
                lines = [line for line in problems(out) if path in line]
                self.assert_named(lines, ident, path)
                self.assertFalse(any(other in line for line in lines), lines)

    def test_allowed_changes_neither_report_nor_stop(self):
        self.assertIn("食い違い  なし", self.start())
        self.branch("demo-2-docs", {"app/main.txt": "v2\n", "README.md": "v2\n",
                                    "docs/new.txt": "new\n", "library/util.txt": "new\n"})
        self.branch("demo-5-joint", {"app/main.txt": "v2\n", "lib/util.txt": "v2\n"})
        self.branch("demo-6-loose", {"lib/util.txt": "v2\n"})
        self.branch("demo-7-mail", {"lib/mail/send.txt": "v2\n"})
        self.linear("DEMO-2", "DEMO-5", "DEMO-6", "DEMO-7")
        self.assert_clean()
        self.assertEqual(self.w.run("check", hook=STOP), (0, ""))

    def test_unlisted_milestone_does_not_own_a_module(self):
        loose = next(i for i in self.issues if i["identifier"] == "DEMO-6")
        loose["projectMilestone"] = {"name": "未掲載"}
        self.linear(milestones=(*MILESTONES, "未掲載"))
        before = problems(self.start())  # 表に無いこと自体は、既存の食い違い
        self.branch("demo-6-other", {"lib/util.txt": "v2\n"})
        self.linear("DEMO-6", milestones=(*MILESTONES, "未掲載"))
        self.assertEqual(problems(self.status()), before)
        self.assertEqual(self.w.run("check", hook=STOP), (0, ""))

    def test_commit_message_alone_does_not_identify_a_branch(self):
        self.branch("topic", {"lib/util.txt": "v2\n"}, message="DEMO-2 の変更")
        self.linear("DEMO-2")
        self.assert_clean()

    def test_a_remote_tracking_branch_is_named(self):
        sha = self.branch("demo-2-pushed", {"lib/util.txt": "v2\n"})
        self.w.git("update-ref", "refs/remotes/origin/demo-2-pushed", sha)
        self.w.git("branch", "-q", "-D", "demo-2-pushed")
        self.linear("DEMO-2")
        self.assert_named(problems(self.status()), "DEMO-2", "lib/util.txt")

    def test_a_branch_already_in_main_is_not_named(self):
        self.branch("demo-2-list", {"lib/util.txt": "v2\n"})
        with self.subTest(when="統合前"):
            self.assert_named(problems(self.status()), "DEMO-2", "lib/util.txt")
        self.w.git("merge", "-q", "--no-ff", "-m", "統合", "demo-2-list")
        self.w.write("lib/util.txt", "v3\n")
        self.w.commit()
        self.assert_clean()

    def test_a_tag_named_main_does_not_replace_the_real_branch(self):
        self.branch("demo-2-list", {"lib/util.txt": "ok"})
        self.w.git("tag", "main", "HEAD")
        self.w.git("merge", "-q", "--ff-only", "demo-2-list")
        self.assert_clean()

    def test_a_local_origin_main_cannot_shadow_the_remote_tracking_branch(self):
        sha = self.branch("demo-2-list", {"lib/util.txt": "ok"})
        self.w.git("update-ref", "refs/remotes/origin/main", sha)
        self.w.git("branch", "origin/main", "main")
        self.w.git("checkout", "--detach", "-q", sha)
        self.w.git("branch", "-D", "main")
        self.assert_clean()

    def test_issue_in_the_remote_name_does_not_identify_the_branch(self):
        sha = self.branch("maintenance", {"lib/util.txt": "ok"})
        self.w.git("remote", "add", "team/demo-2", self.w.repo)
        self.w.git("update-ref", "refs/remotes/team/demo-2/maintenance", sha)
        self.assert_clean()

    def test_missing_merge_base_is_reported_until_history_is_available(self):
        w = self.w
        self.branch("demo-2-list", {"lib/util.txt": "changed"})
        w.write("app/main.txt", "main only")
        head = w.commit("main")
        for issue in self.issues:
            if "自動" in issue["description"]:
                issue["description"] = w.auto(issue["identifier"], head)
        self.linear("DEMO-2")
        clone = Path(w.dir, "short")
        w.git("clone", "-q", "--depth=1", "--no-single-branch", Path(w.repo).as_uri(), str(clone))
        out = w.run("status", cwd=clone)[1]
        self.assertIn("未検査", out)
        self.assertIn("origin/demo-2-list", out)
        self.assertNotIn("食い違い  なし", out)
        w.git("-C", str(clone), "fetch", "--unshallow")
        self.assert_named(problems(w.run("status", cwd=clone)[1]), "DEMO-2", "lib/util.txt")

    def test_two_merge_bases_do_not_blame_an_already_shared_change(self):
        w = self.w
        self.branch("left", {"lib/util.txt": "left"})
        self.branch("right", {"lib/mail/send.txt": "right"})
        w.git("merge", "-q", "--ff-only", "left")
        w.git("merge", "-q", "--no-ff", "right", "-m", "統合1")
        w.git("checkout", "-q", "-b", "DEMO-2", "right")
        w.git("merge", "-q", "--no-ff", "left", "-m", "統合2")
        w.write("app/mine", "ok")
        w.commit()
        w.git("checkout", "-q", "main")
        self.linear("DEMO-2")
        out = self.status()
        self.assertIn("分岐点が複数", out)
        self.assertNotIn("lib/", out)

    def test_gitlink_exactly_at_the_module_root_belongs_to_that_module(self):
        w = self.w
        source = base.World(entry=False)
        self.addCleanup(source.close)
        first = source.commit("first")
        source.write("app/main.txt", "second")
        second = source.commit("second")
        w.git("-c", "protocol.file.allow=always", "submodule", "add", "-q", source.repo, "other")
        w.git("-C", "other", "checkout", "-q", first)
        path = Path(w.repo, "AGENTS.md")
        w.write("AGENTS.md", path.read_text().replace("lib = 共通", "other = 共通"))
        w.commit("配置")
        w.git("checkout", "-q", "-b", "DEMO-2")
        w.git("-C", "other", "checkout", "-q", second)
        w.commit("更新")
        w.git("checkout", "-q", "--recurse-submodules", "main")
        self.linear("DEMO-2")
        self.assert_named(problems(self.status()), "DEMO-2", "other")

    def test_only_a_new_violation_stops_the_session(self):
        # Todo のままブランチを作ったことだけで止まる余地をなくす。
        self.branch("demo-2-list", {"app/main.txt": "v2\n"})
        self.linear("DEMO-2")
        self.assertIn("食い違い  なし", self.start())
        self.w.git("checkout", "-q", "demo-2-list")
        self.w.write("lib/util.txt", "v2\n")
        self.w.commit()
        with self.subTest(when="越境中"):
            self.assert_blocked("DEMO-2", "lib/util.txt")
        self.w.write("lib/util.txt", "v1\n")
        self.w.commit("越境を戻す")
        self.assert_clean()
        self.assertEqual(self.w.run("check", hook=STOP), (0, ""))

    def test_existing_violation_is_visible_but_only_new_remote_change_stops(self):
        self.branch("demo-2-list", {"lib/util.txt": "v2\n"})
        self.linear("DEMO-2")
        context = self.start()
        with self.subTest(when="開始時"):
            self.assert_named(problems(context), "DEMO-2", "lib/util.txt")
        self.assertEqual(self.w.run("check", hook=STOP), (0, ""))
        sha = self.branch("incoming", {"lib/mail/send.txt": "v2\n"})
        self.w.git("update-ref", "refs/remotes/origin/demo-2-list", sha)
        self.w.git("branch", "-q", "-D", "incoming")
        with self.subTest(when="リモート更新後"):
            self.assert_blocked("DEMO-2", "lib/mail/send.txt")


if __name__ == "__main__":
    unittest.main()
