//! Opt-in, read-only comparison of tests. Never execute a modified test to
//! decide whether it was weakened or print its contents in diagnostics.
use crate::Repo;
use regex::Regex;
use std::{fs, sync::LazyLock};

fn test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.split('/').any(|part| {
        matches!(
            part,
            "accept" | "test" | "tests" | "__tests__" | "spec" | "specs"
        )
    }) || name.starts_with("test_")
        || name.starts_with("test.")
        || name.starts_with("tests.")
        || name.starts_with("spec.")
        || [
            "_test.", ".test.", "_tests.", ".tests.", "_spec.", ".spec.", "Test.",
        ]
        .iter()
        .any(|suffix| name.contains(suffix))
}

#[derive(Default)]
struct Counts {
    ignored: usize,
    skipped: usize,
    assertions: usize,
}

fn scan(path: &str, text: &str) -> Counts {
    static LITERALS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#""(?:\\.|[^"\\])*"|'(?:\\.|[^'\\\n])*'|//[^\n]*|(?s:/\*.*?\*/)|#[^\[\n][^\n]*"#,
        )
        .unwrap()
    });
    static INLINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"#\[\s*(?:cfg\s*\(\s*test\b|(?:\w+::)*test\b|ignore\b)").unwrap()
    });
    static IGNORE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"#\[\s*(?:cfg_attr\s*\([^\]]*,\s*)?ignore\b").unwrap());
    static SKIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(?:skip(?:if|unless|test|f|now)?|importorskip|xit|xdescribe)\b",
            r"|@(?:ignore|disabled)\b",
        ))
        .unwrap()
    });
    static ASSERT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:(?:debug_)?assert(?:[A-Z_]\w*)?\b|expect\s*\(|require\.\w+\s*\()")
            .unwrap()
    });

    let mut counts = Counts::default();
    let whole_file = test_path(path);
    if (!whole_file && !path.ends_with(".rs")) || text.contains('\0') {
        return counts;
    }
    // Limit production Rust files to inline test functions and test modules.
    let mut in_test = whole_file;
    let mut depth = 0i32;
    for line in LITERALS.replace_all(text, " ").lines() {
        in_test |= INLINE.is_match(line);
        if !in_test {
            continue;
        }
        counts.ignored += IGNORE.find_iter(line).count();
        counts.skipped += SKIP.find_iter(line).count();
        counts.assertions += ASSERT.find_iter(line).count();
        if !whole_file {
            depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
            if depth <= 0 && (line.contains('}') || line.ends_with(';')) {
                in_test = false;
                depth = 0;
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
    let mut start = if !base.is_empty() && !base.chars().all(|c| c == '0') {
        let sha = repo.rev(base);
        if sha.is_empty() {
            return Err("基準の版が無い".into());
        }
        sha
    } else if !repo.sha.is_empty() && !repo.head.is_empty() {
        git(&["merge-base", &repo.sha, "HEAD"])?
    } else {
        repo.head.clone()
    };
    if base.is_empty() && start == repo.head && repo.loose().is_empty() {
        start = repo.rev("HEAD^");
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
        if ![old, new]
            .iter()
            .any(|p| test_path(p) || p.ends_with(".rs"))
        {
            continue;
        }
        let before = if old.is_empty() {
            Counts::default()
        } else {
            scan(old, &git(&["show", &format!("{start}:{old}")])?)
        };
        let file = repo.root.join(new);
        let after = if new.is_empty() || file.is_symlink() || file.is_dir() {
            Counts::default()
        } else {
            let bytes = fs::read(&file).map_err(|_| format!("{new} を読めない"))?;
            scan(new, &String::from_utf8_lossy(&bytes))
        };
        let path = if new.is_empty() { old } else { new };
        for (changed, why) in [
            (after.ignored > before.ignored, "#[ignore] の追加"),
            (after.skipped > before.skipped, "skip の追加"),
            (after.assertions < before.assertions, "アサーション削除"),
        ] {
            if changed {
                flagged = true;
                println!("テスト改ざんの疑い  {path} … {why}");
            }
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
