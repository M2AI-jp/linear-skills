//! Fetch every page within a single time budget. No partially loaded project is returned.
use super::*;
use std::{collections::HashSet, os::unix::process::ExitStatusExt, time::Instant};

const PROJECT: &str = "query($id:String!,$after:String){project(id:$id){id name status{type name} projectMilestones(first:100,after:$after){nodes{name} pageInfo{hasNextPage endCursor}}}}";
const ISSUES: &str = "query($id:ID!,$after:String){issues(filter:{project:{id:{eq:$id}}},includeArchived:true,first:100,after:$after){
nodes{identifier title description archivedAt completedAt state{name type} projectMilestone{name}
inverseRelations(first:30){nodes{type issue{identifier state{type}}} pageInfo{hasNextPage endCursor}}}
pageInfo{hasNextPage endCursor}}}";
const RELATIONS: &str = "query($id:String!,$after:String!){issue(id:$id){identifier inverseRelations(first:100,after:$after){nodes{type issue{identifier state{type}}} pageInfo{hasNextPage endCursor}}}}";
const API: &str = "https://api.linear.app/graphql";
const FAILED: &str = "Linearがエラーを返した";
const TIMEOUT: &str = "Linear の確認が時間切れになった";
const OVERSIZE: &str = "Linear の応答が大きすぎる";

fn request(key: &str, remaining: Duration) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    ureq::post(API)
        .config()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(remaining))
        .build()
        .header("Authorization", key)
        .header("Content-Type", "application/json")
}

fn http_error(error: ureq::Error) -> &'static str {
    match error {
        ureq::Error::Timeout(_) => TIMEOUT,
        ureq::Error::BodyExceedsLimit(_) => OVERSIZE,
        _ => FAILED,
    }
}

fn response_bytes(mut response: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, &'static str> {
    let headers = response.headers();
    if response.status() != 200 || headers.contains_key("content-range") {
        return Err(FAILED);
    }
    let mut lengths = headers.get_all("content-length").iter();
    let declared = if let Some(value) = lengths.next() {
        if lengths.next().is_some() || headers.contains_key("transfer-encoding") {
            return Err(FAILED);
        }
        let raw = value.to_str().map_err(|_| FAILED)?;
        if !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(FAILED);
        }
        let length = raw.parse::<usize>().map_err(|_| FAILED)?;
        if length > process::MAX_BYTES {
            return Err(OVERSIZE);
        }
        Some(length)
    } else {
        None
    };
    let bytes = response
        .body_mut()
        .with_config()
        .limit(process::MAX_BYTES as u64)
        .read_to_vec()
        .map_err(http_error)?;
    if declared.is_some_and(|n| n != bytes.len()) {
        return Err(FAILED);
    }
    Ok(bytes)
}

fn linear(entry: &Value, query: &str, vars: Value, end: Instant) -> Result<Value, String> {
    if !matches!(query, PROJECT | ISSUES | RELATIONS) {
        return Err(FAILED.into());
    }
    let payload = py_json(&json!({"query":query,"variables":vars}));
    let bytes = if let Some(cmd) = quoted(s(&entry["Linearの叩き方"])).filter(|cmd| !cmd.is_empty())
    {
        let cwd = entry["_root"].as_str().map(Path::new);
        let out =
            process::linear_command(&cmd, cwd, &payload, end).map_err(|e| match e.kind() {
                io::ErrorKind::TimedOut => TIMEOUT,
                io::ErrorKind::FileTooLarge => OVERSIZE,
                _ => FAILED,
            })?;
        if !out.status.success() {
            let rc = out
                .status
                .code()
                .unwrap_or_else(|| -out.status.signal().unwrap_or(1));
            return Err(format!("Linear コマンドが失敗した（終了コード {rc}）"));
        }
        out.stdout
    } else if let Some(key) = env::var("LINEAR_READ_ONLY_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
    {
        let remaining = end.checked_duration_since(Instant::now()).ok_or(TIMEOUT)?;
        let response = request(&key, remaining)
            .send(&payload)
            .map_err(http_error)?;
        response_bytes(response)?
    } else {
        return Err("入口の「Linearの叩き方」に、GraphQLのJSONを標準入力で受けるコマンドを `…` で書く（または LINEAR_READ_ONLY_API_KEY を渡す）".into());
    };
    let mut reply: Value = serde_json::from_slice(&bytes).map_err(|_| FAILED)?;
    if Instant::now() >= end {
        return Err(TIMEOUT.into());
    }
    if !(reply["errors"].is_null() || reply["errors"] == json!([]))
        || reply["data"].as_object().is_none_or(|o| o.is_empty())
    {
        return Err(FAILED.into());
    }
    Ok(reply["data"].take())
}

fn text(field: &Value) -> Result<&str, String> {
    field
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| FAILED.into())
}

// Each connection has its own cursor history. Missing fields are distinct from
// explicit nulls, including the cursor of a connection's final page.
#[derive(Default)]
struct Pages {
    seen: HashSet<String>,
    after: Option<String>,
}

impl Pages {
    fn nodes<'a>(&mut self, page: &'a Value) -> Result<&'a [Value], String> {
        let nodes = page["nodes"].as_array().ok_or(FAILED)?;
        let info = &page["pageInfo"];
        let more = info["hasNextPage"].as_bool().ok_or(FAILED)?;
        let cursor = info.get("endCursor").ok_or(FAILED)?;
        if nodes.is_empty() && (more || self.after.is_some()) {
            return Err(FAILED.into());
        }
        if !cursor.is_null() {
            text(cursor)?;
        }
        self.after = if more {
            let next = text(cursor)?;
            if !self.seen.insert(next.to_string()) {
                return Err(FAILED.into());
            }
            Some(next.to_string())
        } else {
            None
        };
        Ok(nodes)
    }
}

pub(crate) fn fetch(entry: &Value) -> Result<(Value, Vec<Value>), String> {
    let project_path = Regex::new(r"/project/([^/?#\s)>]+)").unwrap();
    let matched = project_path
        .captures(s(&entry["Linearプロジェクト"]))
        .ok_or("入口の「Linearプロジェクト」がLinearのProjectのURLではない")?;
    let slug = matched[1].rsplit('-').next().unwrap();
    let end = process::deadline(Duration::from_secs(60));
    let mut count = 0;
    let mut read = |query: &str, id: &str, pages: &Pages| {
        count += 1;
        if count > 1000
            || id.trim().is_empty()
            || id.chars().count() > 4096
            || pages
                .after
                .as_ref()
                .is_some_and(|c| c.chars().count() > 4096)
        {
            return Err(FAILED.into());
        }
        if Instant::now() >= end {
            return Err(TIMEOUT.into());
        }
        linear(entry, query, json!({"id":id,"after":pages.after}), end)
    };
    let mut milestones = Vec::new();
    let mut pages = Pages::default();
    let mut project = Value::Null;
    loop {
        let data = read(PROJECT, slug, &pages)?;
        let p = data.get("project").ok_or(FAILED)?;
        if p.is_null() {
            return Err("入口の「Linearプロジェクト」のProjectが引けない".into());
        }
        text(&p["status"]["name"])?;
        let identity = json!({"id":text(&p["id"])?,"name":text(&p["name"])?,"status":text(&p["status"]["type"])?});
        if !project.is_null() && project != identity {
            return Err(FAILED.into());
        }
        project = identity;
        for milestone in pages.nodes(&p["projectMilestones"])? {
            milestones.push(text(&milestone["name"])?.to_owned());
        }
        if pages.after.is_none() {
            break;
        }
    }
    let decl = Regex::new(r"(?m)^[ \t]*(?:[-*][ \t]+)?(?:\*\*)?受入\s*[（(]\s*(自動|証拠|人|見直し)\s*[）)](?:\*\*)?\s*[:：]\s*(.*)$").unwrap();
    let mut issues = Vec::new();
    let mut ids = HashSet::new();
    let mut pages = Pages::default();
    loop {
        let data = read(ISSUES, s(&project["id"]), &pages)?;
        for n in pages.nodes(&data["issues"])? {
            let id = text(&n["identifier"])?;
            if !ids.insert(id.to_owned())
                || !matches!(n.get("description"), Some(Value::Null | Value::String(_)))
            {
                return Err(FAILED.into());
            }
            for key in ["archivedAt", "completedAt"] {
                let stamp = n.get(key).ok_or(FAILED)?;
                if !stamp.is_null() {
                    text(stamp)?;
                }
            }
            let milestone = n.get("projectMilestone").ok_or(FAILED)?;
            if !milestone.is_null() {
                text(&milestone["name"])?;
            }
            let parsed = decl.captures(s(&n["description"]));
            let mut waits = Vec::new();
            let mut waited = Vec::new();
            let mut relations = Pages::default();
            let mut page = &n["inverseRelations"];
            let mut next;
            loop {
                for rel in relations.nodes(page)? {
                    let other = text(&rel["issue"]["identifier"])?;
                    let state = text(&rel["issue"]["state"]["type"])?;
                    if text(&rel["type"])? == "blocks" {
                        if OPEN.contains(&state) {
                            waits.push(other.to_owned());
                        }
                        if state != "canceled" {
                            waited.push(other.to_owned());
                        }
                    }
                }
                if relations.after.is_none() {
                    break;
                }
                next = read(RELATIONS, id, &relations)?;
                if next["issue"]["identifier"] != id {
                    return Err(FAILED.into());
                }
                page = &next["issue"]["inverseRelations"];
            }
            waits.sort_unstable();
            issues.push(json!({
                "id":id, "title":text(&n["title"])?, "state":text(&n["state"]["name"])?,
                "type":text(&n["state"]["type"])?, "archived":!n["archivedAt"].is_null(),
                "done_at":n["completedAt"], "milestone":milestone["name"],
                "kind":parsed.as_ref().map(|caps| &caps[1]),
                "decl":parsed.as_ref().map_or("", |caps| caps[2].trim()),
                "waits":waits, "waited":waited
            }));
        }
        if pages.after.is_none() {
            break;
        }
    }
    if Instant::now() >= end {
        return Err(TIMEOUT.into());
    }
    Ok((
        json!({"name":project["name"], "status":project["status"], "milestones":milestones}),
        issues,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_request_uses_only_linear_without_redirects() {
        let req = request("test-only", Duration::from_secs(1));
        assert_eq!(req.uri_ref().unwrap().to_string(), API);
        assert_eq!(req.headers_ref().unwrap()["authorization"], "test-only");
    }

    #[test]
    fn direct_transport_rejects_partial_responses_even_for_valid_json() {
        let body = br#"{"data":{"project":{"id":"p1"}}}"#;
        let response = |status: u16, length: usize| {
            ureq::http::Response::builder()
                .status(status)
                .header("content-length", length)
                .body(ureq::Body::builder().data(body.to_vec()))
                .unwrap()
        };
        assert_eq!(response_bytes(response(200, body.len())).unwrap(), body);
        for code in [206, 302, 403, 500] {
            assert_eq!(response_bytes(response(code, body.len())), Err(FAILED));
        }
        assert_eq!(response_bytes(response(200, body.len() + 1)), Err(FAILED));
        assert_eq!(
            response_bytes(response(200, process::MAX_BYTES + 1)),
            Err(OVERSIZE)
        );
    }

    #[test]
    fn failed_commands_never_report_response_or_stderr() {
        for (command, expected) in [
            (
                "echo RAW_BODY; echo KEY_FRAGMENT >&2; exit 17",
                "Linear コマンドが失敗した（終了コード 17）",
            ),
            ("echo RAW_BODY", FAILED),
            (
                "echo '{\"errors\":[{\"message\":\"RAW_BODY\"}],\"data\":{\"issues\":{}}}'",
                FAILED,
            ),
            ("yes KEY_FRAGMENT >&2", OVERSIZE),
        ] {
            let entry = json!({"Linearの叩き方":format!("`{command}`")});
            let result = linear(
                &entry,
                PROJECT,
                json!({}),
                Instant::now() + Duration::from_secs(5),
            );
            assert_eq!(result.unwrap_err(), expected);
        }
    }

    #[test]
    fn expired_deadline_does_not_launch_another_page() {
        let dir = tempfile::tempdir().unwrap();
        let entry = json!({"Linearの叩き方":"`touch launched`", "_root":dir.path()});
        let end = Instant::now() + Duration::from_millis(100);
        let stalled = json!({"Linearの叩き方":"`sleep 5`"});
        assert_eq!(
            linear(&stalled, PROJECT, json!({}), end).unwrap_err(),
            TIMEOUT
        );
        assert_eq!(linear(&entry, ISSUES, json!({}), end).unwrap_err(), TIMEOUT);
        assert!(!dir.path().join("launched").exists());
        assert!(end.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn every_connection_requires_a_complete_page_and_an_acyclic_cursor() {
        let mut pages = Pages::default();
        let page =
            |cursor| json!({"nodes":[{}],"pageInfo":{"hasNextPage":true,"endCursor":cursor}});
        for c in ["a", "b"] {
            pages.nodes(&page(c)).unwrap();
        }
        for bad in [
            page("a"),
            page(""),
            json!({"nodes":[]}),
            json!({"nodes":[], "pageInfo":{"hasNextPage":false}}),
            json!({"nodes":[], "pageInfo":{"hasNextPage":false, "endCursor":null}}),
            json!({"nodes":[], "pageInfo":{"hasNextPage":true, "endCursor":"c"}}),
        ] {
            assert_eq!(pages.nodes(&bad).unwrap_err(), FAILED);
        }
    }
}
