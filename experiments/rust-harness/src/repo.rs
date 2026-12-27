use super::*;
use std::cell::OnceCell;
use std::os::unix::fs::DirBuilderExt;

pub(crate) struct Repo {
    pub root: PathBuf,
    pub main: String,
    pub sha: String,
    pub head: String,
    inside: PathBuf,
    outside: Vec<PathBuf>,
    store: OnceCell<Option<PathBuf>>,
}

pub(crate) fn git(cwd: &Path, args: &[&str]) -> (i32, String) {
    let mut cmd = process::clean_command("git");
    let Ok(out) = process::capture(
        cmd.args(args)
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0"),
    ) else {
        return (1, String::new());
    };
    if !out.status.success() {
        return (out.status.code().unwrap_or(1), String::new());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if args.contains(&"-z") {
        return (out.status.code().unwrap_or(1), text.into_owned());
    }
    let text = text.trim().replace("\r\n", "\n").replace('\r', "\n");
    (out.status.code().unwrap_or(1), text)
}

impl Repo {
    pub fn find() -> Option<Self> {
        let (rc, root) = git(Path::new("."), &["rev-parse", "--show-toplevel"]);
        if rc != 0 || root.is_empty() {
            return None;
        }
        let root = PathBuf::from(root);
        let root = root.canonicalize().unwrap_or(root);
        let (rc, common) = git(&root, &["rev-parse", "--git-common-dir"]);
        if rc != 0 || common.is_empty() {
            return None;
        }
        let inside = root.join(common).join("harness");
        let mut bases = vec![];
        if let Some(named) = env::var_os("HARNESS_STORE").filter(|v| !v.is_empty()) {
            bases.push(PathBuf::from(named));
        } else {
            if let Some(tmp) = env::var_os("TMPDIR").filter(|v| !v.is_empty()) {
                bases.push(PathBuf::from(tmp));
            }
            bases.push(PathBuf::from("/tmp"));
        }
        let name = format!("harness-{}", digest(&root.to_string_lossy()));
        let mut outside = vec![];
        for base in bases {
            let Ok(base) = std::path::absolute(base) else {
                continue;
            };
            // Resolve symlinks even when the final subdirectory does not exist yet.
            let Some(parent) = base.ancestors().find(|p| p.exists()) else {
                continue;
            };
            let Ok(parent) = parent.canonicalize() else {
                continue;
            };
            if !parent.starts_with(&root) && !outside.contains(&base.join(&name)) {
                outside.push(base.join(&name));
            }
        }
        let mut repo = Self {
            root,
            inside,
            outside,
            store: OnceCell::new(),
            main: String::new(),
            sha: String::new(),
            head: String::new(),
        };
        let origin = repo
            .git(&["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"])
            .1;
        let mut refs = Vec::new();
        if let Some(name) = origin.strip_prefix("origin/") {
            refs.extend([name, &origin]);
        }
        refs.extend(["main", "origin/main", "master", "origin/master"]);
        for name in refs {
            let sha = repo.rev(name);
            if !sha.is_empty() {
                repo.sha = sha;
                repo.main = name.to_owned();
                break;
            }
        }
        repo.head = repo.rev("HEAD");
        Some(repo)
    }

    pub fn git(&self, args: &[&str]) -> (i32, String) {
        git(&self.root, args)
    }

    pub fn rev(&self, reference: &str) -> String {
        self.git(&[
            "rev-parse",
            "--verify",
            "-q",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ])
        .1
    }

    pub fn loose(&self) -> Result<Vec<String>, ()> {
        let (rc, records) = self.git(&[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ]);
        if rc != 0 {
            return Err(());
        }
        let mut paths: Vec<_> = records
            .split('\0')
            .filter_map(|r| r.get(3..))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    pub fn store(&self) -> Option<&Path> {
        self.store
            .get_or_init(|| {
                let sandbox = ["CODEX_SANDBOX", "CODEX_SANDBOX_NETWORK_DISABLED"]
                    .iter()
                    .any(|k| env::var_os(k).is_some());
                for home in std::iter::once(&self.inside)
                    .filter(|_| !sandbox)
                    .chain(&self.outside)
                {
                    if fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(home)
                        .is_err()
                    {
                        continue;
                    }
                    if home != &self.inside && !safe_external_dir(home) {
                        continue;
                    }
                    if tempfile::tempfile_in(home).is_err() {
                        continue;
                    }
                    // A prior harness may have registered a worktree here.
                    let tree = home.join("tree");
                    if tree.join(".git").is_file() {
                        self.git(&["worktree", "remove", "--force", &tree.to_string_lossy()]);
                        self.git(&["worktree", "prune"]);
                    }
                    return Some(home.to_owned());
                }
                None
            })
            .as_deref()
    }

    pub fn places(&self) -> Vec<&Path> {
        let mut homes = vec![self.inside.as_path()];
        // A hook outside the sandbox must never trust results planted inside it.
        if self.store() != Some(&self.inside) {
            homes.extend(
                self.outside
                    .iter()
                    .map(PathBuf::as_path)
                    .filter(|p| safe_external_dir(p)),
            );
        }
        homes
    }

    pub fn sessions(&self) -> Vec<f64> {
        self.places()
            .into_iter()
            .filter_map(|home| fs::read_dir(home.join("session")).ok())
            .flatten()
            .flatten()
            .filter_map(|file| {
                let state = load(&file.path());
                if !state.is_object() {
                    return None;
                }
                state["started"].as_f64().filter(|v| *v != 0.0).or_else(|| {
                    Some(
                        file.metadata()
                            .ok()?
                            .modified()
                            .ok()?
                            .duration_since(UNIX_EPOCH)
                            .ok()?
                            .as_secs_f64(),
                    )
                })
            })
            .collect()
    }
}

fn safe_external_dir(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let uid = unsafe { libc::geteuid() };
    !meta.file_type().is_symlink()
        && meta.is_dir()
        && meta.uid() == uid
        && (meta.mode() & 0o022) == 0
}
