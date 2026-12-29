"""一時 Git に両版を別々に置き、標準出力・標準エラーをバイト単位で、終了コードを数値で比較する。

python3 experiments/rust-harness/tests/parity.py          # 全件
python3 experiments/rust-harness/tests/parity.py 22 39   # 番号指定で再現
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

EXPERIMENT = Path(__file__).resolve().parents[1]
ROOT = EXPERIMENT.parents[1]
PYTHON = ROOT / "skills/linear-workflow/harness"
RUST = Path(os.environ.get("CARGO_TARGET_DIR", EXPERIMENT / "target")).resolve() / "release/harness"
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "tests"))
from test_harness import World, issue, page

ENTRY = """## 進め方
- Linearプロジェクト: https://linear.app/demo/project/demo-local
- Linearの叩き方: `python3 ../fake_linear.py ../linear.json`
- 受入: `harness accept`
- モジュール: app = 予約
- 確認が要る: 公開
"""
HUMAN = issue("DEMO-8", "unstarted", "受入（人）: 依頼者が確かめる")
REVIEW = issue("DEMO-0", "completed", "受入（見直し）: 確認した https://example.org/review")
START, STOP = "SessionStart", "Stop"
NO_STORE = {"CODEX_SANDBOX": "1", "HARNESS_STORE": os.devnull}
HOOKS = (".claude/settings.json", ".codex/hooks.json", ".github/workflows/accept.yml")
CASES = []


class Scenario(World):
    """既存テストの World とモックを共用する。ハッシュ・案内パスまで揃うよう入力を固定する。"""

    @property
    def env(self):
        env = {"HOME": self.dir, "TMPDIR": self.dir, "LC_ALL": "C.UTF-8",
               "PATH": f"{self.repo}/skills/linear-workflow" + os.pathsep + os.environ["PATH"],
               "GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1"}
        for role in ("AUTHOR", "COMMITTER"):
            env[f"GIT_{role}_NAME"] = "test"
            env[f"GIT_{role}_EMAIL"] = "test@example.org"
            env[f"GIT_{role}_DATE"] = "2025-01-01T00:00:00Z"
        return env

    def install(self, binary):
        self.outputs = []
        self.root = Path(self.repo)
        self.binary = self.root / "skills/linear-workflow/harness"
        self.binary.parent.mkdir(parents=True)
        shutil.copy(binary, self.binary)
        # 実行物は履歴に混ぜない。追跡ファイルだけのクローンからも PATH で同じ版を呼ぶ。
        self.write(".git/info/exclude", "/skills/linear-workflow/harness\n")
        self.write("AGENTS.md", ENTRY)
        self.linear([])

    def git(self, *args, rc=0):
        p = subprocess.run(["git", *args], cwd=self.repo, env=self.env, capture_output=True, text=True)
        if p.returncode != rc:
            raise AssertionError((args, p.returncode, p.stderr))
        return p.stdout.strip()

    def run(self, command, *expected, rc=0, hook=None, env=None):
        args = command.split()
        stdin = b""
        if hook:
            args.append("--hook")
            stdin = json.dumps({"hook_event_name": hook, "session_id": "demo/1"}).encode()
        p = subprocess.run([self.binary, *args], cwd=self.repo, env={**self.env, **(env or {})},
                           input=stdin, capture_output=True, timeout=30)
        self.outputs.append((args, p.returncode, p.stdout, p.stderr))
        if b"PRIVATE-CANARY" in p.stdout + p.stderr:
            raise AssertionError("テスト用の秘密文字列が出力された")
        if p.returncode != rc or any(s.encode() not in p.stdout for s in expected):
            raise AssertionError(f"{args} 期待値 {rc} {expected!r}, 実際 {p.returncode}\n"
                                 + (p.stdout + p.stderr).decode(errors="backslashreplace"))
        if command == "setup":
            for name in HOOKS:
                path = self.root / name
                self.outputs.append((name, path.read_bytes() if path.is_file() else None))
        return p.stdout

    def scripted(self, responses, *expected):
        """返信を順に返し、両版の問い合わせ本文と変数も比較する。"""
        transcript = Path(self.dir, "requests")
        transcript.write_text("")
        Path(self.fixture).write_text(json.dumps(responses))
        Path(self.dir, "fake_linear.py").write_text("""
import json, pathlib, sys
log = pathlib.Path(sys.argv[1]).with_name("requests")
index = len(log.read_text().splitlines())
with log.open("a") as f:
    print(json.dumps(json.load(sys.stdin), sort_keys=True), file=f)
print(json.dumps(json.loads(pathlib.Path(sys.argv[1]).read_text())[index]))
""")
        out = self.run("status", *expected)
        requests = [json.loads(line) for line in transcript.read_text().splitlines()]
        assert len(requests) == len(responses), "送信回数が違う"
        self.outputs.append(("requests", requests))
        return out, requests

    def auto_issue(self, sha, state="completed", blocked_by=(), ident="DEMO-1"):
        return issue(ident, state, self.auto(ident, sha), blocked_by=blocked_by)

    def one(self, ok=True):
        self.accept("DEMO-1", ok)
        sha = self.commit("基準")
        self.linear([self.auto_issue(sha), HUMAN])
        return sha


def case(fn):
    CASES.append(fn)
    return fn


@case
def shape(w):
    w.run("", "harness check --wellformed", "受入（見直し）")


@case
def unknown_command(w):
    w.run("unknown", "harness setup", rc=2)


@case
def no_entry(w):
    w.write("AGENTS.md", "## 進め方\n- 受入: `true`\n")
    w.commit()
    start = w.run("status", hook=START)
    assert start == b""
    w.run("check --wellformed", "入口が無い", rc=1)
    w.write("AGENTS.md", ENTRY)
    w.commit()
    w.run("check", "建て終わりの判定で名指しされたものを直す", hook=STOP)


@case
def claude_fallback(w):
    w.write("AGENTS.md", "# 別の指示\n")
    w.write("CLAUDE.md", ENTRY.replace(": ", "： ") + "## 別の見出し\n対象外\n")
    w.one()
    w.run("status", "食い違い  なし", "確認が要る  公開")


@case
def extra_and_duplicate(w):
    w.write("AGENTS.md", ENTRY + "- 確認が要る: 追加\n1回だけの指示\n")
    w.commit()
    w.run("check", "5項目以外の行がある", "追加 ／ 1回だけの指示", rc=1)


@case
def missing_fields(w):
    w.write("AGENTS.md", ENTRY.split("- モジュール")[0])
    w.commit()
    w.run("check --wellformed", "入口に「モジュール」が無い", "入口に「確認が要る」が無い", rc=1)


@case
def invalid_settings(w):
    w.write(".claude/settings.json", "{")
    w.run("setup", ".claude/settings.json が読めない", rc=1)


@case
def setup_idempotent(w):
    w.git("remote", "add", "origin", "https://github.com/example/demo.git")
    w.write(".claude/settings.json", '{"hooks":{"Stop":[{"hooks":[{"command":"echo other"}]}]}}')
    w.run("setup", "CI: .github/workflows/accept.yml")
    w.commit()
    w.run("setup", "フック: .codex/hooks.json")
    assert w.git("status", "--porcelain") == ""
    assert "echo other" in (w.root / HOOKS[0]).read_text()


@case
def setup_cannot_write(w):
    w.write(".codex", "ファイルのため、配下に書き込めない")
    w.run("setup", "書けなかった: .codex/hooks.json", rc=1)


@case
def wellformed(w):
    w.run("setup")
    w.one()
    w.run("check --wellformed", "整っている", "食い違い  なし")


@case
def missing_human(w):
    w.run("setup")
    sha = w.one()
    w.linear([w.auto_issue(sha)], status="completed")
    w.run("check --wellformed", "人が確かめるIssue", "前線が無い", rc=1)


@case
def accept_diagnostics(w):
    w.accept("DEMO-2")
    w.write("accept/helper", "#!/bin/sh\nexit 1\n", True)
    w.write("accept/DEMO-3_skip", "実行不可")
    w.write("accept/DEMO-10_bad", "#!/bin/sh\n# バイト列\nseq 20\necho PRIVATE-CANARY >&2\nexit 1\n", True)
    w.run("accept", "赤 DEMO-10 バイト列", "    終了コード 1", "緑 DEMO-2", rc=1)


@case
def accept_timeout(w):
    w.write("accept/DEMO-1_slow", "#!/bin/sh\n# 時間切れ\nsleep 8 &\nwait\n", True)
    w.run("accept", "赤 DEMO-1 時間切れ", "1 秒で終わらなかった", rc=1, env={"HARNESS_TIMEOUT": "1"})


@case
def front_waiting_and_backlog(w):
    w.accept("DEMO-2", False)
    sha = w.one()
    w.linear([w.auto_issue(sha), w.auto_issue(sha, "unstarted", {"DEMO-0": "completed"}, "DEMO-2"),
              issue("DEMO-3", "unstarted", "受入（人）: 確認", blocked_by=["DEMO-2"]),
              issue("DEMO-4", "backlog"), REVIEW])
    w.run("status --fresh", "前線  DEMO-2", "待ち  DEMO-3", "Backlog  1 件", "食い違い  なし")


@case
def offline_sandbox(w):
    w.one()
    w.linear([], down=True)
    env = {"CODEX_SANDBOX_NETWORK_DISABLED": "1"}
    out = w.run("status", "Linear コマンドが失敗した（終了コード 1）", "サンドボックスの外", "未確認", env=env)
    assert b"network down" not in out and "食い違い  なし".encode() not in out
    w.run("check", "状態を確かめずに通した", env=env, hook=STOP)


@case
def paginated_issues(w):
    w.commit()
    w.linear([issue(f"DEMO-{n}", "unstarted", "受入（人）: 確認") for n in range(1, 15)])
    Path(w.dir, "fake_linear.py").write_text("""
import json, sys
request = json.load(sys.stdin)
data = json.load(open(sys.argv[1]))
if "project(" in request["query"]:
    assert request["variables"]["id"] == "local"
    result = {"project": data["project"]}
else:
    after = request["variables"]["after"]
    assert after in (None, "next")
    result = {"issues": {"nodes": data["issues"][5:] if after else data["issues"][:5],
                         "pageInfo": {"hasNextPage": not after, "endCursor": "next"}}}
print(json.dumps({"data": result}))
""")
    w.run("status", "ほか 2 件", "DEMO-12")


@case
def sandbox_no_store(w):
    w.one()
    w.run("status", "受入を走らせる場所が無い", "前線  DEMO-8", env=NO_STORE)
    assert not (w.root / ".git/harness").exists()
    assert w.git("status", "--porcelain") == ""
    w.write("new", "未追跡")
    stop = w.run("check", env=NO_STORE, hook=STOP)
    assert stop == b""


@case
def sandbox_reads_hook_cache(w):
    w.one()
    w.run("status", "緑 1", hook=START)
    w.run("status", "緑 1", env=NO_STORE)
    w.write("app/main.txt", "次の版")
    w.commit()
    w.run("status", "受入を走らせる場所が無い", env=NO_STORE)


@case
def done_red(w):
    w.one(False)
    w.run("status", "Done なのに受入が落ちている")


@case
def done_missing(w):
    w.one()
    (w.root / "accept/DEMO-1_check").unlink()
    w.commit()
    w.run("status", "受入が main から消えた", "Done だが、main の受入に出てこない")


@case
def evidence_date(w):
    w.commit()
    w.linear([issue("DEMO-1", "completed", "受入（証拠）: 20251231")])
    w.run("status", "Done（証拠）だが、証拠のリンクが無い")


@case
def green_before_merge(w):
    parent = w.one()
    w.git("checkout", "-qb", "feature")
    w.write("app/main.txt", "実装")
    w.commit("機能")
    w.git("checkout", "-q", "main")
    w.git("merge", "--no-ff", "feature", "-m", "DEMO-1 実装を取り込む")
    w.run("status", f"受入が実装の前（{parent[:7]}）から緑")


@case
def changed_anchor(w):
    sha = w.one()
    w.accept("DEMO-1", False)
    w.commit()
    w.run("status", f"受入が、Issueに書いた版（{sha[:7]}）から変わった")


@case
def invalid_and_absent_anchor(w):
    w.commit()
    w.linear([w.auto_issue("badcafe"), issue("DEMO-2", "unstarted", "受入（自動）: 確認")])
    w.run("status", "受入の版 badcafe がこのリポジトリに無い", "所在（パス@commit）が無い")


@case
def branch_rewrites_acceptance(w):
    w.one()
    w.git("checkout", "-qb", "feature")
    w.accept("DEMO-1", False)
    w.commit()
    w.run("check", "受入が、このブランチ／作業ツリーで変わっている", rc=1)


@case
def helper_modified(w):
    w.write("accept/lib/data", "before")
    w.one()
    w.write("accept/lib/data", "after")
    w.commit()
    w.run("status", "同じ置き場の補助が、Issueに書いた版", "accept/lib/data")


@case
def helper_replaced(w):
    w.write("accept/old", "before")
    w.one()
    (w.root / "accept/old").rename(w.root / "accept/new")
    w.commit()
    w.run("status", "同じ置き場の補助", "accept/new、accept/old")


@case
def staged_helper(w):
    w.one()
    w.write("accept/補助", "new")
    w.git("add", "accept/補助")
    w.run("check", "補助が、このブランチ／作業ツリーで変わっている: accept/補助", rc=1)


@case
def in_progress_without_work(w):
    sha = w.one(False)
    w.linear([w.auto_issue(sha, "started", {"DEMO-0": "completed"}), REVIEW])
    w.run("status", "In Progress だが、ブランチも commit も無い")


@case
def todo_branch(w):
    w.one()
    w.git("checkout", "-qb", "team/demo-8-start")
    w.write("app/new", "work")
    w.commit()
    w.run("status", "ブランチ team/demo-8-start（main より 1 先）があるのに Todo のまま")


@case
def todo_commit(w):
    w.one()
    w.git("checkout", "-qb", "topic")
    w.write("app/new", "work")
    w.commit("DEMO-8 開始")
    w.run("status", "main に入っていない commitがあるのに Todo のまま")


@case
def green_open(w):
    sha = w.one()
    w.linear([w.auto_issue(sha, "unstarted", {"DEMO-0": "completed"}), REVIEW])
    w.run("status", "受入が main で緑なのに Todo")


@case
def todo_without_declaration(w):
    w.commit()
    w.linear([issue("DEMO-3", "unstarted", "例は受入（人）: 確認")])
    w.run("status", "Todo だが、受入が無い")


@case
def canceled_and_orphan(w):
    w.accept("DEMO-2")
    w.one()
    w.linear([issue("DEMO-1", "canceled")])
    w.run("status", "Canceled だが、受入が残っている", "DEMO-2 受入の出力にあるが、このProjectにIssueが無い")


@case
def missing_review(w):
    sha = w.one(False)
    w.linear([w.auto_issue(sha, "unstarted")])
    w.run("check", "別の文脈に攻めさせるIssueを待っていない", rc=1)


@case
def started_too_early(w):
    sha = w.one(False)
    w.git("branch", "demo-1-start")
    w.linear([w.auto_issue(sha, "started", ["DEMO-0"]), issue("DEMO-0", "unstarted", "受入（見直し）: 確認")])
    w.run("status", "DEMO-0 の終わる前に着手されている")


@case
def module_mismatch(w):
    w.write("AGENTS.md", ENTRY.replace("app = 予約", "lib = 共通"))
    w.one()
    w.run("status", "モジュール lib が無い", "Milestone「共通」がProjectに無い", "Milestone「予約」に対応するディレクトリ")


@case
def project_mismatch(w):
    sha = w.one()
    w.linear([w.auto_issue(sha), HUMAN], status="completed")
    w.run("status", "Project は完了になっているが、開いているIssueがある")
    w.linear([w.auto_issue(sha)])
    w.run("status", "Project を完了にする")


@case
def foreign_nested_module(w):
    w.write("AGENTS.md", ENTRY.replace("app = 予約", "app = 予約、app/mail = 通知"))
    w.write("app/mail/送信", "v1")
    w.one()
    data = json.loads(Path(w.fixture).read_text())
    data["project"]["projectMilestones"]["nodes"].append({"name": "通知"})
    Path(w.fixture).write_text(json.dumps(data))
    w.git("checkout", "-qb", "topic/demo-8")
    w.write("app/mail/送信", "v2")
    w.git("update-ref", "refs/remotes/origin/demo-8", w.commit())
    w.git("checkout", "-q", "main")
    output = w.run("status", "DEMO-8「予約」のブランチが「通知」の app/mail/送信 を変えている")
    assert output.count("app/mail/送信".encode()) == 1


@case
def merge_conflict(w):
    w.one()
    w.git("checkout", "-qb", "topic")
    w.write("app/main.txt", "feature")
    w.commit()
    w.git("checkout", "-q", "main")
    w.write("app/main.txt", "main")
    w.commit()
    w.git("merge", "topic", rc=1)
    assert w.git("status", "--porcelain") == "UU app/main.txt"
    w.run("check", "commit されていない変更が 1 件ある（app/main.txt）", rc=1)


@case
def stop_breaker(w):
    w.one()
    w.write("old", "old")
    w.run("status", "1 件ある（old）", hook=START)
    stop = w.run("check", hook=STOP)
    assert stop == b""
    w.write("new", "new")
    for _ in range(2):
        w.run("check", '"decision": "block"', "1 件ある（new）", hook=STOP)
    w.run("check", "同じ理由で2回止めたので通した", hook=STOP)


@case
def self_review(w):
    w.commit()
    w.linear([HUMAN])
    w.run("status", "食い違い  なし", hook=START)
    sha = w.one(False)
    w.linear([w.auto_issue(sha, "unstarted", {"DEMO-0": "completed"}), REVIEW, HUMAN])
    w.run("check", "受入を書いたセッションが、その見直しを閉じている（DEMO-1）", hook=STOP)


@case
def built_review(w):
    w.run("setup")
    sha = w.one(False)
    pending = w.auto_issue(sha, "unstarted", {"DEMO-0": "completed"})
    w.linear([pending, REVIEW, HUMAN])
    w.run("check --wellformed", "見直しの完了時刻を確認できません", rc=1)
    w.linear([pending, {**REVIEW, "completedAt": "2027-01-01T00:00:00.500Z"}, HUMAN])
    w.run("check --wellformed", "受入の見直しが、建てたセッションのうちに閉じている", rc=1)


@case
def gate_regression(w):
    base = w.one()
    w.write("accept/DEMO-1_again", "#!/bin/sh\n# 重複\necho 'red DEMO-99 tail'\nexit 1\n", True)
    w.commit()
    out = w.run(f"gate {base}", "緑だった受入が赤になった", "赤 1（DEMO-1）", rc=1)
    assert b"DEMO-99" not in out


@case
def gate_disappeared(w):
    w.one()
    (w.root / "accept/DEMO-1_check").unlink()
    w.commit()
    w.run("gate", "緑だった受入が消えた", rc=1)


@case
def gate_new_red_allowed(w):
    w.one()
    w.accept("DEMO-2", False)
    w.commit()
    w.run("gate " + "0" * 40, "赤 1（DEMO-2）", "緑だった受入 1 本は緑のまま")


@case
def gate_command_changed(w):
    w.one()
    w.accept("DEMO-1", False)
    w.write("AGENTS.md", ENTRY.replace("harness accept", "echo green DEMO-1"))
    w.commit()
    w.run("gate", "入口の受入コマンドが、基準の版と違う", "緑だった受入が赤になった", rc=1)


@case
def gate_empty_baseline(w):
    w.commit()
    w.one()
    w.run("gate", "基準の版に受入が無い", "正常に終わり、結果の行が無い")


@case
def gate_cannot_run_baseline(w):
    w.one()
    w.write("app/main.txt", "v2")
    w.commit()
    w.run("gate", "基準の版の受入を走らせられなかった", "受入を走らせる場所が無い", env=NO_STORE, rc=1)


@case
def main_moves_during_hook(w):
    w.write("AGENTS.md", ENTRY.replace("harness accept", "HARNESS_TIMEOUT=30 harness accept"))
    w.write("accept/DEMO-1_check", "#!/bin/sh\n# 遅い受入\nsleep 12\n", True)
    old = w.commit()
    w.linear([w.auto_issue(old), HUMAN])
    w.run("status", "走らせ続けている", hook=START, env={"HARNESS_TIMEOUT": "1"})
    w.one()
    w.run("status", "緑 1", "食い違い  なし")
    assert not list((w.root / ".git/harness/accept").glob(old + ".*"))


def project_page(cursor=None, name="予約"):
    return {"data": {"project": {"id": "p1", "name": "デモ", "status": {"type": "started", "name": "Started"},
                                 "projectMilestones": page([{"name": name}], cursor)}}}


@case
def paginated_milestones_and_dependencies(w):
    w.commit()
    first = issue("DEMO-1", "unstarted", "受入（人）: 確認",
                  blocked_by={f"DEMO-{n}": "completed" for n in range(10, 40)})
    first["inverseRelations"]["pageInfo"] = {"hasNextPage": True, "endCursor": "r2"}
    last = issue("DEMO-1", "unstarted", blocked_by=["DEMO-8"])["inverseRelations"]
    replies = [project_page("m2"), project_page(name="連携"),
               {"data": {"issues": page([first], "i2")}},
               {"data": {"issue": {"identifier": "DEMO-1", "inverseRelations": last}}},
               {"data": {"issues": page([HUMAN])}}]
    _, requests = w.scripted(replies, "Milestone「連携」", "待ち  DEMO-1 題 DEMO-1（DEMO-8 待ち）", "前線  DEMO-8")
    assert [r["variables"] for r in requests] == [
        {"id": "local", "after": None}, {"id": "local", "after": "m2"},
        {"id": "p1", "after": None}, {"id": "DEMO-1", "after": "r2"}, {"id": "p1", "after": "i2"}]
    assert all(set(r) == {"query", "variables"} and r["query"].startswith("query") for r in requests)


@case
def cyclic_cursor(w):
    w.commit()
    replies = [project_page()]
    for n, cursor in enumerate(["a", "b", "a"], 1):
        replies.append({"data": {"issues": page([issue(f"DEMO-{n}", "unstarted")], cursor)}})
    out, _ = w.scripted(replies, "Linearがエラーを返した", "未確認")
    assert "食い違い  なし".encode() not in out and b"DEMO-" not in out


@case
def incomplete_linear_result(w):
    w.commit()
    partial = issue("DEMO-1", "unstarted")
    del partial["inverseRelations"]["pageInfo"]
    for reply in [{"data": {"issues": {"nodes": []}}},
                  {"data": {"issues": page([partial])}},
                  {"data": {"issues": page([HUMAN])}, "errors": [{"message": "PRIVATE-CANARY"}]}]:
        out, _ = w.scripted([project_page(), reply], "Linearがエラーを返した", "未確認")
        assert "食い違い  なし".encode() not in out and b"DEMO-" not in out


@case
def linear_command_diagnostics(w):
    w.one()
    Path(w.dir, "fake_linear.py").write_text("""
import sys
print("PRIVATE-CANARY")
sys.exit("PRIVATE-CANARY")
""")
    w.run("status", "Linear コマンドが失敗した（終了コード 1）", "未確認", hook=START)
    w.run("check", "未確認", hook=STOP)
    w.run("check --wellformed", "未確認", rc=1)
    Path(w.dir, "fake_linear.py").write_text('print("PRIVATE-CANARY")')
    w.run("status", "Linearがエラーを返した", "未確認")


@case
def child_environment(w):
    w.write("accept/DEMO-1_check", '#!/bin/sh\n[ -z "$PRIVATE_TOKEN$AWS_SECRET_ACCESS_KEY" ]\n', True)
    sha = w.commit()
    w.linear([w.auto_issue(sha), HUMAN])
    fake = Path(w.dir, "fake_linear.py")
    fake.write_text("import os\nassert not {'PRIVATE_TOKEN', 'AWS_SECRET_ACCESS_KEY'} & os.environ.keys()\n"
                    + fake.read_text())
    env = {"PRIVATE_TOKEN": "PRIVATE-CANARY", "AWS_SECRET_ACCESS_KEY": "PRIVATE-CANARY"}
    w.run("accept", "緑 DEMO-1", env=env)
    w.run("status", "緑 1", "食い違い  なし", env=env)


@case
def missing_comparison(w):
    w.one()
    w.run("gate " + "0" * 40, "初回のため比較する版が無い")
    for base in ["missing-ref", "0000000"]:
        out = w.run(f"gate {base}", "比較する版を取得できない", "未確認", rc=1)
        assert "通す".encode() not in out


@case
def failed_baseline_command(w):
    w.write("AGENTS.md", ENTRY.replace("harness accept", "echo PRIVATE-CANARY >&2; exit 3"))
    base = w.commit()
    w.write("AGENTS.md", ENTRY)
    w.one()
    out = w.run(f"gate {base}", "受入コマンドが失敗した（終了コード 3）", rc=1)
    assert "通す".encode() not in out


@case
def shared_hook_deadline(w):
    w.one()
    w.run("status", "食い違い  なし")  # 受入の初回実行を計測から外す。
    fake = Path(w.dir, "fake_linear.py")
    fake.write_text("import time\ntime.sleep(1.25)\n" + fake.read_text())
    out = w.run("status", "未確認", hook=START, env={"HARNESS_HOOK_TIMEOUT": "2"})
    assert "食い違い  なし".encode() not in out and "時間".encode() in out


@case
def cannot_execute_acceptance(w):
    w.write("accept/DEMO-1_check", "#!/bin/sh\n# 実行ビットが無い\nexit 0\n")
    w.accept("DEMO-2")
    w.run("accept", "赤 DEMO-1 実行ビットが無い", "受入を実行できない", "緑 DEMO-2", rc=2)


@case
def oversized_linear_output(w):
    w.one()
    Path(w.dir, "fake_linear.py").write_text('print("PRIVATE-CANARY" + "x" * (8 << 20))')
    w.run("status", "Linear の応答が大きすぎる", "未確認")


def exercise(fn, binary):
    w = Scenario()
    try:
        w.install(binary)
        fn(w)
        if not w.outputs:
            raise AssertionError("実行結果が無い")
        return w.outputs
    finally:
        w.close()


def compare(fn, binary):
    def show(record):
        return tuple(x.decode(errors="backslashreplace") if isinstance(x, bytes) else x for x in record)

    reference = exercise(fn, PYTHON)
    actual = exercise(fn, binary)
    if reference != actual:
        for left, right in zip(reference, actual):
            if left != right:
                raise AssertionError(f"Python {show(left)!r}\nRust   {show(right)!r}")
        raise AssertionError(f"出力件数 Python {len(reference)}, Rust {len(actual)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", type=int, nargs="*", help="シナリオ番号（省略時は全件）")
    parser.add_argument("--rust", type=Path, default=RUST)
    args = parser.parse_args()
    if not args.rust.is_file():
        parser.error(f"先に cargo build --release を実行してください ({args.rust})")
    if len(CASES) != 60:
        parser.error(f"シナリオ数が60ではありません ({len(CASES)})")
    selected = sorted(set(args.cases)) or range(1, len(CASES) + 1)
    failures = []
    for n in selected:
        if not 1 <= n <= len(CASES):
            parser.error(f"シナリオ番号が範囲外です ({n})")
        fn = CASES[n - 1]
        try:
            compare(fn, args.rust)
        except (AssertionError, OSError, subprocess.SubprocessError) as error:
            failures.append(n)
            print(f"FAIL {n:02} {fn.__name__}\n{error!s}", flush=True)
        else:
            print(f"PASS {n:02} {fn.__name__}", flush=True)
    print(f"実行 {len(selected)} 件、指定外 {len(CASES) - len(selected)} 件、"
          f"一致 {len(selected) - len(failures)} 件、不一致 {failures}")
    return int(bool(failures))


if __name__ == "__main__":
    sys.exit(main())
