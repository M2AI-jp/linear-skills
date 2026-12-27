//! Opt-in, read-only comparison of tests. Never execute a modified test to
//! decide whether it was weakened or print its contents in diagnostics.
use crate::{Repo, ID};
use regex::Regex;
use std::{fs, sync::LazyLock};

fn test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    lower.split('/').any(|part| {
        matches!(
            part,
            "accept" | "test" | "tests" | "__tests__" | "spec" | "specs"
        )
    }) || name.starts_with("test_")
        || name.starts_with("test.")
        || name.starts_with("tests.")
        || name.starts_with("spec.")
        || ["_test.", ".test.", "_tests.", ".tests.", "_spec.", ".spec."]
            .iter()
            .any(|suffix| name.contains(suffix))
        || path.rsplit('/').next().unwrap_or(path).contains("Test.")
}

fn is_accept_script(path: &str) -> bool {
    static ACCEPT_ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!("^accept/{ID}")).unwrap());
    ACCEPT_ID.is_match(path)
}

fn is_rust_path(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("rs"))
}

fn raw_string_hashes(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut i = start;
    if bytes.get(i) == Some(&b'b') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    (bytes.get(i) == Some(&b'"')).then_some((hashes, i + 1))
}

/// Strip comments and string/char literals while preserving newlines and Rust `'a` lifetimes.
fn has_block_comments(path: &str) -> bool {
    // シェルや Python の `dir/*` をコメントの開始と読むと、以降の行を見失う。
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "rs" | "js"
                | "mjs"
                | "cjs"
                | "jsx"
                | "ts"
                | "tsx"
                | "java"
                | "kt"
                | "go"
                | "c"
                | "h"
                | "cc"
                | "cpp"
                | "hpp"
                | "cs"
                | "swift"
                | "php"
                | "scala"
                | "dart"
        )
    })
}

fn strip_comments_and_strings(rust: bool, blocks: bool, text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            out.push('\n');
            i += 1;
            continue;
        }
        // Line comments: `//` everywhere, `#` in non-Rust (except `#[` attributes).
        if (b == b'/' && bytes.get(i + 1) == Some(&b'/'))
            || (!rust && b == b'#' && bytes.get(i + 1) != Some(&b'['))
        {
            out.push(' ');
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comments `/* ... */` (nested in Rust, non-nested otherwise).
        if blocks && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            out.push(' ');
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if rust && bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            continue;
        }
        // Rust raw string literals: `r"..."`, `r#"..."#`, `br#"..."#`.
        if rust {
            let prev_ident =
                i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_ident {
                if let Some((hashes, after_quote)) = raw_string_hashes(bytes, i) {
                    out.push(' ');
                    i = after_quote;
                    while i < bytes.len() {
                        if bytes[i] == b'\n' {
                            out.push('\n');
                            i += 1;
                        } else if bytes[i] == b'"'
                            && bytes
                                .get(i + 1..i + 1 + hashes)
                                .is_some_and(|s| s.iter().all(|c| *c == b'#'))
                        {
                            i += 1 + hashes;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                    continue;
                }
            }
        }
        // Python triple-quoted strings `"""..."""` or `'''...'''`.
        if !rust
            && (b == b'"' || b == b'\'')
            && bytes.get(i + 1) == Some(&b)
            && bytes.get(i + 2) == Some(&b)
        {
            out.push(' ');
            i += 3;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    out.push('\n');
                    i += 1;
                } else if bytes[i] == b'\\' {
                    if bytes.get(i + 1) == Some(&b'\n') {
                        out.push('\n');
                    }
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b
                    && bytes.get(i + 1) == Some(&b)
                    && bytes.get(i + 2) == Some(&b)
                {
                    i += 3;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Double-quoted strings `"..."`.
        if b == b'"' {
            out.push(' ');
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\n' {
                    out.push('\n');
                    i += 1;
                    if !rust {
                        break;
                    }
                } else if bytes[i] == b'\\' {
                    if bytes.get(i + 1) == Some(&b'\n') {
                        out.push('\n');
                    }
                    i = (i + 2).min(bytes.len());
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Single-quoted literals: in Rust only consume real char literals `'c'` or `'\...'`, never `'lifetime`.
        if b == b'\'' {
            if rust {
                if bytes.get(i + 1) == Some(&b'\\') {
                    // エスケープされた1文字（i + 2）の後ろから、閉じる引用符を探す。
                    let end = bytes.len().min(i + 13);
                    let close = (i + 3..end).find(|&j| matches!(bytes[j], b'\'' | b'\n'));
                    if let Some(j) = close.filter(|&j| bytes[j] == b'\'') {
                        out.push(' ');
                        i = j + 1;
                        continue;
                    }
                } else if let Some(ch) = text[i + 1..].chars().next() {
                    let next = i + 1 + ch.len_utf8();
                    if ch != '\n' && bytes.get(next) == Some(&b'\'') {
                        out.push(' ');
                        i = next + 1;
                        continue;
                    }
                }
            } else {
                out.push(' ');
                i += 1;
                while i < bytes.len() && bytes[i] != b'\n' {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'\'' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[derive(Default)]
struct Counts {
    tests: usize,
    ignored: usize,
    skipped: usize,
    assertions: usize,
}

fn scan(path: &str, text: &str) -> Counts {
    static INLINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"#\[\s*(?:cfg\s*\(\s*test\b|(?:\w+::)*(?:test|rstest|test_case|proptest)\b|ignore\b|should_panic\b)",
        )
        .unwrap()
    });
    static TEST_DECL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"#\[\s*(?:\w+::)*(?:test|rstest|test_case|proptest)\b|^\s*(?:async\s+)?def\s+test_\w+\s*\(",
        )
        .unwrap()
    });
    static IGNORE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"#\[\s*(?:cfg_attr\s*\([^\]]*,\s*)?(?:ignore|should_panic)\b|#\[\s*cfg\s*\(\s*(?:any\s*\(\s*\)|false)\s*\)",
        )
        .unwrap()
    });
    static SKIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:skip(?:if|unless|test|f|now)?|xfail|importorskip|xit|xdescribe)\b",
            r"|\b(?:test|it|describe)\s*\.\s*(?:skip|only|todo)\b",
            r"|\b(?:fit|fdescribe)\s*\(",
            r"|@(?:ignore|disabled)\b",
        ))
        .unwrap()
    });
    static ASSERT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\b(?:(?:debug_|prop_)?assert(?:[A-Z_]\w*)?\s*!?\b|expect\s*\(|require\.\w+\s*\()",
        )
        .unwrap()
    });
    static TAUTOLOGY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\b(?:debug_|prop_)?assert!\s*\(\s*true\s*\)|\bassert\s+(?:True|1)\s*(?:[,;]|$)|\b(?:debug_|prop_)?assert_eq!\s*\(\s*([A-Za-z0-9_.()\[\]]+)\s*,\s*([A-Za-z0-9_.()\[\]]+)\s*\)",
        )
        .unwrap()
    });

    let mut counts = Counts::default();
    let whole_file = test_path(path);
    let rust = is_rust_path(path);
    if (!whole_file && !rust) || text.contains('\0') {
        return counts;
    }
    let cleaned = strip_comments_and_strings(rust, has_block_comments(path), text);
    // Limit production Rust files to inline test functions and test modules.
    let mut in_test = whole_file;
    let mut opened_body = whole_file;
    let mut depth = 0i32;
    for line in cleaned.lines() {
        if INLINE.is_match(line) && !in_test {
            in_test = true;
            opened_body = false;
            depth = 0;
        }
        if !in_test {
            continue;
        }
        counts.tests += TEST_DECL.find_iter(line).count();
        counts.ignored += IGNORE.find_iter(line).count();
        counts.skipped += SKIP.find_iter(line).count();
        let raw_asserts = ASSERT.find_iter(line).count();
        let tautologies = TAUTOLOGY
            .captures_iter(line)
            .filter(|c| match (c.get(1), c.get(2)) {
                (Some(a), Some(b)) => a.as_str() == b.as_str(),
                _ => true,
            })
            .count();
        counts.assertions += raw_asserts.saturating_sub(tautologies);
        if !whole_file {
            let opens = line.matches('{').count() as i32;
            let closes = line.matches('}').count() as i32;
            if opens > 0 {
                opened_body = true;
            }
            depth += opens - closes;
            if opened_body && depth <= 0 && closes > 0 {
                in_test = false;
                opened_body = false;
                depth = 0;
            } else if !opened_body
                && line.trim_end().ends_with(';')
                && !line.trim_start().starts_with("use ")
            {
                // e.g. `#[cfg(test)] mod external_tests;` without inline body.
                in_test = false;
            }
        }
    }
    counts
}

fn inspect(repo: &Repo, base: &str) -> Result<bool, String> {
    let git = |args: &[&str]| {
        let (rc, out) = repo.git(args);
        if rc == 0 {
            Ok(out)
        } else {
            Err(format!("git {} が失敗した", args[0]))
        }
    };
    let base_given = !base.is_empty() && !crate::initial_push(base);
    let mut start = if base_given {
        let sha = repo.rev(base);
        if sha.is_empty() {
            return Err("基準の版が無い".into());
        }
        if !repo.head.is_empty() {
            git(&["merge-base", &sha, "HEAD"])?
        } else {
            sha
        }
    } else if !repo.sha.is_empty() && !repo.head.is_empty() {
        git(&["merge-base", &repo.sha, "HEAD"])?
    } else {
        repo.head.clone()
    };
    if start.is_empty() && !repo.head.is_empty() {
        return Err(crate::COMPARISON_FAILED.into());
    }
    if !base_given
        && !repo.head.is_empty()
        && start == repo.head
        && repo
            .loose()
            .map_err(|_| "git status が失敗した")?
            .is_empty()
    {
        start = crate::parent_or_initial(repo)
            .map_err(|_| crate::COMPARISON_FAILED)?
            .unwrap_or_default();
    }

    // -z preserves spaces and Japanese names. Compare renames as one file.
    let changes = if start.is_empty() {
        String::new()
    } else {
        git(&[
            "diff",
            "--name-status",
            "--no-ext-diff",
            "-M",
            "-z",
            &start,
            "--",
        ])?
    };
    let new = if start.is_empty() {
        git(&[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])?
    } else {
        git(&["ls-files", "-z", "--others", "--exclude-standard"])?
    };
    let mut fields = changes.split_terminator('\0');
    let mut paths = vec![];
    while let Some(status) = fields.next() {
        let name = fields.next().ok_or("差分のパスが無い")?;
        paths.push(match status {
            "A" => ("", name),
            "D" => (name, ""),
            s if s.starts_with('R') => (name, fields.next().ok_or("改名先が無い")?),
            _ => (name, name),
        });
    }
    paths.extend(new.split_terminator('\0').map(|name| ("", name)));

    let mut flagged = false;
    for (old, new) in paths {
        if ![old, new].iter().any(|p| test_path(p) || is_rust_path(p)) {
            continue;
        }
        let before_raw = if old.is_empty() {
            String::new()
        } else {
            git(&["show", &format!("{start}:{old}")])?
        };
        let before = if old.is_empty() {
            Counts::default()
        } else {
            scan(old, &before_raw)
        };
        let file = repo.root.join(new);
        let after_raw = if new.is_empty() || file.is_symlink() || file.is_dir() {
            String::new()
        } else {
            let bytes = fs::read(&file).map_err(|_| format!("{new} を読めない"))?;
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let after = if new.is_empty() || file.is_symlink() || file.is_dir() {
            Counts::default()
        } else {
            scan(new, &after_raw)
        };
        let path = if new.is_empty() { old } else { new };
        let mut file_flagged = false;
        for (changed, why) in [
            (after.ignored > before.ignored, "#[ignore] の追加"),
            (after.skipped > before.skipped, "skip の追加"),
            (after.assertions < before.assertions, "アサーション削除"),
            (after.tests < before.tests, "テスト削除"),
        ] {
            if changed {
                flagged = true;
                file_flagged = true;
                println!("テスト改ざんの疑い  {path} … {why}");
            }
        }
        if !file_flagged
            && !old.is_empty()
            // old のあるパスは Git の差分にだけ現れる。内容・実行ビット・名前のどれが
            // 変わっても改変とする（内容の比較では、実行ビットの変化が分からない）。
            && (is_accept_script(old) || is_accept_script(new))
        {
            flagged = true;
            println!("テスト改ざんの疑い  {path} … 受入スクリプトの改変");
        }
    }
    Ok(flagged)
}

pub fn check(repo: &Repo, base: &str) -> i32 {
    match inspect(repo, base) {
        Ok(flagged) => i32::from(flagged),
        Err(message) => {
            println!("テスト改ざんの検査ができなかった: {message}");
            1
        }
    }
}
