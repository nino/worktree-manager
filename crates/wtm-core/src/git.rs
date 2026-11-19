//! Git command runner plus pure porcelain parsers.
//!
//! Every git invocation is a child process run on the tokio runtime, never on
//! the UI thread. A global semaphore bounds concurrency so refreshing many
//! worktrees at once does not fork-storm the machine.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use log::{debug, log, warn};

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::types::{WorktreeInfo, WorktreeStatus};

/// Maximum number of git processes in flight at once.
const MAX_CONCURRENT_GIT: usize = 12;

/// A git run at least this long is logged at `info`, the rest at `debug`:
/// `RUST_LOG=info` then shows what makes a refresh slow without a line for
/// every one of its hundreds of calls.
const SLOW_GIT: Duration = Duration::from_secs(1);

fn gate() -> &'static Semaphore {
    static GATE: OnceLock<Semaphore> = OnceLock::new();
    GATE.get_or_init(|| Semaphore::new(MAX_CONCURRENT_GIT))
}

/// Raised when a git command exits non-zero or cannot be spawned.
#[derive(Debug, Clone)]
pub struct GitError {
    pub message: String,
    pub cwd: String,
    pub args: Vec<String>,
    pub stderr: String,
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GitError {}

impl GitError {
    /// git's stderr if it said anything, else the wrapped message.
    pub fn detail(&self) -> String {
        let stderr = self.stderr.trim();
        if stderr.is_empty() {
            self.message.clone()
        } else {
            stderr.to_string()
        }
    }
}

pub type GitResult<T> = Result<T, GitError>;

type Configure = Box<dyn Fn(&mut std::process::Command) + Send + Sync>;

fn configure() -> &'static OnceLock<Configure> {
    static CONFIGURE: OnceLock<Configure> = OnceLock::new();
    &CONFIGURE
}

/// Have every git process pass through `f` before it starts: the platform's
/// [`Platform::configure_git`](wtm_platform::Platform::configure_git),
/// installed by `App::new`. Only the first call counts.
pub fn set_configure(f: impl Fn(&mut std::process::Command) + Send + Sync + 'static) {
    let _ = configure().set(Box::new(f));
}

/// Run a git command in `cwd` and return its stdout.
pub async fn run_git(cwd: impl AsRef<Path>, args: &[&str]) -> GitResult<String> {
    run_git_bytes(cwd, args, None, &[])
        .await
        .map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// [`run_git`] for stdout as git wrote it (paths need not be UTF-8), with
/// `input` written to git's stdin, and with the exit statuses in `also_ok`
/// counted as success: `check-ignore` exits 1 for "nothing is ignored".
pub async fn run_git_bytes(
    cwd: impl AsRef<Path>,
    args: &[&str],
    input: Option<Vec<u8>>,
    also_ok: &[i32],
) -> GitResult<Vec<u8>> {
    let cwd = cwd.as_ref();
    let queued = Instant::now();
    let _permit = gate().acquire().await.expect("git gate never closes");
    let started = Instant::now();
    let mut command = Command::new("git");
    if let Some(f) = configure().get() {
        f(command.as_std_mut());
    }
    command
        .args(args)
        .current_dir(cwd)
        // Never let a git subprocess block on an interactive editor or prompt.
        .env("GIT_EDITOR", "true")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = match command.spawn() {
        Ok(mut child) => {
            // Written alongside the read, not before it: git answers as it
            // reads, and would stop once a full stdout pipe went unread.
            if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
                tokio::spawn(async move {
                    let _ = stdin.write_all(&input).await;
                });
            }
            child.wait_with_output().await
        }
        Err(e) => Err(e),
    };
    let took = started.elapsed();
    let waited = started - queued;
    let level = if took >= SLOW_GIT {
        log::Level::Info
    } else {
        log::Level::Debug
    };
    log!(
        level,
        "git {} in {}: {} ms (after {} ms queued)",
        args.join(" "),
        cwd.display(),
        took.as_millis(),
        waited.as_millis()
    );
    let mk = |message: String, stderr: String| GitError {
        message,
        cwd: cwd.to_string_lossy().into_owned(),
        args: args.iter().map(|s| s.to_string()).collect(),
        stderr,
    };
    match output {
        Ok(out)
            if out.status.success() || out.status.code().is_some_and(|c| also_ok.contains(&c)) =>
        {
            Ok(out.stdout)
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            let why = if stderr.trim().is_empty() {
                out.status.to_string()
            } else {
                stderr.trim().to_string()
            };
            Err(mk(format!("git {} failed: {why}", args.join(" ")), stderr))
        }
        Err(err) => {
            let why = if err.kind() == std::io::ErrorKind::NotFound {
                // Either git itself or the working directory is missing,
                // and the OS error does not say which. The ENOENT wording
                // is what callers pattern-match on.
                format!("spawn git ENOENT: {}", missing(cwd))
            } else {
                err.to_string()
            };
            Err(mk(
                format!("git {} failed: {why}", args.join(" ")),
                String::new(),
            ))
        }
    }
}

/// Which of the two things a spawn needs was missing: the folder it runs
/// in, or git on `PATH` (named, so a report shows what a Finder launch got).
fn missing(cwd: &Path) -> String {
    if !cwd.is_dir() {
        return format!("folder {} not found", cwd.display());
    }
    let path = std::env::var("PATH").unwrap_or_default();
    format!("git not found on PATH ({path})")
}

// MARK: Pure parsers

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedWorktree {
    pub path: String,
    pub head: String,
    pub branch: Option<String>,
    pub detached: bool,
    pub locked: bool,
    pub bare: bool,
    /// Set when git reports the worktree directory as missing.
    pub prunable: bool,
}

/// Parse the output of `git worktree list --porcelain`.
pub fn parse_worktree_porcelain(output: &str) -> Vec<ParsedWorktree> {
    let mut entries = Vec::new();
    let mut cur: Option<ParsedWorktree> = None;
    let flush = |cur: &mut Option<ParsedWorktree>, entries: &mut Vec<ParsedWorktree>| {
        if let Some(w) = cur.take() {
            if !w.path.is_empty() {
                entries.push(w);
            }
        }
    };
    for line in output.lines() {
        if line.trim().is_empty() {
            flush(&mut cur, &mut entries);
            continue;
        }
        let (key, val) = match line.split_once(' ') {
            Some((k, v)) => (k, v),
            None => (line, ""),
        };
        match key {
            "worktree" => {
                flush(&mut cur, &mut entries);
                cur = Some(ParsedWorktree {
                    path: val.to_string(),
                    ..Default::default()
                });
            }
            "HEAD" => {
                if let Some(c) = cur.as_mut() {
                    c.head = val.to_string();
                }
            }
            "branch" => {
                if let Some(c) = cur.as_mut() {
                    c.branch = Some(val.strip_prefix("refs/heads/").unwrap_or(val).to_string());
                }
            }
            "detached" => set(&mut cur, |c| c.detached = true),
            "locked" => set(&mut cur, |c| c.locked = true),
            "bare" => set(&mut cur, |c| c.bare = true),
            "prunable" => set(&mut cur, |c| c.prunable = true),
            _ => {}
        }
    }
    flush(&mut cur, &mut entries);
    entries
}

fn set(cur: &mut Option<ParsedWorktree>, f: impl FnOnce(&mut ParsedWorktree)) {
    if let Some(c) = cur.as_mut() {
        f(c);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedStatus {
    pub head: Option<String>,
    pub detached: bool,
    pub oid: String,
    pub upstream: Option<String>,
    pub ahead_upstream: u32,
    pub behind_upstream: u32,
    pub has_staged: bool,
    pub has_unstaged: bool,
    pub has_untracked: bool,
    /// The changed and untracked paths, relative to the worktree, for
    /// [`crate::activity`]. Quoted paths (unusual characters) are left out.
    pub paths: Vec<String>,
}

/// The path of a porcelain v2 entry, which follows `fields` space-separated
/// fields (the path itself may hold spaces). A rename's original path, after
/// a tab, is dropped: the file is no longer there.
fn entry_path(line: &str, fields: usize) -> Option<String> {
    let rest = line.splitn(fields + 1, ' ').nth(fields)?;
    let path = rest.split('\t').next()?;
    (!path.is_empty() && !path.starts_with('"')).then(|| path.to_string())
}

/// Parse the output of `git status --porcelain=v2 --branch`.
pub fn parse_status_porcelain_v2(output: &str) -> ParsedStatus {
    let mut r = ParsedStatus::default();
    for line in output.lines() {
        if line.is_empty() {
            continue;
        }
        if let Some(v) = line.strip_prefix("# branch.oid ") {
            r.oid = v.to_string();
        } else if let Some(v) = line.strip_prefix("# branch.head ") {
            if v == "(detached)" {
                r.detached = true;
                r.head = None;
            } else {
                r.head = Some(v.to_string());
            }
        } else if let Some(v) = line.strip_prefix("# branch.upstream ") {
            r.upstream = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("# branch.ab ") {
            // "+<ahead> -<behind>"
            let mut parts = v.split_whitespace();
            let ahead = parts
                .next()
                .and_then(|s| s.strip_prefix('+'))
                .and_then(|s| s.parse().ok());
            let behind = parts
                .next()
                .and_then(|s| s.strip_prefix('-'))
                .and_then(|s| s.parse().ok());
            if let (Some(a), Some(b)) = (ahead, behind) {
                r.ahead_upstream = a;
                r.behind_upstream = b;
            }
        } else if line.starts_with('#') {
            // other header lines: ignore
        } else {
            let bytes = line.as_bytes();
            match bytes[0] {
                b'1' | b'2' => {
                    let x = bytes.get(2).copied().unwrap_or(b'.');
                    let y = bytes.get(3).copied().unwrap_or(b'.');
                    if x != b'.' {
                        r.has_staged = true;
                    }
                    if y != b'.' {
                        r.has_unstaged = true;
                    }
                    let fields = if bytes[0] == b'1' { 8 } else { 9 };
                    r.paths.extend(entry_path(line, fields));
                }
                b'u' => {
                    r.has_unstaged = true; // unmerged conflict needs resolution
                    r.paths.extend(entry_path(line, 10));
                }
                b'?' => {
                    r.has_untracked = true;
                    r.paths.extend(entry_path(line, 1));
                }
                _ => {}
            }
        }
    }
    r
}

/// Parse `git rev-list --left-right --count <trunk>...HEAD` → (behind, ahead).
pub fn parse_left_right_count(output: &str) -> (u32, u32) {
    let mut parts = output.split_whitespace();
    let behind = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let ahead = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (behind, ahead)
}

/// The non-blank lines of git's output, trimmed.
pub fn nonempty_lines(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// Parse `for-each-ref --format=%(refname)%09%(refname:short)%09%(symref)`
/// over `refs/heads` and `refs/remotes` into the base-ref candidates (short
/// names) and the remote-tracking branches as `<remote>/<branch>`. Those are
/// taken from the full name, because `:short` writes `remotes/origin/x` when
/// a local branch is also called `origin/x`. Symbolic refs (`origin/HEAD`,
/// an alias rather than a real branch) are dropped.
pub fn parse_refs(output: &str) -> (Vec<String>, Vec<String>) {
    let mut candidates = Vec::new();
    let mut remote_branches = Vec::new();
    for line in output.lines() {
        let mut fields = line.split('\t');
        let (Some(full), Some(short)) = (fields.next(), fields.next()) else {
            continue;
        };
        if short.is_empty() || !fields.next().unwrap_or("").is_empty() {
            continue;
        }
        candidates.push(short.to_string());
        if let Some(remote_branch) = full.strip_prefix("refs/remotes/") {
            remote_branches.push(remote_branch.to_string());
        }
    }
    (candidates, remote_branches)
}

// MARK: High-level operations

/// Resolve the repository's primary working tree for a given path, even when
/// the picked folder is a linked worktree (via the shared common dir), and
/// canonicalise symlinks so duplicate detection compares real paths.
pub async fn resolve_repo_root(some_path: &Path) -> GitResult<String> {
    let common = run_git(
        some_path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    let common = Path::new(common.trim());
    let root = if common.file_name().map(|n| n == ".git").unwrap_or(false) {
        common
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| common.to_path_buf())
    } else {
        // Bare repo (or unusual layout): fall back to the picked tree's toplevel.
        let top = run_git(some_path, &["rev-parse", "--show-toplevel"]).await?;
        Path::new(top.trim()).to_path_buf()
    };
    let real = tokio::fs::canonicalize(&root).await.unwrap_or(root);
    // Compared with the paths `git worktree list` prints.
    Ok(crate::paths::normalise(&real.to_string_lossy()))
}

/// Best-effort detection of a repo's default/main branch.
pub async fn detect_main_branch(repo_path: &str) -> String {
    if let Ok(r) = run_git(
        repo_path,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .await
    {
        if let Some(name) = r.trim().strip_prefix("origin/") {
            return name.to_string();
        }
    }
    for name in ["main", "master"] {
        if branch_exists(repo_path, name).await {
            return name.to_string();
        }
    }
    if let Ok(cur) = run_git(repo_path, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        let cur = cur.trim();
        if !cur.is_empty() && cur != "HEAD" {
            return cur.to_string();
        }
    }
    "main".to_string()
}

/// The ref worktrees are compared against: `origin/<trunk>` when that
/// remote-tracking branch exists, else the local trunk name. Never fails.
pub async fn resolve_trunk_ref(repo_path: &str, main_branch: &str) -> String {
    let remote = format!("origin/{main_branch}");
    if ref_exists(repo_path, &remote).await {
        remote
    } else {
        main_branch.to_string()
    }
}

async fn ahead_behind_trunk(worktree_path: &str, trunk_ref: &str) -> (Option<u32>, Option<u32>) {
    let range = format!("{trunk_ref}...HEAD");
    match run_git(
        worktree_path,
        &["rev-list", "--left-right", "--count", &range],
    )
    .await
    {
        Ok(out) => {
            let (behind, ahead) = parse_left_right_count(&out);
            (Some(ahead), Some(behind))
        }
        Err(e) => {
            // The row shows no ahead/behind counts. Not a warning: a repo
            // whose configured trunk does not exist fails here every time.
            debug!("no ahead/behind for {worktree_path}: {}", e.detail());
            (None, None)
        }
    }
}

/// Compute the full git status for a single worktree.
pub async fn worktree_status(worktree_path: &str, trunk_ref: &str) -> GitResult<WorktreeStatus> {
    // Unquoted, so a name with an accented letter keeps its place in the
    // paths `activity` dates.
    let status_out = run_git(
        worktree_path,
        &[
            "-c",
            "core.quotePath=false",
            "status",
            "--porcelain=v2",
            "--branch",
        ],
    )
    .await?;
    let parsed = parse_status_porcelain_v2(&status_out);
    let (ahead, behind) = ahead_behind_trunk(worktree_path, trunk_ref).await;
    let (path, changed) = (PathBuf::from(worktree_path), parsed.paths);
    let last_activity =
        tokio::task::spawn_blocking(move || crate::activity::last_activity(&path, &changed))
            .await
            .ok()
            .flatten();
    let has_upstream = parsed.upstream.is_some();
    Ok(WorktreeStatus {
        has_unstaged: parsed.has_unstaged,
        has_staged: parsed.has_staged,
        has_untracked: parsed.has_untracked,
        trunk_ref: trunk_ref.to_string(),
        ahead_of_main: ahead,
        behind_main: behind,
        has_upstream,
        unpushed_count: if has_upstream {
            parsed.ahead_upstream
        } else {
            0
        },
        unpushed: has_upstream && parsed.ahead_upstream > 0,
        last_activity,
    })
}

/// Raw `git worktree list --porcelain` entries for a repo.
pub async fn list_worktrees_raw(repo_path: &str) -> GitResult<Vec<ParsedWorktree>> {
    let out = run_git(repo_path, &["worktree", "list", "--porcelain"]).await?;
    Ok(parse_worktree_porcelain(&out))
}

/// Convert one parsed entry into the UI model, computing status in the process.
pub async fn worktree_info(
    w: &ParsedWorktree,
    primary_path: Option<&str>,
    trunk_ref: &str,
    claude: Arc<crate::activity::ClaudeIndex>,
) -> WorktreeInfo {
    let status = async {
        if w.prunable {
            return None;
        }
        // The row says "no status", and nothing says why. A folder that is
        // not there (a locked worktree on an unplugged drive, or one being
        // deleted) is expected to have none.
        worktree_status(&w.path, trunk_ref)
            .await
            .map_err(|e| {
                if Path::new(&w.path).exists() {
                    warn!("no status for {}: {}", w.path, e.detail());
                } else {
                    debug!("no status for missing {}: {}", w.path, e.detail());
                }
            })
            .ok()
    };
    // Looked for even when git cannot answer: a session is a reason to keep
    // a worktree whatever state its folder is in.
    let cwd = w.path.clone();
    let claude = async {
        tokio::task::spawn_blocking(move || claude.lookup(&cwd))
            .await
            .ok()
            .flatten()
    };
    let (status, claude) = tokio::join!(status, claude);
    WorktreeInfo {
        path: w.path.clone(),
        branch: w.branch.clone(),
        head: w.head.chars().take(12).collect(),
        is_main: primary_path == Some(w.path.as_str()),
        locked: w.locked,
        prunable: w.prunable,
        status,
        claude,
    }
}

/// List all worktrees for a repo, with status, computed concurrently (one
/// task per worktree, bounded by the git gate).
pub async fn list_worktrees(repo_path: &str, trunk_ref: &str) -> GitResult<Vec<WorktreeInfo>> {
    let all = list_worktrees_raw(repo_path).await?;
    let claude = tokio::task::spawn_blocking(crate::activity::ClaudeIndex::shared)
        .await
        .unwrap_or_else(|e| {
            // The panic itself is reported by the panic hook.
            warn!("no Claude Code sessions for {repo_path}: {e}");
            Default::default()
        });
    let primary = all.first().filter(|w| !w.bare).map(|w| w.path.clone());
    let mut set = tokio::task::JoinSet::new();
    let mut order = Vec::new();
    for (i, w) in all.into_iter().filter(|w| !w.bare).enumerate() {
        let primary = primary.clone();
        let trunk = trunk_ref.to_string();
        let claude = claude.clone();
        order.push(i);
        set.spawn(async move {
            (
                i,
                worktree_info(&w, primary.as_deref(), &trunk, claude).await,
            )
        });
    }
    let mut results: Vec<Option<WorktreeInfo>> = (0..order.len()).map(|_| None).collect();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((i, info)) => results[i] = Some(info),
            // The panic itself is reported by the panic hook; this says
            // what it cost.
            Err(e) => warn!("a worktree of {repo_path} is missing from its listing: {e}"),
        }
    }
    Ok(results.into_iter().flatten().collect())
}

/// List local branch names.
pub async fn list_branches(repo_path: &str) -> GitResult<Vec<String>> {
    let out = run_git(
        repo_path,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .await?;
    Ok(nonempty_lines(&out))
}

/// Local and remote-tracking branches for base-ref suggestions, and the
/// remote-tracking ones again as `<remote>/<branch>` (see [`parse_refs`]).
pub async fn list_refs(repo_path: &str) -> GitResult<(Vec<String>, Vec<String>)> {
    let out = run_git(
        repo_path,
        &[
            "for-each-ref",
            "--format=%(refname)%09%(refname:short)%09%(symref)",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .await?;
    Ok(parse_refs(&out))
}

/// Every remote-tracking ref and the commit it points at, to tell whether a
/// fetch moved anything.
pub async fn remote_refs_state(repo_path: &str) -> GitResult<String> {
    run_git(
        repo_path,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/remotes",
        ],
    )
    .await
}

/// The repo's remotes, in `git remote` order.
pub async fn list_remotes(repo_path: &str) -> GitResult<Vec<String>> {
    let out = run_git(repo_path, &["remote"]).await?;
    Ok(nonempty_lines(&out))
}

/// Validate a user-supplied branch/ref name (also rejects a leading `-`,
/// closing the option-injection hole for positional ref arguments).
pub async fn assert_valid_ref(repo_path: &str, name: &str) -> GitResult<()> {
    run_git(repo_path, &["check-ref-format", "--branch", name])
        .await
        .map(|_| ())
}

/// Whether the repo has a remote with the given name.
pub async fn has_remote(repo_path: &str, name: &str) -> bool {
    run_git(repo_path, &["remote", "get-url", name])
        .await
        .is_ok()
}

/// Whether a branch already exists locally.
pub async fn branch_exists(repo_path: &str, branch: &str) -> bool {
    let full = format!("refs/heads/{branch}");
    run_git(repo_path, &["show-ref", "--verify", "--quiet", &full])
        .await
        .is_ok()
}

/// Whether a ref resolves in the repo (branch, tag, remote-tracking…).
pub async fn ref_exists(repo_path: &str, r: &str) -> bool {
    run_git(repo_path, &["rev-parse", "--verify", "--quiet", r])
        .await
        .is_ok()
}

/// `git fetch --prune` for the repo's default remote.
pub async fn fetch_repo(repo_path: &str) -> GitResult<()> {
    run_git(repo_path, &["fetch", "--prune"]).await.map(|_| ())
}

/// `git fetch --all --prune`: every remote, not only the default one.
pub async fn fetch_all_remotes(repo_path: &str) -> GitResult<()> {
    run_git(repo_path, &["fetch", "--quiet", "--all", "--prune"])
        .await
        .map(|_| ())
}

/// Held while a repo's remote-tracking refs are fetched, or while a worktree
/// is made from one. Two fetches of the same repo would otherwise fight over
/// a ref's lock file, and a fetch could move the ref a checkout is reading.
pub async fn lock_refs(repo_path: &str) -> tokio::sync::OwnedMutexGuard<()> {
    type Locks = parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;
    static LOCKS: OnceLock<Locks> = OnceLock::new();
    let lock = LOCKS
        .get_or_init(Default::default)
        .lock()
        .entry(repo_path.to_string())
        .or_default()
        .clone();
    lock.lock_owned().await
}

/// Fetch one branch from one remote, which moves its remote-tracking branch
/// too. The name goes in as `refs/heads/<branch>` because git would read a
/// bare `+x`, a valid branch name, as a forced fetch of `x`.
pub async fn fetch_branch(repo_path: &str, remote: &str, branch: &str) -> GitResult<()> {
    let source = format!("refs/heads/{branch}");
    run_git(repo_path, &["fetch", "--quiet", "--", remote, &source])
        .await
        .map(|_| ())
}

/// Where a new worktree's branch comes from.
pub enum AddBranch<'a> {
    /// A new branch starting at `base`. `--no-track`: even when basing off
    /// origin/main, the new branch must not adopt it as upstream — "push
    /// sets upstream on first push" relies on the branch having no upstream
    /// until pushed.
    New { base: &'a str },
    /// A local branch that already exists.
    Existing,
    /// A new branch that tracks `upstream`, a full remote-tracking ref such
    /// as `refs/remotes/origin/fix`, so that push and pull work in it from
    /// the start. The full ref cannot be mistaken for a tag or a local branch
    /// that happens to be called `origin/fix`.
    Tracking { upstream: &'a str },
}

/// Create a new worktree.
pub async fn add_worktree(
    repo_path: &str,
    worktree_path: &str,
    branch: &str,
    how: AddBranch<'_>,
) -> GitResult<()> {
    let args: &[&str] = match how {
        AddBranch::New { base } => &["--no-track", "-b", branch, worktree_path, base],
        AddBranch::Existing => &[worktree_path, branch],
        AddBranch::Tracking { upstream } => &["--track", "-b", branch, worktree_path, upstream],
    };
    let args: Vec<&str> = ["worktree", "add"].iter().chain(args).copied().collect();
    run_git(repo_path, &args).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_spawn_says_whether_the_folder_or_git_is_missing() {
        let gone = Path::new("/no/such/folder/for/wtm");
        assert_eq!(missing(gone), "folder /no/such/folder/for/wtm not found");
        assert!(missing(&std::env::temp_dir()).starts_with("git not found on PATH ("));
    }

    #[test]
    fn parses_multiple_worktrees_with_branches_and_detached_heads() {
        let out = "worktree /repo/main\nHEAD 1111\nbranch refs/heads/main\n\nworktree /wt/feature\nHEAD 2222\nbranch refs/heads/feature/foo\n\nworktree /wt/detached\nHEAD 3333\ndetached\n\n";
        let r = parse_worktree_porcelain(out);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].path, "/repo/main");
        assert_eq!(r[0].branch.as_deref(), Some("main"));
        assert!(!r[0].bare);
        assert_eq!(r[1].branch.as_deref(), Some("feature/foo"));
        assert_eq!(r[2].branch, None);
        assert!(r[2].detached);
    }

    #[test]
    fn captures_prunable_locked_and_bare() {
        let out = "worktree /bare\nHEAD 0000\nbare\n\nworktree /wt/locked\nHEAD 4444\nbranch refs/heads/x\nlocked reason here\n\nworktree /wt/gone\nHEAD 5555\nbranch refs/heads/gone\nprunable gitdir file points to non-existent location\n";
        let r = parse_worktree_porcelain(out);
        assert!(r[0].bare);
        assert!(r[1].locked);
        assert!(r[2].prunable);
    }

    #[test]
    fn status_reads_branch_headers() {
        let s = parse_status_porcelain_v2(
            "# branch.oid abc123\n# branch.head feature\n# branch.upstream origin/feature\n# branch.ab +2 -1\n",
        );
        assert_eq!(s.head.as_deref(), Some("feature"));
        assert!(!s.detached);
        assert_eq!(s.upstream.as_deref(), Some("origin/feature"));
        assert_eq!((s.ahead_upstream, s.behind_upstream), (2, 1));
    }

    #[test]
    fn status_detects_change_kinds() {
        let s = parse_status_porcelain_v2(
            "# branch.head main\n1 M. N... 100644 100644 100644 aaa bbb staged-only.txt\n1 .M N... 100644 100644 100644 ccc ddd unstaged-only.txt\n? untracked.txt\n",
        );
        assert!(s.has_staged && s.has_unstaged && s.has_untracked);
        let clean = parse_status_porcelain_v2("# branch.head main\n# branch.oid abc\n");
        assert!(!clean.has_staged && !clean.has_unstaged && !clean.has_untracked);
        assert!(clean.upstream.is_none());
        let conflict = parse_status_porcelain_v2(
            "# branch.head main\nu UU N... 1 1 1 1 h1 h2 h3 conflict.txt\n",
        );
        assert!(conflict.has_unstaged);
        let detached = parse_status_porcelain_v2("# branch.head (detached)");
        assert!(detached.detached && detached.head.is_none());
    }

    #[test]
    fn status_lists_changed_paths() {
        let s = parse_status_porcelain_v2(
            "# branch.head main\n\
             1 .M N... 100644 100644 100644 ccc ddd src/with space.rs\n\
             2 R. N... 100644 100644 100644 aaa bbb R100 new name.rs\told.rs\n\
             u UU N... 1 1 1 1 h1 h2 h3 conflict.txt\n\
             ? notes/\n\
             ? \"tab\\there\"\n",
        );
        assert_eq!(
            s.paths,
            vec!["src/with space.rs", "new name.rs", "conflict.txt", "notes/"]
        );
    }

    #[test]
    fn refs_drop_symrefs_and_blanks() {
        let out = "refs/heads/main\tmain\t\n\
                   refs/heads/feature/foo\tfeature/foo\t\n\
                   refs/remotes/origin/main\torigin/main\t\n\
                   refs/remotes/origin/HEAD\torigin/HEAD\trefs/remotes/origin/main\n\n";
        let (candidates, remote) = parse_refs(out);
        assert_eq!(candidates, vec!["main", "feature/foo", "origin/main"]);
        assert_eq!(remote, vec!["origin/main"]);
        assert_eq!(parse_refs(""), (vec![], vec![]));
    }

    #[test]
    fn remote_branches_come_from_the_full_name() {
        // A local branch called origin/x makes git's short names longer.
        let out = "refs/heads/origin/x\theads/origin/x\t\n\
                   refs/remotes/origin/x\tremotes/origin/x\t\n";
        let (candidates, remote) = parse_refs(out);
        assert_eq!(candidates, vec!["heads/origin/x", "remotes/origin/x"]);
        assert_eq!(remote, vec!["origin/x"]);
    }

    #[test]
    fn left_right_count_maps_behind_then_ahead() {
        assert_eq!(parse_left_right_count("3\t5\n"), (3, 5));
        assert_eq!(parse_left_right_count("0 0"), (0, 0));
        assert_eq!(parse_left_right_count(""), (0, 0));
    }
}
