//! Git と Linear の照合、現在地、停止・統合の門。
use crate::*;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write,
    sync::LazyLock,
    time::Instant,
};

type Problems = Vec<(String, String)>;

pub(crate) const COMPARISON_FAILED: &str = "比較する版を取得できない。受入は未確認";
const DIFF_FAILED: &str = "Git の差分を確認できない。受入は未確認";

fn git_result(repo: &Repo, args: &[&str]) -> Result<String, ()> {
    let (rc, result) = repo.git(args);
    (rc == 0).then_some(result).ok_or(())
}

static ISSUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?:^|[^A-Z0-9])({ID})")).unwrap());
static OWN: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^{ID}")).unwrap());
static ANCHOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([^\s`@（）()「」、]+)@([0-9a-f]{7,})").unwrap());

fn issue_ids(text: &str) -> impl Iterator<Item = &str> {
    ISSUE
        .captures_iter(text)
        .map(|m| m.get(1).unwrap().as_str())
}

fn strings(v: &Value) -> impl Iterator<Item = &str> {
    array(v).iter().filter_map(Value::as_str)
}

fn entries(v: &Value) -> impl Iterator<Item = (&str, &Value)> {
    v.as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.as_str(), v))
}

fn open(issue: &Value) -> bool {
    OPEN.contains(&s(&issue["type"]))
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

// main の外にある仕事の説明と、どこかに仕事があるか。
fn work(repo: &Repo, refs: &str, id: &str) -> Result<(String, bool), ()> {
    let word = Regex::new(&format!("(?i)(^|[^a-z0-9]){}([^0-9]|$)", regex::escape(id))).unwrap();
    let mut named = false;
    for branch in refs.split_whitespace().filter(|name| word.is_match(name)) {
        named = true;
        let ahead = git_result(
            repo,
            &["rev-list", "--count", &format!("{}..{branch}", repo.main)],
        )?;
        if !ahead.is_empty() && ahead != "0" {
            return Ok((format!("ブランチ {branch}（main より {ahead} 先）"), true));
        }
    }
    let pattern = format!("--grep={id}([^0-9]|$)");
    let has_commit = |outside| {
        let mut args = vec!["rev-list", "--branches", "--remotes"];
        if outside {
            args.extend(["--not", repo.main.as_str()]);
        }
        args.extend(["-i", "-E", &pattern, "--max-count=1"]);
        git_result(repo, &args).map(|s| !s.is_empty())
    };
    if has_commit(true)? {
        return Ok(("main に入っていない commit".into(), true));
    }
    Ok((String::new(), named || has_commit(false)?))
}

// git はファイル名をバイト列で返す。改行・不正な UTF-8 も区別して Python の repr と同じ形で表示する。
fn show_path(raw: &[u8]) -> String {
    // Python は ASCII 空白を除いて Unicode カテゴリ C・Z をエスケープする。
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{C}\p{Z}]").unwrap());
    let quote = if raw.contains(&b'\'') && !raw.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut shown = String::new();
    for chunk in raw.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\n' => shown.push_str("\\n"),
                '\t' => shown.push_str("\\t"),
                '\r' => shown.push_str("\\r"),
                c if c == '\\' || c == quote => {
                    shown.push('\\');
                    shown.push(c);
                }
                c if c != ' ' && HIDDEN.is_match(c.encode_utf8(&mut [0; 4])) => {
                    let n = c as u32;
                    match n {
                        0..=255 => write!(shown, "\\x{n:02x}"),
                        256..=65535 => write!(shown, "\\u{n:04x}"),
                        _ => write!(shown, "\\U{n:08x}"),
                    }
                    .unwrap();
                }
                c => shown.push(c),
            }
        }
        for byte in chunk.invalid() {
            write!(shown, "\\udc{byte:02x}").unwrap();
        }
    }
    shown
}

#[test]
fn scope_path_keeps_nonprinting_and_invalid_bytes_distinct() {
    assert_eq!(show_path(b"lib/a\r\n\xc0\xfe"), r"lib/a\r\n\udcc0\udcfe");
    assert_eq!(
        show_path("lib/名 前\u{200b}\u{f0000}".as_bytes()),
        r"lib/名 前\u200b\U000f0000"
    );
}

fn normalize(folder: &str) -> String {
    let mut parts = Vec::new();
    for part in folder.split('/') {
        match part {
            "." | "" => (),
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    let prefix = if folder.starts_with('/') { "/" } else { "" };
    format!("{prefix}{}", parts.join("/"))
}

fn scope_problems(
    repo: &Repo,
    table: &Value,
    issues: &[Value],
    problems: &mut Problems,
) -> Result<(), ()> {
    let owners: HashMap<String, &str> = entries(table)
        .map(|(name, folder)| (normalize(s(folder)), name))
        .filter(|(folder, _)| !folder.is_empty())
        .collect();
    if repo.sha.is_empty() || owners.len() < 2 {
        return Ok(());
    }
    let refs = git_result(
        repo,
        &[
            "for-each-ref",
            &format!("--no-merged={}", repo.sha),
            "--format=%(objectname) %(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    let known: HashMap<_, _> = issues
        .iter()
        .map(|i| (s(&i["id"]), s(&i["milestone"])))
        .collect();
    // ブランチ名からだけ ID を拾う。手元とリモートで同じ先端なら diff は1回。
    let mut tips = json!({});
    for line in refs.lines() {
        let Some((tip, name)) = line.split_once(' ') else {
            continue;
        };
        let skip = if name.starts_with("refs/remotes/") {
            3
        } else {
            2
        };
        let branch = name
            .splitn(skip + 1, '/')
            .last()
            .unwrap_or_default()
            .to_uppercase();
        for id in issue_ids(&branch) {
            if let Some(mine) = known.get(id) {
                if owners.values().any(|owner| owner == mine) {
                    tips[tip][id] = json!(mine);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    for (tip, branch_issues) in entries(&tips) {
        let diff = process::capture(process::clean_command("git").current_dir(&repo.root).args([
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            &format!("{}...{tip}", repo.sha),
            "--",
        ]))
        .map_err(|_| ())?;
        if !diff.status.success() {
            return Err(());
        }
        for raw in diff.stdout.split(|b| *b == 0) {
            // パスの最長一致を取る。lib/mailbox は lib/mail に属さない。
            let owner = raw
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, b)| **b == b'/')
                .find_map(|(n, _)| owners.get(std::str::from_utf8(&raw[..n]).ok()?));
            let Some(owner) = owner else { continue };
            for (id, mine) in entries(branch_issues) {
                let mine = s(mine);
                if *owner != mine && seen.insert((id, raw.to_vec())) {
                    let path = show_path(raw);
                    problems.push((format!("scope:{id}:{path}"), format!("{id}「{mine}」のブランチが「{owner}」の {path} を変えている。変更を戻すか、別のIssueに分ける")));
                }
            }
        }
    }
    Ok(())
}

fn own_folder(path: &str) -> Option<&str> {
    let (folder, file) = path.rsplit_once('/')?;
    (!folder.is_empty() && OWN.is_match(file)).then_some(folder)
}

fn shared(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .and_then(|p| p.strip_prefix('/'))
        .is_some_and(|p| !p.split('/').any(|part| OWN.is_match(part)))
}

fn changed_anchor(
    repo: &Repo,
    path: &str,
    sha: &str,
    moved: &mut HashMap<(String, String), Result<String, ()>>,
) -> Option<String> {
    let version = short(sha);
    if sha != repo.sha && repo.rev(sha).is_empty() {
        return Some(format!("受入の版 {version} がこのリポジトリに無い: {path}"));
    }
    if repo
        .git(&["cat-file", "-e", &format!("{}:{path}", repo.sha)])
        .0
        != 0
    {
        return Some(format!(
            "受入が main から消えた: {path}。戻すか、基準を人が変えたのならIssueの受入を直す"
        ));
    }
    if sha == repo.sha {
        return None;
    }
    let rc = repo.git(&["diff", "--quiet", sha, &repo.sha, "--", path]).0;
    if !matches!(rc, 0 | 1) {
        return Some(DIFF_FAILED.into());
    }
    let (subject, files) = if rc == 1 {
        ("受入", path)
    } else {
        let folder = own_folder(path)?;
        // 同じ版・同じ置き場の補助は一度だけ比較する。
        let names = moved.entry((folder.into(), sha.into())).or_insert_with(|| {
            let changed = git_result(
                repo,
                &[
                    "-c",
                    "core.quotepath=false",
                    "diff",
                    "--no-renames",
                    "--name-only",
                    sha,
                    &repo.sha,
                    "--",
                    folder,
                ],
            )?;
            Ok(changed
                .lines()
                .filter(|n| shared(n, folder))
                .take(3)
                .collect::<Vec<_>>()
                .join("、"))
        });
        let Ok(names) = names else {
            return Some(DIFF_FAILED.into());
        };
        if names.is_empty() {
            return None;
        }
        ("受入と同じ置き場の補助", names.as_str())
    };
    Some(format!("{subject}が、Issueに書いた版（{version}）から変わった: {files}。見直しで直した・基準を人が変えたのなら、所在を新しい commit に書き直して理由をコメントに残す。そうでなければ戻す"))
}

fn tree_changes(repo: &Repo, issues: &[Value], problems: &mut Problems) -> Result<(), ()> {
    if repo.head.is_empty() || repo.sha.is_empty() {
        return Ok(());
    }
    let base = git_result(repo, &["merge-base", "HEAD", &repo.sha])?;
    if base.is_empty() {
        return Err(());
    }
    let anchors: Vec<_> = issues
        .iter()
        .flat_map(|i| {
            array(&i["anchors"])
                .iter()
                .map(move |a| (s(&i["id"]), s(&a[0])))
        })
        .collect();
    if anchors.is_empty() {
        return Ok(());
    }
    let folders: BTreeSet<_> = anchors.iter().filter_map(|(_, p)| own_folder(p)).collect();
    let paths: BTreeSet<_> = anchors
        .iter()
        .map(|(_, p)| *p)
        .chain(folders.iter().copied())
        .collect();
    let mut args = vec![
        "-c",
        "core.quotepath=false",
        "diff",
        "--no-renames",
        "--name-status",
        &base,
        "--",
    ];
    args.extend(paths);
    let changed = git_result(repo, &args)?;
    for line in changed.lines() {
        let Some((status, name)) = line.split_once('\t') else {
            continue;
        };
        let mut claimed = false;
        for (id, path) in &anchors {
            if name == *path
                || name
                    .strip_prefix(path)
                    .is_some_and(|rest| rest.starts_with('/'))
            {
                claimed = true;
                if status.starts_with(['M', 'D']) {
                    problems.push((format!("tree:{id}"),format!("{id} 受入が、このブランチ／作業ツリーで変わっている: {name}。受入は、実装した文脈では変えない")));
                }
            }
        }
        if !claimed && folders.iter().any(|f| shared(name, f)) {
            problems.push((format!("tree:{name}"),format!("受入と同じ置き場の補助が、このブランチ／作業ツリーで変わっている: {name}。受入は、実装した文脈では変えない")));
        }
    }
    Ok(())
}

// 開始時にまだ結果が無かった版にも、現在地と同じ条件を適用する。
fn result_problem(issue: &Value, results: &Value) -> Option<&'static str> {
    let t = s(&issue["type"]);
    let result = &results[s(&issue["id"])];
    if results.is_null() {
        return None;
    }
    if t == "canceled" {
        return (!result.is_null()).then_some("stale");
    }
    if issue["kind"] == "自動" {
        if result.is_null() {
            return requires_acceptance(issue).then_some("noline");
        }
        if result["ok"] == false && t == "completed" {
            return Some("red");
        }
        if result["ok"] == true && open(issue) {
            return Some("green");
        }
    }
    None
}

fn requires_acceptance(issue: &Value) -> bool {
    (open(issue) || issue["archived"] != true) && !matches!(s(&issue["type"]), "triage" | "backlog")
}

fn project_problem(status: &str, issues: &[Value], results: &Value) -> Option<&'static str> {
    let opened = issues.iter().any(open);
    let green = !results.is_null() && entries(results).all(|(_, r)| r["ok"] == true);
    match status {
        "completed" if opened => Some("Project は完了になっているが、開いているIssueがある"),
        "completed" if !results.is_null() && !green => {
            Some("Project は完了になっているが、受入が落ちている")
        }
        "completed" | "canceled" | "" => None,
        _ if !issues.is_empty() && !opened && green => {
            Some("開いているIssueが無く、受入が全部緑。Project を完了にする")
        }
        _ => None,
    }
}

fn evidence(repo: &Repo, decl: &str) -> bool {
    decl.contains("http://")
        || decl.contains("https://")
        || decl
            .split(|c: char| !matches!(c, '0'..='9' | 'a'..='f'))
            .any(|token| {
                (7..=40).contains(&token.len())
                    && (token.bytes().any(|b| b.is_ascii_alphabetic())
                        || !repo.rev(token).is_empty())
            })
}

fn dirty(paths: &[&str], limit: usize) -> String {
    let count = paths.len();
    let listed = paths[..count.min(limit)].join("、");
    let more = if count > limit { " ほか" } else { "" };
    format!("commit されていない変更が {count} 件ある（{listed}{more}）。commit するか、捨てる（Issueの仕事なら、メッセージに Issue ID を入れる）")
}

fn check_issues(
    repo: &Repo,
    issues: &mut [Value],
    results: &Value,
    problems: &mut Problems,
) -> Result<(), ()> {
    let refs = if issues.iter().any(open) {
        git_result(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads",
                "refs/remotes",
            ],
        )?
    } else {
        String::new()
    };
    let reviews: HashSet<_> = issues
        .iter()
        .filter(|i| i["kind"] == "見直し")
        .map(|i| s(&i["id"]).to_owned())
        .collect();
    let mut moved = HashMap::new();

    for i in issues.iter_mut() {
        let id = s(&i["id"]);
        let t = s(&i["type"]);
        let state = s(&i["state"]);
        let kind = s(&i["kind"]);
        let decl = s(&i["decl"]);
        let mut issue_problem = |key: &str, text: String| {
            problems.push((format!("{key}:{id}"), format!("{id} {text}")))
        };
        let result_fault = result_problem(i, results);
        if t == "canceled" {
            if result_fault == Some("stale") {
                issue_problem(
                    "stale",
                    format!("{state} だが、受入が残っている。受入を消す"),
                );
            }
            continue;
        }
        let mut anchors = Vec::new();
        match kind {
            "" if requires_acceptance(i) => issue_problem("noaccept",format!("{state} だが、受入が無い（Issue本文に「受入（自動）: 観測できる結果 パス@commit」。コードで確かめられないなら（証拠）か（人））")),
            "自動" => {
                for m in ANCHOR.captures_iter(decl) {
                    let (path, sha) = (m[1].trim_end_matches('/'), &m[2]);
                    if sha.len() > 40 {continue;}
                    anchors.push(json!([path,sha]));
                    if let Some(msg) = changed_anchor(repo,path,sha,&mut moved) {
                        issue_problem("changed",msg);
                    }
                }
                if anchors.is_empty() && requires_acceptance(i) {
                    issue_problem("noanchor","受入（自動）に所在（パス@commit）が無い".into());
                }
                match result_fault {
                    Some("noline") => {
                        let detail = if t == "completed" { "（成果に到達できない）" } else { "" };
                        issue_problem("noline",format!("{state} だが、main の受入に出てこない{detail}"));
                    }
                    Some("red") => issue_problem("red",format!("{} … {state} なのに受入が落ちている。コードを直すか、Issueを開き直す",s(&i["title"]))),
                    Some("green") => issue_problem("green",format!("受入が main で緑なのに {state}。終わっているなら完了に。着手前から緑なら、受入が何も確かめていない")),
                    _ => (),
                }
                if matches!(t,"unstarted"|"started") && !strings(&i["waited"]).any(|b|reviews.contains(b)) {
                    issue_problem("noreview","受入が、別の文脈に攻めさせるIssueを待っていない（受入（見直し）のIssueを立て、Blocked by を張る）".into());
                }
            }
            "証拠" | "見直し" if t == "completed" && i["archived"] != true && !evidence(repo,decl) => {
                issue_problem("noevidence",format!("{state}（{kind}）だが、証拠のリンクが無い"));
            }
            _ => (),
        }
        if t == "started" && !array(&i["waits"]).is_empty() {
            let waits = strings(&i["waits"]).collect::<Vec<_>>().join("、");
            issue_problem("early", format!("が、{waits} の終わる前に着手されている"));
        }
        let automatic = kind == "自動";
        if open(i) {
            let (place, anywhere) = work(repo, &refs, id)?;
            if t == "started" && automatic && !anywhere {
                issue_problem("nostart", format!("{state} だが、ブランチも commit も無い（ブランチ名か commit に Issue ID を入れる）"));
            } else if t != "started" && !place.is_empty() {
                issue_problem(
                    "moved",
                    format!("{place}があるのに {state} のまま。着手中にする"),
                );
            }
            i["where"] = Value::String(place);
        }
        if automatic {
            i["anchors"] = Value::Array(anchors);
        }
    }
    let known: HashSet<_> = issues.iter().map(|i| s(&i["id"])).collect();
    let orphan: BTreeSet<_> = entries(results)
        .map(|(id, _)| id)
        .filter(|id| !known.contains(id))
        .collect();
    for id in orphan {
        problems.push((
            format!("orphan:{id}"),
            format!("{id} 受入の出力にあるが、このProjectにIssueが無い"),
        ));
    }
    Ok(())
}

fn modules(repo: &Repo, entry: &Value, project: &Value, problems: &mut Problems) -> Value {
    let mut table = json!({});
    for pair in s(&entry["モジュール"]).split(['、', ',']) {
        let Some((folder, name)) = pair.split_once('=') else {
            continue;
        };
        let [folder, name] = [folder, name].map(|part| part.trim_matches([' ', '`', '　']));
        table[name] = json!(folder);
        if !repo.root.join(folder).is_dir() {
            problems.push((
                format!("module:{folder}"),
                format!("入口のモジュール {folder} が無い"),
            ));
        }
        if !strings(&project["milestones"]).any(|n| n == name) {
            problems.push((
                format!("module:{name}"),
                format!("入口の Milestone「{name}」がProjectに無い"),
            ));
        }
    }
    for name in strings(&project["milestones"]) {
        if table[name].is_null() {
            problems.push((
                format!("module:{name}"),
                format!("Milestone「{name}」に対応するディレクトリが入口に無い"),
            ));
        }
    }
    table
}

pub(crate) fn derive(repo: &Repo, entry: &Value, fresh: bool, wait: Option<Duration>) -> Value {
    let mut acc = if repo.sha.is_empty() {
        json!({"error":"commit がまだ無い"})
    } else {
        accept_at(repo, &repo.sha, fresh, wait)
    };
    let mut d = json!({
        "problems": [], "front": [], "waiting": [], "backlog": 0, "linear": null, "issues": null,
        "accept_error": acc["error"], "accept_pending": acc["pending"] == true,
    });
    d["results"] = acc["results"].take();

    let (project, mut issues) = match fetch(entry) {
        Ok(data) => data,
        Err(e) => {
            d["linear"] = Value::String(e);
            return d;
        }
    };
    let mut problems = Vec::new();
    let extra = strings(&entry["_extra"])
        .take(3)
        .collect::<Vec<_>>()
        .join(" ／ ");
    if !extra.is_empty() {
        problems.push(("entry".into(),format!("入口の「進め方」に、5項目以外の行がある: {extra}。入口には、次のセッションでも成り立つことだけを書く")));
    }
    let issue_check = check_issues(repo, &mut issues, &d["results"], &mut problems);
    let paths = repo.loose();
    let loose = paths.as_ref().map(Vec::as_slice).unwrap_or_default();
    if !loose.is_empty() {
        let listed = loose.iter().map(String::as_str).collect::<Vec<_>>();
        problems.push(("dirty".into(), dirty(&listed, 3)));
    }
    let diff = tree_changes(repo, &issues, &mut problems);
    let table = modules(repo, entry, &project, &mut problems);
    let scope = scope_problems(repo, &table, &issues, &mut problems);
    if issue_check.is_err() || diff.is_err() || paths.is_err() || scope.is_err() {
        problems.push(("diff".into(), DIFF_FAILED.into()));
    }
    if project["status"] == "completed" || problems.is_empty() {
        if let Some(msg) = project_problem(s(&project["status"]), &issues, &d["results"]) {
            problems.push(("project".into(), msg.into()));
        }
    }

    let mut backlog = 0;
    for i in issues.iter().filter(|i| open(i)) {
        if matches!(s(&i["type"]), "triage" | "backlog") {
            backlog += 1;
        } else {
            let group = if array(&i["waits"]).is_empty() {
                "front"
            } else {
                "waiting"
            };
            d[group].as_array_mut().unwrap().push(i.clone());
        }
    }
    d["backlog"] = json!(backlog);
    d["loose"] = json!(loose);
    d["problems"] = json!(problems);
    d["issues"] = Value::Array(issues);
    d["project"] = project;
    d
}

// main の第1親の並びで初めて ID が出た commit の、第1親の受入を調べる。
fn green_before(repo: &Repo, d: &mut Value, deadline: Option<Instant>) {
    let mut done: HashSet<_> = array(&d["issues"])
        .iter()
        .filter(|i| i["type"] == "completed" && i["archived"] != true)
        .map(|i| s(&i["id"]))
        .collect();
    if done.is_empty() || repo.sha.is_empty() {
        return;
    }
    let (rc, log) = repo.git(&[
        "log",
        "--first-parent",
        "--reverse",
        "--no-show-signature",
        "-z",
        "--format=%P%x00%B",
        &repo.sha,
    ]);
    if rc != 0 {
        d["problems"]
            .as_array_mut()
            .unwrap()
            .push(json!(["diff", DIFF_FAILED]));
        return;
    }
    let mut fields = log.split('\0');
    let mut versions = json!({});
    while let (Some(parents), Some(message)) = (fields.next(), fields.next()) {
        let parent = parents.split(' ').next().unwrap_or_default();
        for id in issue_ids(&message.to_uppercase()) {
            if done.remove(id)
                && parent.len() == repo.sha.len()
                && parent.bytes().all(|b| b.is_ascii_hexdigit())
            {
                if versions[parent].is_null() {
                    versions[parent] = json!([]);
                }
                versions[parent].as_array_mut().unwrap().push(json!(id));
            }
        }
        if done.is_empty() {
            break;
        }
    }
    let mut pending = 0;
    for (sha, ids) in entries(&versions) {
        let wait = deadline.map(|until| until.saturating_duration_since(Instant::now()));
        let acc = accept_at(repo, sha, false, wait);
        if acc["pending"] == true || acc["error"].is_string() && acc["absent"] != true {
            pending += 1;
            continue;
        }
        for id in strings(ids) {
            if acc["results"][id]["ok"] == true {
                let message = format!(
                    "{id} 受入が実装の前（{}）から緑。実装を確かめられるか見直す",
                    short(sha)
                );
                d["problems"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!([format!("before:{id}"), message]));
            }
        }
    }
    d["before_pending"] = json!(pending);
}

pub(crate) fn render(repo: &Repo, entry: &Value, d: &Value) -> String {
    let main = if repo.main.is_empty() {
        "?"
    } else {
        &repo.main
    };
    let mut out = vec![format!("現在地（基準 {main}@{}）", short(&repo.sha))];
    if !repo.head.is_empty() && repo.head != repo.sha {
        let name = repo.git(&["rev-parse", "--abbrev-ref", "HEAD"]).1;
        let ahead = repo
            .git(&["rev-list", "--count", &format!("{}..HEAD", repo.sha)])
            .1;
        out.push(format!(
            "いま  {name}@{}（main より {ahead} 先）",
            short(&repo.head)
        ));
    }
    let results = &d["results"];
    if d["accept_pending"] == true {
        out.push(format!(
            "受入  走らせ続けている（{} 秒では終わらなかった。終わった結果は、次の呼び出しが使う）",
            timeout()
        ));
    } else if results.is_null() {
        out.push(format!(
            "受入  走らせられなかった: {}",
            s(&d["accept_error"])
        ));
    } else {
        let opened: HashSet<_> = array(&d["issues"])
            .iter()
            .filter(|i| open(i))
            .map(|i| s(&i["id"]))
            .collect();
        let (mut green, mut red, mut todo) = (0, 0, 0);
        for (id, r) in entries(results) {
            if r["ok"] == true {
                green += 1;
            } else if opened.contains(id) {
                todo += 1;
            } else {
                red += 1;
            }
        }
        let mut counts = format!("受入  緑 {green} ／ 赤 {red}");
        if !d["issues"].is_null() {
            counts.push_str(&format!(" ／ 未実装 {todo}"));
        }
        out.push(counts);
    }
    if let Some(error) = d["linear"].as_str() {
        out.push(linear_hint(format!("Linear  届かない: {error}（未確認）")));
    } else {
        let mut front: Vec<_> = array(&d["front"]).iter().collect();
        front.sort_by_key(|i| i["type"] != "started");
        for (n, i) in front.iter().take(12).enumerate() {
            let prefix = if n == 0 { "前線  " } else { "      " };
            let mut extra = s(&i["state"]).to_owned();
            if let Some(place) = i["where"].as_str().filter(|v| !v.is_empty()) {
                extra.push('、');
                extra.push_str(place);
            }
            out.push(format!(
                "{prefix}{} {}（{extra}）",
                s(&i["id"]),
                s(&i["title"])
            ));
        }
        if front.len() > 12 {
            out.push(format!("      ほか {} 件", front.len() - 12));
        } else if front.is_empty() {
            out.push("前線  なし".into());
        }
        for (n, i) in array(&d["waiting"]).iter().take(12).enumerate() {
            let prefix = if n == 0 { "待ち  " } else { "      " };
            let waits = strings(&i["waits"]).collect::<Vec<_>>().join("、");
            out.push(format!(
                "{prefix}{} {}（{waits} 待ち）",
                s(&i["id"]),
                s(&i["title"])
            ));
        }
        if d["backlog"] != 0 {
            out.push(format!("Backlog  {} 件（受入はまだ無い）", d["backlog"]));
        }
        let pending = d["before_pending"].as_u64().unwrap_or_default();
        if pending > 0 {
            out.push(format!(
                "実装前の受入  {pending} 版が未確認。次の status で続きを確認する"
            ));
        }
        if !array(&d["problems"]).is_empty() {
            out.push("食い違い".into());
            out.extend(
                array(&d["problems"])
                    .iter()
                    .map(|p| format!("  {}", s(&p[1]))),
            );
            out.push(format!("  直し方は {} の「引き直す」", guide(repo)));
        } else if pending == 0 && results.is_object() {
            out.push("食い違い  なし".into());
        }
    }
    if let Some(check) = entry["確認が要る"].as_str().filter(|v| !v.is_empty()) {
        out.push(format!("確認が要る  {check}"));
    }
    out.join("\n")
}

fn keys(d: &Value) -> Vec<&str> {
    let mut keys: Vec<_> = array(&d["problems"]).iter().map(|p| s(&p[0])).collect();
    keys.sort_unstable();
    keys
}

fn baseline(repo: &Repo, d: &Value) -> Value {
    let unknown = d["results"].is_null();
    let mut start = vec![];
    let mut reviews_done = vec![];
    for i in array(&d["issues"]) {
        if unknown {
            start.push(
                json!({"id":i["id"],"type":i["type"],"kind":i["kind"],"archived":i["archived"]}),
            );
        }
        if i["kind"] == "見直し" && i["type"] == "completed" {
            reviews_done.push(&i["id"]);
        }
    }
    json!({"keys":keys(d), "loose":d["loose"], "blocks":{}, "started":now(), "head":repo.head,
           "accept_sha":repo.sha, "accept_unknown":unknown, "accept_start":start,
           "project_start":d["project"]["status"], "reviews_done":reviews_done})
}

// セッション開始時に結果がまだ無かった場合、当時の版と当時の Issue で既存の食い違いを補う。
fn absorb_results(repo: &Repo, path: &Path, state: &mut Value) -> io::Result<()> {
    if state["building"] == true || state["accept_unknown"] != true {
        return Ok(());
    }
    let name = format!("{}.json", s(&state["accept_sha"]));
    let Some(cached) = repo
        .places()
        .into_iter()
        .map(|p| load(&p.join("accept").join(&name)))
        .find(|hit| hit["results"].is_object())
    else {
        return Ok(());
    };
    let issues = array(&state["accept_start"]);
    let results = &cached["results"];
    let mut keys: BTreeSet<_> = strings(&state["keys"]).map(str::to_owned).collect();
    for i in issues {
        if let Some(key) = result_problem(i, results) {
            keys.insert(format!("{key}:{}", s(&i["id"])));
        }
    }
    for (id, _) in entries(results) {
        if !issues.iter().any(|i| i["id"] == id) {
            keys.insert(format!("orphan:{id}"));
        }
    }
    if project_problem(s(&state["project_start"]), issues, results).is_some() {
        keys.insert("project".into());
    }
    state["keys"] = json!(keys);
    state["accept_unknown"] = json!(false);
    save(path, state)
}

fn self_reviews(repo: &Repo, d: &mut Value, state: &Value) {
    let start = s(&state["head"]);
    if start.is_empty() {
        return;
    }
    let issues = array(&d["issues"]);
    let mut added = Vec::new();
    for r in issues {
        let id = s(&r["id"]);
        if r["kind"] != "見直し"
            || r["type"] != "completed"
            || strings(&state["reviews_done"]).any(|v| v == id)
        {
            continue;
        }
        let mine: Vec<_> = issues
            .iter()
            .filter(|i| {
                i["kind"] == "自動"
                    && strings(&i["waited"]).any(|v| v == id)
                    && array(&i["anchors"]).iter().any(|a| {
                        repo.git(&["cat-file", "-e", &format!("{start}:{}", s(&a[0]))])
                            .0
                            != 0
                    })
            })
            .map(|i| s(&i["id"]))
            .collect();
        if !mine.is_empty() {
            let text = format!("{id} 受入を書いたセッションが、その見直しを閉じている（{}）。見直しを開き直して、別のセッションに任せる",mine.join("、"));
            added.push(json!([format!("selfreview:{id}"), text]));
        }
    }
    d["problems"].as_array_mut().unwrap().extend(added);
}

fn hook_wait(hook: &Value) -> Option<Duration> {
    (!s(&hook["hook_event_name"]).is_empty()).then(|| {
        let desired = Duration::from_secs(timeout());
        process::hook_remaining().unwrap_or(desired).min(desired)
    })
}

pub(crate) fn cmd_status(repo: &Repo, entry: &Value, hook: &Value, fresh: bool) -> i32 {
    let wait = hook_wait(hook);
    let deadline = wait.map(process::deadline);
    let mut d = derive(repo, entry, fresh, wait);
    let before = array(&d["problems"]).len();
    green_before(repo, &mut d, deadline);
    if d["project"]["status"] != "completed"
        && (array(&d["problems"]).len() != before || d["before_pending"].as_u64().unwrap_or(0) > 0)
    {
        d["problems"].as_array_mut().unwrap().retain(|p| p[0] != "project");
    }
    let mut text = render(repo, entry, &d);
    if let Some(path) = session_file(repo, hook).filter(|_| d["linear"].is_null()) {
        let updated = session_lock(&path).and_then(|_guard| {
            if path.exists() {
                return absorb_results(repo, &path, &mut load(&path));
            }
            save(&path, &baseline(repo, &d))?;
            if let Ok(folder) = fs::read_dir(path.parent().unwrap()) {
                for file in folder.flatten() {
                    let age = file
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok());
                    if age.is_some_and(|a| a > Duration::from_secs(14 * 86400)) {
                        let _ = fs::remove_file(file.path());
                    }
                }
            }
            Ok(())
        });
        if updated.is_err() {
            text.push('\n');
            text.push_str(SESSION_FAILED);
        }
    }
    if wait.is_some() {
        println!(
            "{}",
            py_json(
                &json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":text}})
            )
        );
    } else {
        println!("{text}");
    }
    0
}

fn new_problems(d: &Value, state: &Value) -> Problems {
    let known: HashSet<_> = strings(&state["keys"]).collect();
    let mut problems: Problems = array(&d["problems"])
        .iter()
        .filter_map(|p| {
            let key = s(&p[0]);
            if known.contains(key) || key == "dirty" && state["loose"].is_array() {
                return None;
            }
            Some((key.to_owned(), s(&p[1]).to_owned()))
        })
        .collect();
    if state["loose"].is_array() {
        let before: HashSet<_> = strings(&state["loose"]).collect();
        let own: Vec<_> = strings(&d["loose"])
            .filter(|p| !before.contains(p))
            .collect();
        if !own.is_empty() {
            problems.push((format!("dirty:{}", own.join("\0")), dirty(&own, 10)));
        }
    }
    problems
}

pub(crate) fn cmd_check(repo: &Repo, entry: &Value, hook: &Value) -> i32 {
    let wait = hook_wait(hook);
    let mut d = derive(repo, entry, false, wait);
    let as_hook = wait.is_some();
    if let Some(error) = d["linear"].as_str() {
        if as_hook {
            let msg = linear_hint(format!(
                "harness: Linearに届かないので、状態を確かめずに通した（{error}）（未確認）"
            ));
            println!("{}", py_json(&json!({"systemMessage":msg})));
        } else {
            println!(
                "{}",
                linear_hint(format!("Linearに届かない: {error}（未確認）"))
            );
        }
        return 0;
    }
    let path = session_file(repo, hook);
    if as_hook && path.is_none() {
        return 0;
    }
    let mut state = Value::Null;
    let Ok(_guard) = path.as_deref().map(session_lock).transpose() else {
        return session_error();
    };
    if let Some(path) = &path {
        state = load(path);
        if !state.is_object() {
            if save(path, &baseline(repo, &d)).is_err() {
                return session_error();
            }
            return 0;
        }
        if absorb_results(repo, path, &mut state).is_err() {
            return session_error();
        }
        self_reviews(repo, &mut d, &state);
    }
    let building = state["building"] == true;
    let new = if building {
        let faults = wellformed_faults(repo, entry, &d);
        if faults.is_empty() {
            state["building"] = json!(false);
            state["keys"] = json!(keys(&d));
            state["blocks"] = json!({});
            if save(path.as_ref().unwrap(), &state).is_err() {
                return session_error();
            }
            return 0;
        }
        faults
            .into_iter()
            .map(|text| (format!("build:{text}"), text))
            .collect()
    } else {
        new_problems(&d, &state)
    };
    if new.is_empty() {
        if !d["results"].is_object() {
            if as_hook {
                println!("{}", py_json(&json!({"systemMessage": "受入は未確認"})));
            } else {
                println!("受入は未確認");
            }
        }
        return 0;
    }
    let lines = new
        .iter()
        .map(|(_, t)| format!("  {t}"))
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(path) = path {
        let mut keys: Vec<_> = new.iter().map(|(key, _)| key.as_str()).collect();
        keys.sort_unstable();
        let hash = digest(&keys.join("\n"));
        let count = state["blocks"][&hash].as_u64().unwrap_or_default();
        if count >= 2 {
            let msg =
                format!("harness: 同じ理由で2回止めたので通した。食い違いは残っている\n{lines}");
            println!("{}", py_json(&json!({"systemMessage":msg})));
            return 0;
        }
        state["blocks"][&hash] = json!(count + 1);
        if save(&path, &state).is_err() {
            return session_error();
        }
    }
    let intro = if building {
        "まだ整っていない。建て終わりの判定で名指しされたものを直す。"
    } else {
        "止める前に、このセッションで生じた食い違いを直す。"
    };
    let reason = format!(
        "{intro}\n{lines}\n手順は {} の「引き直す」。同じ理由で止めるのは2回まで。",
        guide(repo)
    );
    if as_hook {
        println!("{}", py_json(&json!({"decision":"block","reason":reason})));
        return 0;
    }
    println!("{reason}");
    1
}

// コマンド自体が書き換えられても、基準のコマンドでこの版を走らせる。
// 結果を通常の受入キャッシュに混ぜないため一時クローンを使う。
fn gate_run(repo: &Repo, start: &str) -> Result<Value, String> {
    let command = acceptance_command(repo, start)?;
    let current = acceptance_command(repo, &repo.head)?;
    if command == current {
        return Ok(accept_at(repo, &repo.head, true, None));
    }
    println!("入口の受入コマンドが、基準の版と違う");
    let tree = repo
        .store()
        .and_then(|store| tempfile::tempdir_in(store).ok())
        .ok_or("受入を走らせる場所が無い")?;
    let after = accept_run(repo, &repo.head, Some(&command), tree.path());
    if let Some(error) = after["error"].as_str() {
        return Err(error.to_owned());
    }
    Ok(after)
}

pub(crate) fn initial_push(base: &str) -> bool {
    matches!(base.len(), 40 | 64) && base.bytes().all(|b| b == b'0')
}

// 比較元を取得できない場合と、最初の commit に親が存在しない場合を分ける。
fn comparison_start(repo: &Repo, base: &str) -> Result<Option<String>, ()> {
    if repo.head.is_empty() {
        return Err(());
    }
    let target = if initial_push(base) && repo.sha.is_empty() {
        repo.head.clone()
    } else if base.is_empty() || initial_push(base) {
        repo.sha.clone()
    } else {
        repo.rev(base)
    };
    if target.is_empty() {
        return Err(());
    }
    let start = git_result(repo, &["merge-base", &target, "HEAD"])?;
    if start.is_empty() {
        return Err(());
    }
    if start != repo.head {
        return Ok(Some(start));
    }
    parent_or_initial(repo)
}

pub(crate) fn parent_or_initial(repo: &Repo) -> Result<Option<String>, ()> {
    let parent = repo.rev("HEAD~1");
    if !parent.is_empty() {
        return Ok(Some(parent));
    }
    if git_result(repo, &["rev-parse", "--is-shallow-repository"])? == "false"
        && git_result(repo, &["rev-list", "--parents", "-n1", "HEAD"])? == repo.head
    {
        Ok(None)
    } else {
        Err(())
    }
}

pub(crate) fn cmd_gate(repo: &Repo, base: &str) -> i32 {
    let start = match comparison_start(repo, base) {
        Ok(Some(start)) => start,
        Ok(None) => {
            println!("初回のため比較する版が無い");
            return 0;
        }
        Err(()) => {
            println!("{COMPARISON_FAILED}");
            return 1;
        }
    };
    let baseline = accept_at(repo, &start, false, None);
    if baseline["absent"] != true
        && (baseline["error"].is_string() || !baseline["results"].is_object())
    {
        println!(
            "基準の版の受入を走らせられなかった: {}",
            baseline["error"].as_str().unwrap_or("未確認")
        );
        return 1;
    }
    let before = &baseline["results"];
    if entries(before).next().is_none() {
        let error = baseline["error"]
            .as_str()
            .unwrap_or("受入コマンドが正常に終わり、結果の行が無い");
        println!("基準の版に受入が無い（{error}）。通す");
        return 0;
    }
    let after = match gate_run(repo, &start) {
        Ok(after) => after,
        Err(error) => {
            println!("基準の版の受入コマンドで、この版を走らせられなかった: {error}");
            return 1;
        }
    };
    if after["error"].is_string() || !after["results"].is_object() {
        println!(
            "受入を走らせられなかった: {}",
            after["error"].as_str().unwrap_or("未確認")
        );
        return 1;
    }
    let now = &after["results"];
    let green: BTreeSet<_> = entries(before)
        .filter(|(_, r)| r["ok"] == true)
        .map(|(id, _)| id)
        .collect();
    let mut broken = false;
    for id in green.iter().copied().filter(|id| now[*id]["ok"] != true) {
        broken = true;
        let change = if now[id].is_null() {
            "消えた"
        } else {
            "赤になった"
        };
        println!("{id} {} … 緑だった受入が{change}", s(&before[id]["text"]));
    }
    let mut red: Vec<_> = entries(now)
        .filter(|(_, r)| r["ok"] != true)
        .map(|(id, _)| id)
        .collect();
    red.sort_unstable();
    let listed = if red.is_empty() {
        String::new()
    } else {
        format!("（{}）", red.join("、"))
    };
    println!(
        "この版の受入  緑 {} ／ 赤 {}{listed}",
        entries(now).count() - red.len(),
        red.len()
    );
    for id in red {
        println!("  赤 {id} {}", s(&now[id]["text"]));
    }
    if broken {
        return 1;
    }
    println!("緑だった受入 {} 本は緑のまま", green.len());
    0
}
