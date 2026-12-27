//! 入口、受入スクリプトの実行、フック登録、建て終わりの判定。
use crate::*;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::sync::LazyLock;

// 配布版と同じ表示をバイナリに含め、リポジトリの外でも単体で使えるようにする。
pub(crate) const HELP: &str = r#"harness: 現在地の確認と統合の判定。標準ライブラリだけ。モデルを呼ばず、Linearには書かない。

  harness status              現在地を出す（セッション開始のフックが --hook を付けて呼ぶ）
  harness check               このセッションで生じた食い違いが残っていれば止める（停止のフックが --hook を付けて呼ぶ）
                              入口の無いところから建てたセッションは、建て終わりの判定が通るまで止める（同じ理由は2回まで）
  harness check --wellformed  建て終わったかを判定する
  harness gate [BASE]         緑だった受入を赤にする変更を通さない（CIが呼ぶ）
  harness accept              accept/ の下の受入を1本ずつ走らせる
  harness setup               フックとCIを登録する

入口。AGENTS.md か CLAUDE.md に置く。無いリポジトリでは、何も出さずに終わる。ブロックに書くのは、この5行だけ。
  ## 進め方
  - Linearプロジェクト: <Linear Project のURL>
  - Linearの叩き方: `<GraphQLのJSONを標準入力で受けて、応答のJSONを返すコマンド>`（直接通信は LINEAR_READ_ONLY_API_KEY）
  - 受入: `<コマンド>`（行ごとに「緑 <Issue ID> 説明」か「赤 <Issue ID> 説明」を出す。ふつうは harness accept）
  - モジュール: <ディレクトリ> = <Milestone>、…、. = つなぎ
  - 確認が要る: <取り消しにくい操作>

受入のファイル。accept/<Issue ID>_<名前>。実行できること。終了コード0が緑。最初のコメント行が説明になる。
追跡されているファイルだけの場所（main の版）で走る。結果は、版ごとに覚える。
フックは HARNESS_TIMEOUT 秒（既定 240）だけ待つ。終わらなければ走らせ続け、終わった結果を次の呼び出しが使う。
手で走らせたときと gate は、終わるまで待つ。1本ごとの上限も HARNESS_TIMEOUT 秒。
同じ置き場にある、Issue ID で始まらないファイル（共有の関数、データ）は、そこにある受入の一部として比べる。

Issue本文の受入。1行。
  受入（自動）: <観測できる結果> <パス>@<commit>   パスは main にあり、その commit の版から変わっていないこと
                受入が置き場の外のファイル（テストなど）を読むなら、それも <パス>@<commit> で所在に並べる
  受入（証拠）: <観測できる結果> <完了時に、リンクか commit>
  受入（人）: <誰が何を確かめるか>
  受入（見直し）: <どのIssueの受入の抜け道を、別の文脈が挙げて直すか> <完了時に、リンクか commit>

check --wellformed が見るもの。
  入口の5行がある。受入コマンドが main の版で走る（自動の受入が1本も無ければ、行は出なくてよい）。Linearに届き、指定したProjectが引ける
  Todo・In Progress・Done のIssueに受入がある。自動なら所在があり、main の出力に行がある
  Todo の受入は赤（着手前から緑なら、何も確かめていない）。Canceled の受入は消してある
  自動の受入を持つ、開いているIssueは、受入（見直し）のIssueを待っている（Blocked by）
  モジュール表のディレクトリがあり、Milestone と1対1
  スキルを置いた側のフックに status と check が登録してある（.agents なら .codex/hooks.json、.claude なら .claude/settings.json）
  GitHub の remote があれば、CIに gate がある。受入（人）のIssueが1本ある
  commit されていない変更が無い。前線（Blocked by の無い、開いているIssue）がある"#;

const KEYS: [&str; 5] = [
    "Linearプロジェクト",
    "Linearの叩き方",
    "受入",
    "モジュール",
    "確認が要る",
];
const HOOKS: [(&str, &str); 2] = [
    (".claude/settings.json", ".claude"),
    (".codex/hooks.json", ".agents"),
];
const EVENTS: [(&str, &str); 2] = [("SessionStart", "status"), ("Stop", "check")];

pub(crate) fn parse_entry(text: &str) -> Option<Value> {
    static START: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^##[ \t]*進め方[ \t]*$").unwrap());
    static END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#{1,2}[ \t]").unwrap());
    static ITEM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^-[ \t]+([^:：]+?)[ \t]*[:：][ \t]*(.+)$").unwrap());

    let mut lines = text.lines();
    lines.find(|line| START.is_match(line))?;
    let mut entry = json!({});
    let mut extra = Vec::new();
    for line in lines.take_while(|line| !END.is_match(line)) {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(item) = ITEM.captures(line) {
            // 以前の版の AGENTS.md からも、比較に使う受入コマンドを読めるようにする。
            let key = match &item[1] {
                "\u{6b63}\u{672c}" => KEYS[0],
                other => other,
            };
            if KEYS.contains(&key) && entry.get(key).is_none() {
                entry[key] = item[2].trim().into();
                continue;
            }
        }
        extra.push(line.trim());
    }
    if s(&entry[KEYS[0]]).is_empty() {
        return None;
    }
    entry["_extra"] = json!(extra);
    Some(entry)
}

pub(crate) fn read_entry(root: &Path) -> Option<Value> {
    ["AGENTS.md", "CLAUDE.md"].iter().find_map(|name| {
        let text = fs::read_to_string(root.join(name)).ok()?;
        let mut entry = parse_entry(&text)?;
        entry["_root"] = json!(root.to_string_lossy());
        Some(entry)
    })
}

pub(crate) fn quoted(value: &str) -> Option<String> {
    static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`]+)`").unwrap());
    Some(QUOTED.captures(value)?[1].trim().to_owned())
}

fn executable(path: &Path) -> bool {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: c_path は access の呼び出し中、有効な NUL 終端パス。
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

fn script_info(path: &Path) -> io::Result<(bool, String)> {
    use std::io::Read;
    let mut header = Vec::new();
    fs::File::open(path)?
        .take(4096 * 4)
        .read_to_end(&mut header)?;
    let shebang = header.starts_with(b"#!");
    let text: String = String::from_utf8_lossy(&header)
        .chars()
        .take(4096)
        .collect();
    for line in text.lines().take(10) {
        let line = line.trim_start();
        if let Some(comment) = ["#", "//", "--"]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix))
        {
            if !comment.is_empty() && !comment.starts_with('!') {
                return Ok((shebang, comment.trim().to_owned()));
            }
        }
    }
    Ok((shebang, String::new()))
}

fn own_hook(command: &str, sub: &str) -> bool {
    static HARNESS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"linear-workflow/harness(?:[\s"';]|$)"#).unwrap());
    static STATUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bstatus\b").unwrap());
    static CHECK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bcheck\b").unwrap());
    HARNESS.is_match(command)
        && if sub == "status" {
            STATUS.is_match(command)
        } else {
            CHECK.is_match(command)
        }
}

pub(crate) fn cmd_accept() -> i32 {
    run_accept(
        Path::new("accept"),
        |cmd| sh(cmd, Path::new("."), timeout(), false),
        |line| println!("{line}"),
    )
}

pub(crate) fn run_accept(
    dir: &Path,
    mut execute: impl FnMut(&str) -> io::Result<(Option<i32>, String, String)>,
    mut emit: impl FnMut(String),
) -> i32 {
    let entries = fs::read_dir(dir).and_then(|entries| {
        entries
            .map(|e| e.map(|e| e.path()))
            .collect::<io::Result<Vec<_>>>()
    });
    let mut paths = match entries {
        Ok(paths) => paths,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !dir.exists() => return 0,
        Err(_) => {
            eprintln!("accept/ を読めない");
            return 1;
        }
    };
    paths.sort();
    let pattern = Regex::new(&format!("^{ID}")).unwrap();
    let mut status = 0;
    for path in paths {
        let name = path.file_name().unwrap().to_string_lossy();
        let Some(id) = pattern.find(&name) else {
            continue;
        };
        if path.is_dir() {
            continue;
        }
        let info = if path.is_file() {
            script_info(&path).ok()
        } else {
            None
        };
        // 同じ ID の補助データは実行しない。スクリプトの実行ビットが消えたら実行失敗とする。
        if !executable(&path) && matches!(info, Some((false, _))) {
            continue;
        }
        let id = id.as_str();
        let result = info.as_ref().and(path.to_str()).map(&mut execute);
        let description = info.map(|(_, title)| title).unwrap_or_default();
        let detail = match result {
            Some(Ok((Some(0), _, _))) => {
                emit(format!("緑 {id} {description}"));
                continue;
            }
            Some(Ok((Some(code), _, _))) => format!("終了コード {code}"),
            Some(Ok((None, _, timeout))) => timeout,
            _ => {
                status = 2;
                "受入を実行できない".to_owned()
            }
        };
        status = status.max(1);
        emit(format!("赤 {id} {description}"));
        emit(format!("    {detail}"));
    }
    status
}

fn github(repo: &Repo) -> bool {
    repo.git(&["remote", "get-url", "origin"])
        .1
        .contains("github.com")
}

fn hook_target(repo: &Repo) -> (String, Option<PathBuf>) {
    let exe = env::current_exe().expect("harness のパスを取得できなかった");
    let exe = exe.canonicalize().unwrap_or(exe);
    let relative = exe.strip_prefix(&repo.root).ok().map(Path::to_owned);
    let path = relative.as_deref().unwrap_or(&exe).to_string_lossy();
    let escaped = path
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        .replace('`', "\\`");
    let prefix = if relative.is_some() {
        "$(git rev-parse --show-toplevel 2>/dev/null)/"
    } else {
        ""
    };
    (format!(r#""{prefix}{escaped}""#), relative)
}

fn hook_command(target: &str, sub: &str) -> String {
    format!(r#"h={target}; [ -x "$h" ] && exec "$h" {sub} --hook; exit 0"#)
}

fn update_hooks(data: &mut Value, target: &str) -> Option<()> {
    let hooks = data
        .as_object_mut()?
        .entry("hooks")
        .or_insert(json!({}))
        .as_object_mut()?;
    for (event, sub) in EVENTS {
        let groups = hooks.entry(event).or_insert(json!([])).as_array_mut()?;
        let command = hook_command(target, sub);
        let mut found = false;
        for group in groups.iter_mut() {
            let Some(items) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                continue;
            };
            for item in items {
                let old = s(&item["command"]);
                if old == command || own_hook(old, sub) {
                    item["command"] = json!(command);
                    found = true;
                }
            }
        }
        if !found {
            groups.push(json!({"hooks": [{"type": "command", "command": command, "timeout": timeout().saturating_add(60)}]}));
        }
    }
    Some(())
}

fn write_file(path: &Path, contents: &str) -> std::io::Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, contents)
}

fn workflow(repo: &Repo, relative: &Path) -> String {
    let branch = if repo.main.is_empty() {
        "main"
    } else {
        repo.main.strip_prefix("origin/").unwrap_or(&repo.main)
    };
    let binary = relative.display();
    format!(
        r#"name: accept
on:
  pull_request:
  push:
    branches: [{branch}]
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
      - run: {binary} gate "${{{{ github.event.pull_request.base.sha || github.event.before }}}}"
"#
    )
}

pub(crate) fn cmd_setup(repo: &Repo) -> i32 {
    let (target, relative) = hook_target(repo);
    let mut failed = false;
    for (name, _) in HOOKS {
        let path = repo.root.join(name);
        let before = if path.exists() {
            load(&path)
        } else {
            json!({})
        };
        let mut data = before.clone();
        if update_hooks(&mut data, &target).is_none() {
            println!("{name} が読めない。手で直してからやり直す");
            return 1;
        }
        if data != before {
            let contents = serde_json::to_string_pretty(&data).unwrap() + "\n";
            if write_file(&path, &contents).is_err() {
                failed = true;
                println!("書けなかった: {name}");
                continue;
            }
        }
        println!("フック: {name}");
    }
    println!("Codex では、このリポジトリを信頼し、フックを確認する操作が初回に要る。済むまで、Codex はフックを黙って走らせない");
    if failed {
        println!("ここには書けない。Codexのサンドボックスは .codex に書けないので、サンドボックスの外で harness setup をもう一度走らせる");
    }
    if github(repo) {
        if let Some(relative) = relative {
            let name = ".github/workflows/accept.yml";
            let path = repo.root.join(name);
            if !path.exists() {
                if write_file(&path, &workflow(repo, &relative)).is_err() {
                    println!("書けなかった: {name}");
                    return 1;
                }
                println!("CI: {name}");
            }
            println!("GitHub で、この検査（gate）を main の必須チェックにする（人の操作）。しなければ、緑だった受入を赤にする変更も、赤いままマージできる");
        } else {
            println!("リポジトリの外の harness なので、CI を作らなかった。リポジトリに置いた harness で setup を走らせる");
        }
    }
    i32::from(failed)
}

pub(crate) fn linear_hint(mut message: String) -> String {
    if env::var_os("CODEX_SANDBOX").is_some()
        || env::var_os("CODEX_SANDBOX_NETWORK_DISABLED").is_some()
    {
        message.push_str("。Codexのサンドボックスの中からは、ふつう届かない（故障ではない）。確かめるなら、サンドボックスの外で走らせる。フックは外で動くので、現在地と停止の門には届いている。建て終わりも、フックが登録してあれば、止まるときに停止のフックが判定する（止められなければ、整っている）");
    }
    message
}

fn closed_at(timestamp: &str) -> Option<f64> {
    // Python 版と同じく、Linear の UTC 時刻を秒まで読む。
    let stamp = CString::new(timestamp.get(..19)?).ok()?;
    // SAFETY: stamp と書式は NUL 終端。tm はここで初期化し strptime と timegm に順に貸す。
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let end = libc::strptime(stamp.as_ptr(), c"%Y-%m-%dT%H:%M:%S".as_ptr(), &mut tm);
        if end.is_null() || *end != 0 {
            return None;
        }
        Some(libc::timegm(&mut tm) as f64)
    }
}

fn built_reviews(repo: &Repo, issues: &[Value]) -> Vec<String> {
    let sessions = repo.sessions();
    let mut faults = Vec::new();
    for review in issues
        .iter()
        .filter(|r| r["kind"] == "見直し" && r["type"] == "completed")
    {
        let waiting: Vec<_> = issues
            .iter()
            .filter(|issue| {
                issue["kind"] == "自動" && array(&issue["waited"]).contains(&review["id"])
            })
            .collect();
        if waiting.iter().any(|issue| issue["type"] != "unstarted") {
            continue;
        }
        let last = waiting
            .iter()
            .flat_map(|issue| array(&issue["anchors"]))
            .filter_map(|anchor| {
                repo.git(&["show", "-s", "--format=%ct", s(&anchor[1])])
                    .1
                    .parse::<u64>()
                    .ok()
            })
            .max();
        let Some(last) = last else { continue };
        let closed = closed_at(s(&review["done_at"])).unwrap_or_else(now);
        if !sessions
            .iter()
            .any(|&started| (last as f64) < started && started <= closed)
        {
            faults.push(format!("{} 受入の見直しが、建てたセッションのうちに閉じている。開き直して、次のセッションに任せる", s(&review["id"])));
        }
    }
    faults
}

fn check_hooks(repo: &Repo, faults: &mut Vec<String>) {
    let (target, _) = hook_target(repo);
    let mut settings = Vec::new();
    for (name, folder) in HOOKS {
        let placed = repo
            .root
            .join(folder)
            .join("skills/linear-workflow/SKILL.md")
            .exists();
        if placed {
            let path = format!("{folder}/skills/linear-workflow/harness");
            let mode = repo.git(&["ls-files", "--stage", "--", &path]).1;
            if !executable(&repo.root.join(&path))
                || mode.split_whitespace().next() != Some("100755")
            {
                faults.push(format!(
                    "{path} の実行ビットが無い。手元と git に実行ビットを記録する"
                ));
            }
        }
        settings.push((name, placed, load(&repo.root.join(name))));
    }

    // 両方に置いたら両方が必要。どちらにも置いていない場合のみ片方でよい。
    let placed_anywhere = settings.iter().any(|(_, placed, _)| *placed);
    for (event, sub) in EVENTS {
        let expected = hook_command(&target, sub);
        let mut registered = false;
        for (name, placed, data) in &settings {
            let has = array(&data["hooks"][event])
                .iter()
                .flat_map(|group| array(&group["hooks"]))
                .any(|item| {
                    let old = s(&item["command"]);
                    old == expected || own_hook(old, sub)
                });
            registered |= has;
            if *placed && !has {
                let hint = if name.starts_with(".codex") {
                    "。Codexのサンドボックスは .codex に書けないので、サンドボックスの外で"
                } else {
                    ""
                };
                faults.push(format!("フックに harness {sub} が登録されていない（{name}）。harness setup を走らせる{hint}"));
            }
        }
        if !placed_anywhere && !registered {
            faults.push(format!(
                "フックに harness {sub} が登録されていない（harness setup）"
            ));
        }
    }
}

fn has_gate(root: &Path) -> bool {
    let gate = Regex::new(r"harness\W+gate").unwrap();
    fs::read_dir(root.join(".github/workflows"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| fs::read(entry.path()).ok())
        .any(|bytes| gate.is_match(&String::from_utf8_lossy(&bytes)))
}

pub(crate) fn wellformed_faults(repo: &Repo, entry: &Value, d: &Value) -> Vec<String> {
    let mut faults = Vec::new();
    for key in KEYS {
        if s(&entry[key]).is_empty() {
            faults.push(format!("入口に「{key}」が無い"));
        }
    }
    if d["accept_pending"] == true {
        faults.push("受入を走らせ続けている。結果が出てから建て終わりを判定する".into());
    }
    if let Some(error) = d["accept_error"].as_str() {
        faults.push(format!("受入を走らせられない: {error}"));
    }
    if let Some(error) = d["linear"].as_str() {
        faults.push(linear_hint(format!("Linearに届かない: {error}（未確認）")));
    }
    faults.extend(
        array(&d["problems"])
            .iter()
            .map(|pair| s(&pair[1]).to_owned()),
    );
    if let Some(issues) = d["issues"].as_array() {
        if array(&d["front"]).is_empty() && array(&d["waiting"]).is_empty() {
            faults.push("前線が無い（受入を持つ、開いているIssueが無い）".into());
        }
        faults.extend(built_reviews(repo, issues));
        if !issues
            .iter()
            .any(|issue| issue["kind"] == "人" && issue["type"] != "canceled")
        {
            faults.push("人が確かめるIssue（受入（人））が無い。仮置きにした基準か、できあがりが意図に合っているかを、人が確かめるIssueを1本立てる".into());
        }
    }
    check_hooks(repo, &mut faults);
    if github(repo) && !has_gate(&repo.root) {
        faults.push("CIに harness gate が無い（harness setup）".into());
    }
    faults
}

pub(crate) fn cmd_wellformed(repo: &Repo, entry: &Value) -> i32 {
    let d = derive(repo, entry, true, None);
    let faults = wellformed_faults(repo, entry, &d);
    if faults.is_empty() {
        println!("整っている\n{}", render(repo, entry, &d));
        0
    } else {
        println!("まだ整っていない");
        for fault in faults {
            println!("  {fault}");
        }
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_keeps_the_first_value_and_names_nested_or_repeated_items() {
        let entry = parse_entry("## 進め方\r\n- Linearプロジェクト： first\r\n- Linearプロジェクト: second\r\n### 例\n- 受入: `run`\n## 終了\n- 無関係: x").unwrap();
        assert_eq!(entry["Linearプロジェクト"], "first");
        assert_eq!(
            entry["_extra"],
            json!(["- Linearプロジェクト: second", "### 例"])
        );
        assert_eq!(quoted(s(&entry["受入"])).as_deref(), Some("run"));
    }

    #[test]
    fn previous_project_label_keeps_the_comparison_command() {
        let entry = parse_entry("## 進め方\n- \u{6b63}\u{672c}: project\n- 受入: `run`").unwrap();
        assert_eq!(entry[KEYS[0]], "project");
        assert_eq!(entry["受入"], "`run`");
    }

    #[test]
    fn setup_is_idempotent_even_before_installation() {
        let target = r#""/build/target/release/harness""#;
        let old = json!({"hooks": [{"command": "npm run harness:check"}]});
        let mut settings = json!({"hooks": {"Stop": [old]}});
        update_hooks(&mut settings, target).unwrap();
        let once = settings.clone();
        update_hooks(&mut settings, target).unwrap();
        assert_eq!(settings, once);
        assert_eq!(array(&settings["hooks"]["Stop"]).len(), 2);
        assert_eq!(settings["hooks"]["Stop"][0], old);
    }

    #[test]
    fn review_uses_utc_seconds() {
        assert_eq!(closed_at("1970-01-01T00:00:01.999Z"), Some(1.0));
        assert_eq!(closed_at(""), None);
    }
}
