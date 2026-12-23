//! Read the same projection of Linear for status and the stop hook.
use super::*;

const PROJECT: &str =
    "query($id:String!){project(id:$id){id name status{type name} projectMilestones{nodes{name}}}}";
const ISSUES: &str = "query($id:ID!,$after:String){issues(filter:{project:{id:{eq:$id}}},includeArchived:true,first:100,after:$after){
nodes{identifier title description archivedAt completedAt state{name type} projectMilestone{name}
inverseRelations(first:30){nodes{type issue{identifier state{type}}}}}
pageInfo{hasNextPage endCursor}}}";
const API: &str = "https://api.linear.app/graphql";
const FAILED: &str = "Linearがエラーを返した";

fn request(key: &str) -> ureq::RequestBuilder<ureq::typestate::WithBody> {
    ureq::post(API)
        .config()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .header("Authorization", key)
        .header("Content-Type", "application/json")
}

fn linear(entry: &Value, query: &str, vars: Value) -> Result<Value, String> {
    let payload = py_json(&json!({"query":query,"variables":vars}));
    let out = if let Some(cmd) = quoted(s(&entry["Linearの叩き方"])).filter(|cmd| !cmd.is_empty())
    {
        let (rc, stdout, stderr) =
            sh(&cmd, None, 60, Some(&payload), false, false).map_err(|e| e.to_string())?;
        if rc != Some(0) {
            let message = [last_line(&stderr), last_line(&stdout)]
                .into_iter()
                .find(|line| !line.is_empty())
                .unwrap_or_else(|| "コマンドが失敗した".into());
            return Err(message);
        }
        stdout
    } else if let Some(key) = env::var("LINEAR_API_KEY").ok().filter(|k| !k.is_empty()) {
        // Never include headers, key material or response bodies in diagnostics.
        request(&key)
            .send(&payload)
            .and_then(|mut r| r.body_mut().read_to_string())
            .map_err(|_| FAILED.to_owned())?
    } else {
        return Err("入口の「Linearの叩き方」に、GraphQLのJSONを標準入力で受けるコマンドを `…` で書く（または LINEAR_API_KEY を渡す）".into());
    };
    let mut reply: Value = serde_json::from_str(&out).map_err(|e| {
        let message = e.to_string();
        if e.is_eof() && out.trim().is_empty() || message.starts_with("expected value") {
            let line = e.line().max(1);
            let col = e.column().max(1);
            let offset = out
                .split_inclusive('\n')
                .take(line - 1)
                .map(|s| s.chars().count())
                .sum::<usize>()
                + col
                - 1;
            format!("Expecting value: line {line} column {col} (char {offset})")
        } else {
            message
        }
    })?;
    if !(reply["errors"].is_null() || reply["errors"] == json!([]))
        || !reply["data"].as_object().is_some_and(|o| !o.is_empty())
    {
        return Err(FAILED.into());
    }
    Ok(reply["data"].take())
}

pub(crate) fn fetch(entry: &Value) -> Result<(Value, Vec<Value>), String> {
    let project_path = Regex::new(r"/project/([^/?#\s)>]+)").unwrap();
    let matched = project_path
        .captures(s(&entry["正本"]))
        .ok_or("入口の「正本」がLinearのProjectのURLではない")?;
    let id = matched[1].rsplit('-').next().unwrap();
    let project = &linear(entry, PROJECT, json!({"id":id}))?["project"];
    if project.as_object().is_none_or(|v| v.is_empty()) {
        return Err("入口の「正本」のProjectが引けない".into());
    }
    let decl = Regex::new(r"(?m)^[ \t]*(?:[-*][ \t]+)?(?:\*\*)?受入\s*[（(]\s*(自動|証拠|人|見直し)\s*[）)](?:\*\*)?\s*[:：]\s*(.*)$").unwrap();
    let mut issues = Vec::new();
    let mut after = Value::Null;
    loop {
        let data = linear(entry, ISSUES, json!({"id":project["id"],"after":after}))?;
        let page = &data["issues"];
        for n in page["nodes"].as_array().ok_or(FAILED)? {
            let parsed = decl.captures(s(&n["description"]));
            let mut waits = Vec::new();
            let mut waited = Vec::new();
            for rel in array(&n["inverseRelations"]["nodes"]) {
                if rel["type"] != "blocks" {
                    continue;
                }
                let issue = &rel["issue"];
                let state = s(&issue["state"]["type"]);
                let id = s(&issue["identifier"]);
                if OPEN.contains(&state) {
                    waits.push(id);
                }
                if state != "canceled" {
                    waited.push(id);
                }
            }
            waits.sort_unstable();
            issues.push(json!({
                "id":n["identifier"], "title":n["title"], "state":n["state"]["name"],
                "type":n["state"]["type"], "archived":!s(&n["archivedAt"]).is_empty(),
                "done_at":n["completedAt"], "milestone":n["projectMilestone"]["name"],
                "kind":parsed.as_ref().map(|caps| &caps[1]),
                "decl":parsed.as_ref().map_or("", |caps| &caps[2]),
                "waits":waits, "waited":waited
            }));
        }
        if page["pageInfo"]["hasNextPage"] != true {
            break;
        }
        let end = &page["pageInfo"]["endCursor"];
        if end.is_null() || end == &after {
            return Err(FAILED.into());
        }
        after = end.clone();
    }
    let milestones = array(&project["projectMilestones"]["nodes"])
        .iter()
        .map(|x| &x["name"])
        .collect::<Vec<_>>();
    Ok((
        json!({"name":project["name"], "status":project["status"]["type"], "milestones":milestones}),
        issues,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_request_uses_only_linear_without_redirects() {
        let req = request("test-only");
        assert_eq!(req.uri_ref().unwrap().to_string(), API);
        assert_eq!(req.headers_ref().unwrap()["authorization"], "test-only");
    }
}
