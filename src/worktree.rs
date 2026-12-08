//! Git worktrees through Herdr's own worktree commands: `:w`.
//!
//! Lists the worktrees of the repository you are in, with what is already
//! merged into the default branch so stale ones are easy to spot. ⏎ jumps to
//! a worktree that is open in Herdr or opens it in a new workspace; the first
//! row creates one. A freshly opened worktree then goes to the launcher's
//! agent stage. ^x removes one after the usual confirmation, never forcing.

use crate::client::{dict, HerdrClient, HerdrError, Result};
use crate::icons;
use crate::items::shorten_path;
use crate::keys::{Event, MouseKind};
use crate::pyjson::Value;
use crate::render::{self, Segment};
use crate::textutil::{display_width, sanitize, sanitize_terminal, truncate};
use crate::theme::Theme;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

pub const PREFIX_TARGET: &str = "worktree";
pub const REMOVE_KEY: &str = "ctrl+x";
const GIT_TIMEOUT: f64 = 3.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Tree {
    pub path: String,
    /// Empty when the checkout is detached.
    pub branch: String,
    /// The Herdr workspace it is open in.
    pub workspace: Option<String>,
    /// The repository's main checkout, which is never removed from here.
    pub main: bool,
    /// Gone from disk; git still lists it until pruned.
    pub prunable: bool,
    /// Its branch is merged into the default branch.
    pub merged: bool,
    /// None when git could not tell in time.
    pub dirty: Option<bool>,
}

impl Tree {
    fn name(&self) -> String {
        if self.branch.is_empty() { format!("(detached) {}", shorten_path(&self.path)) } else { self.branch.clone() }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Stage {
    List,
    Branch,
    Base,
}

pub enum Next {
    Stay,
    /// Back to the bar.
    Back,
    /// Close the bar: jumped, or asked to quit.
    Close,
    Flash(String),
    /// Opened or created in a new workspace: ask which agent to start in `pane`.
    Agent { folder: String, pane: String },
}

pub struct Picker {
    /// Where the bar was opened from; Herdr finds the repository from it.
    cwd: String,
    root: String,
    repo: String,
    /// The default branch: the base for new worktrees and the merge target.
    pub base: String,
    pub trees: Vec<Tree>,
    pub stage: Stage,
    pub text: String,
    branch: String,
    /// The list rows: None is the "new worktree" row, the rest index `trees`.
    shown: Vec<Option<usize>>,
    pub selected: usize,
    offset: usize,
    /// An armed removal: every next key answers it, as closing a tab does.
    removing: Option<usize>,
    worker: Worker,
    /// Branches merged into `base`, once the worker has listed them.
    merged: Option<HashSet<String>>,
    /// Dirty state by path, checked one selected row at a time.
    dirty: HashMap<String, Option<bool>>,
    /// The path the worker is checking now.
    checking: Option<String>,
}

/// The cwd of the focused pane, or the checkout of the focused workspace.
pub fn focused_cwd(snapshot: &Value) -> Option<String> {
    let list = |key: &str| snapshot.get(key).list_or_empty().to_vec();
    let focused = snapshot.get("focused_pane_id");
    let pane = list("panes").into_iter().find(|p| p.get("pane_id") == focused);
    let cwd = pane.and_then(|p| p.get("cwd").as_str().map(String::from)).filter(|c| !c.is_empty());
    cwd.or_else(|| {
        let workspace = snapshot.get("focused_workspace_id");
        let found = list("workspaces").into_iter().find(|w| w.get("workspace_id") == workspace)?;
        found.get("worktree").get("checkout_path").as_str().map(String::from).filter(|c| !c.is_empty())
    })
}

fn git(dir: &str, args: &[&str]) -> Option<String> {
    let mut argv = vec!["git".to_string(), "-C".to_string(), dir.to_string()];
    argv.extend(args.iter().map(|a| a.to_string()));
    let output = crate::proc::run_capture(&argv, GIT_TIMEOUT)?;
    output.success.then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// What a git or Herdr error says, without git's hints.
fn first_line(message: &str) -> String {
    let lines = || message.lines().map(str::trim).filter(|l| !l.is_empty());
    let line = lines().find(|l| l.starts_with("fatal:") || l.starts_with("error:")).or_else(|| lines().next()).unwrap_or("");
    line.trim_start_matches("fatal:").trim_start_matches("error:").trim().to_string()
}

/// The branch new worktrees start from: origin's HEAD, else main or master,
/// else whatever the main checkout has out.
fn default_branch(root: &str, trees: &[Tree]) -> String {
    if let Some(remote) = git(root, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]) {
        let local = remote.strip_prefix("origin/").unwrap_or(&remote).to_string();
        let exists = git(root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{local}")]).is_some();
        return if exists { local } else { remote };
    }
    for name in ["main", "master"] {
        if git(root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")]).is_some() {
            return name.to_string();
        }
    }
    trees.iter().find(|t| t.main).map(|t| t.branch.clone()).unwrap_or_default()
}

fn parse(result: &crate::pyjson::Map) -> Vec<Tree> {
    let rows = result.get("worktrees").map(|w| w.list_or_empty().to_vec()).unwrap_or_default();
    rows.iter()
        .filter(|w| !w.get("is_bare").is_true())
        .filter_map(|w| {
            let text = |key: &str| w.get(key).as_str().unwrap_or("").to_string();
            let path = text("path");
            (!path.is_empty()).then(|| Tree {
                branch: if w.get("is_detached").is_true() { String::new() } else { text("branch") },
                workspace: Some(text("open_workspace_id")).filter(|id| !id.is_empty()),
                main: !w.get("is_linked_worktree").is_true(),
                prunable: w.get("is_prunable").is_true(),
                merged: false,
                dirty: None,
                path,
            })
        })
        .collect()
}

/// git at low priority, without optional locks, killed at the deadline or
/// as soon as `cancel` is set. Big repositories make these slow, so they
/// never run before the first frame.
fn background_git(dir: &str, args: &[&str], cancel: &AtomicBool) -> Option<String> {
    use std::io::Read;
    let mut command = std::process::Command::new("git");
    command.args(["--no-optional-locks", "-C", dir]).args(args);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    // Drained aside so a full pipe cannot stall git while we wait on it.
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        let _ = send.send(buffer);
    });
    let deadline = Instant::now() + Duration::from_secs_f64(GIT_TIMEOUT);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let out = receive.recv_timeout(Duration::from_millis(500)).ok()?;
                return Some(String::from_utf8_lossy(&out).trim().to_string());
            }
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => {}
        }
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Tracked changes only: no untracked scan, which is what takes seconds in a
/// big checkout. git itself still refuses to remove one with untracked files.
fn is_dirty(path: &str, cancel: &AtomicBool) -> Option<bool> {
    background_git(path, &["status", "--porcelain", "-uno"], cancel).map(|out| !out.is_empty())
}

enum Job {
    Merged { root: String, base: String },
    Dirty(String),
}

enum Done {
    Merged(HashSet<String>),
    Dirty(String, Option<bool>),
}

/// One thread doing one git at a time, after the first frame. Dropping it
/// (closing the picker) kills whatever git it is running.
struct Worker {
    jobs: mpsc::Sender<Job>,
    done: mpsc::Receiver<Done>,
    cancel: Arc<AtomicBool>,
}

impl Worker {
    fn spawn() -> Worker {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (report, done) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            for job in queue {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let result = match job {
                    Job::Merged { root, base } => Done::Merged(
                        background_git(&root, &["for-each-ref", "--merged", &base, "--format=%(refname:short)", "refs/heads"], &flag)
                            .map(|out| out.lines().map(String::from).collect())
                            .unwrap_or_default(),
                    ),
                    Job::Dirty(path) => {
                        let dirty = is_dirty(&path, &flag);
                        Done::Dirty(path, dirty)
                    }
                };
                if report.send(result).is_err() {
                    break;
                }
            }
        });
        Worker { jobs, done, cancel }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Picker {
    /// The worktrees of the repository `cwd` is in, as Herdr lists them.
    pub fn open(client: &mut HerdrClient, cwd: &str) -> Result<Picker> {
        let mut picker = Picker {
            cwd: cwd.to_string(),
            root: String::new(),
            repo: String::new(),
            base: String::new(),
            trees: Vec::new(),
            stage: Stage::List,
            text: String::new(),
            branch: String::new(),
            shown: Vec::new(),
            selected: 0,
            offset: 0,
            removing: None,
            worker: Worker::spawn(),
            merged: None,
            dirty: HashMap::new(),
            checking: None,
        };
        picker.reload(client)?;
        // Only ref lookups before the first frame; merged and dirty come later.
        picker.base = default_branch(&picker.root, &picker.trees);
        if !picker.base.is_empty() {
            let _ = picker.worker.jobs.send(Job::Merged { root: picker.root.clone(), base: picker.base.clone() });
        }
        picker.refilter();
        Ok(picker)
    }

    fn reload(&mut self, client: &mut HerdrClient) -> Result<()> {
        let result = client.call("worktree.list", dict(&[("cwd", Value::str(self.cwd.as_str()))]), &["worktree", "list", "--cwd", &self.cwd])?;
        let source = result.get("source").cloned().unwrap_or(Value::Null);
        self.root = source.get("repo_root").as_str().unwrap_or(&self.cwd).to_string();
        self.repo = source.get("repo_name").as_str().unwrap_or("").to_string();
        self.trees = parse(&result);
        self.mark();
        Ok(())
    }

    /// Put what the worker has found so far on the rows.
    fn mark(&mut self) {
        let base_name = self.base.strip_prefix("origin/").unwrap_or(&self.base).to_string();
        for tree in &mut self.trees {
            tree.merged = !tree.main
                && !tree.branch.is_empty()
                && tree.branch != base_name
                && self.merged.as_ref().is_some_and(|m| m.contains(&tree.branch));
            tree.dirty = self.dirty.get(&tree.path).copied().flatten();
        }
    }

    /// Take the worker's results; true when a row changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(done) = self.worker.done.try_recv() {
            match done {
                Done::Merged(merged) => self.merged = Some(merged),
                Done::Dirty(path, dirty) => {
                    self.dirty.insert(path, dirty);
                    self.checking = None;
                }
            }
            changed = true;
        }
        if changed {
            self.mark();
        }
        self.check_selected();
        changed
    }

    /// Waiting on the worker, so the bar should come back soon to poll.
    pub fn busy(&self) -> bool {
        self.checking.is_some() || (self.merged.is_none() && !self.base.is_empty())
    }

    /// Ask the worker about the selected row, if nothing else is in flight.
    fn check_selected(&mut self) {
        if self.checking.is_some() || self.stage != Stage::List {
            return;
        }
        let Some(Some(index)) = self.shown.get(self.selected).copied() else { return };
        let tree = &self.trees[index];
        if tree.prunable || self.dirty.contains_key(&tree.path) {
            return;
        }
        if self.worker.jobs.send(Job::Dirty(tree.path.clone())).is_ok() {
            self.checking = Some(tree.path.clone());
        }
    }

    pub fn return_to_list(&mut self, client: &mut HerdrClient) -> Result<()> {
        if self.stage != Stage::List {
            self.stage = Stage::List;
            self.text.clear();
        }
        let result = self.reload(client);
        self.refilter();
        result
    }

    pub fn handle(&mut self, event: &Event, client: &mut HerdrClient) -> Next {
        if let Some(index) = self.removing.take() {
            return match event {
                Event::Key(name) if name == "enter" => self.remove(index, client),
                Event::Text(text) if text == "y" || text == "Y" => self.remove(index, client),
                Event::Key(name) if name == "ctrl+c" || name == "ctrl+q" => Next::Close,
                _ => Next::Stay,
            };
        }
        match event {
            Event::Text(text) | Event::Paste(text) => {
                self.text.push_str(&sanitize(text, " "));
                self.refilter();
            }
            Event::Key(name) => match name.as_str() {
                "ctrl+c" | "ctrl+q" => return Next::Close,
                "esc" | "ctrl+g" => return self.back(),
                "enter" => return self.advance(client),
                REMOVE_KEY if self.stage == Stage::List => return self.request_remove(),
                "up" | "ctrl+p" | "ctrl+k" => self.move_by(-1),
                "down" | "ctrl+n" | "ctrl+j" => self.move_by(1),
                "backspace" if self.text.is_empty() => return self.back(),
                "backspace" => {
                    self.text.pop();
                    self.refilter();
                }
                "ctrl+w" => {
                    let trimmed = self.text.trim_end_matches(['/', '-', ' ']);
                    let cut = trimmed.rfind(['/', '-', ' ']).map(|i| i + 1).unwrap_or(0);
                    self.text.truncate(cut);
                    self.refilter();
                }
                "ctrl+u" => {
                    self.text.clear();
                    self.refilter();
                }
                _ => {}
            },
            Event::Mouse { kind: MouseKind::WheelUp, .. } => self.scroll(-3),
            Event::Mouse { kind: MouseKind::WheelDown, .. } => self.scroll(3),
            Event::Mouse { .. } => {}
        }
        Next::Stay
    }

    fn back(&mut self) -> Next {
        match self.stage {
            Stage::List => return Next::Back,
            Stage::Branch => {
                self.stage = Stage::List;
                self.text.clear();
            }
            Stage::Base => {
                self.stage = Stage::Branch;
                self.text = self.branch.clone();
            }
        }
        self.refilter();
        Next::Stay
    }

    fn advance(&mut self, client: &mut HerdrClient) -> Next {
        match self.stage {
            Stage::List => match self.shown.get(self.selected).copied() {
                None => Next::Stay,
                Some(None) => {
                    let typed = self.text.trim().to_string();
                    self.stage = Stage::Branch;
                    self.text = typed.clone();
                    if typed.is_empty() { Next::Stay } else { self.advance(client) }
                }
                Some(Some(index)) => self.enter(index, client),
            },
            Stage::Branch => {
                let branch = self.text.trim().to_string();
                if branch.is_empty() {
                    return Next::Flash("type a branch name".into());
                }
                if git(&self.root, &["check-ref-format", "--branch", &branch]).is_none() {
                    return Next::Flash(format!("“{branch}” is not a valid branch name"));
                }
                if let Some(tree) = self.trees.iter().find(|t| t.branch == branch) {
                    return Next::Flash(format!("{branch} is already checked out at {}", shorten_path(&tree.path)));
                }
                self.branch = branch.clone();
                // An existing branch is checked out as it is: no base to ask for.
                if git(&self.root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_some() {
                    return self.create(client, None);
                }
                self.stage = Stage::Base;
                self.text = self.base.clone();
                Next::Stay
            }
            Stage::Base => {
                let base = Some(self.text.trim()).filter(|b| !b.is_empty()).unwrap_or(&self.base).to_string();
                if !base.is_empty() && git(&self.root, &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")]).is_none() {
                    return Next::Flash(format!("no such ref “{base}”"));
                }
                self.create(client, Some(base).filter(|b| !b.is_empty()))
            }
        }
    }

    /// Jump to an open worktree, or open it in a new workspace.
    fn enter(&mut self, index: usize, client: &mut HerdrClient) -> Next {
        let tree = &self.trees[index];
        if let Some(workspace) = &tree.workspace {
            return match client.focus_workspace(workspace) {
                Ok(()) => Next::Close,
                Err(error) => Next::Flash(first_line(&error.message)),
            };
        }
        if tree.prunable {
            return Next::Flash(format!("{} is gone from disk; ^x prunes it", tree.name()));
        }
        let params = dict(&[("cwd", Value::str(self.root.as_str())), ("path", Value::str(tree.path.as_str())), ("focus", Value::Bool(true))]);
        let opened = client.call("worktree.open", params, &["worktree", "open", "--cwd", &self.root, "--path", &tree.path, "--focus"]);
        Self::opened(opened, &tree.path)
    }

    fn create(&mut self, client: &mut HerdrClient, base: Option<String>) -> Next {
        let mut params = vec![("cwd", Value::str(self.root.as_str())), ("branch", Value::str(self.branch.as_str())), ("focus", Value::Bool(true))];
        let mut args = vec!["worktree", "create", "--cwd", &self.root, "--branch", &self.branch];
        if let Some(base) = &base {
            params.push(("base", Value::str(base.as_str())));
            args.extend(["--base", base.as_str()]);
        }
        args.push("--focus");
        let created = client.call("worktree.create", dict(&params), &args);
        Self::opened(created, "")
    }

    fn opened(result: Result<crate::pyjson::Map>, fallback: &str) -> Next {
        let result = match result {
            Ok(result) => result,
            Err(error) => return Next::Flash(first_line(&error.message)),
        };
        let pane = result.get("root_pane").map(|p| p.get("pane_id").as_str().unwrap_or("").to_string()).unwrap_or_default();
        let folder = result.get("worktree").and_then(|w| w.get("path").as_str().map(String::from)).unwrap_or_else(|| fallback.to_string());
        if pane.is_empty() || folder.is_empty() {
            // Open and focused all the same; there is just no pane to start an agent in.
            return Next::Close;
        }
        Next::Agent { folder, pane }
    }

    fn request_remove(&mut self) -> Next {
        let Some(Some(index)) = self.shown.get(self.selected).copied() else {
            return Next::Flash("^x removes a worktree".into());
        };
        let tree = &self.trees[index];
        if tree.main {
            return Next::Flash("the main checkout stays; remove linked worktrees only".into());
        }
        // Always asked afresh: a cached "clean" may be minutes old.
        if !tree.prunable {
            let (path, name) = (tree.path.clone(), tree.name());
            let dirty = is_dirty(&path, &AtomicBool::new(false));
            self.dirty.insert(path, dirty);
            self.mark();
            if dirty == Some(true) {
                return Next::Flash(format!("{name} has uncommitted changes; commit or stash them first"));
            }
            // git status failed or timed out: unknown is not clean.
            if dirty.is_none() {
                return Next::Flash(format!("couldn't check {name} for changes; not removing it"));
            }
        }
        self.removing = Some(index);
        Next::Stay
    }

    /// Never forced: git refuses a checkout with changes, and so do we.
    fn remove(&mut self, index: usize, client: &mut HerdrClient) -> Next {
        let tree = self.trees[index].clone();
        let removed = if tree.prunable {
            git(&self.root, &["worktree", "prune"]).ok_or_else(|| HerdrError::new("git worktree prune failed"))
        } else if let Some(workspace) = &tree.workspace {
            client
                .call("worktree.remove", dict(&[("workspace_id", Value::str(workspace.as_str()))]), &["worktree", "remove", "--workspace", workspace])
                .map(|_| String::new())
        } else {
            // Not open in Herdr, which removes by workspace: git does it directly.
            let argv: Vec<String> = ["git", "-C", &self.root, "worktree", "remove", &tree.path].iter().map(|s| s.to_string()).collect();
            match crate::proc::run(&argv, GIT_TIMEOUT * 4.0) {
                Ok(out) if out.success => Ok(String::new()),
                Ok(out) => Err(HerdrError::new(String::from_utf8_lossy(&out.stderr).into_owned())),
                Err(_) => Err(HerdrError::new("git worktree remove did not finish")),
            }
        };
        if let Err(error) = removed {
            let message = if error.message.contains("--force") {
                format!("{} has changes; not forcing it", tree.name())
            } else {
                first_line(&error.message)
            };
            return Next::Flash(message);
        }
        if let Err(error) = self.reload(client) {
            return Next::Flash(first_line(&error.message));
        }
        self.refilter();
        let kept = if tree.branch.is_empty() { String::new() } else { format!("; branch {} kept", tree.branch) };
        Next::Flash(format!("removed {}{kept}", shorten_path(&tree.path)))
    }

    fn scroll(&mut self, delta: isize) {
        self.selected = (self.selected as isize + delta).clamp(0, self.shown.len() as isize - 1).max(0) as usize;
    }

    fn move_by(&mut self, delta: isize) {
        if !self.shown.is_empty() {
            self.selected = (self.selected as isize + delta).rem_euclid(self.shown.len() as isize) as usize;
        }
    }

    fn refilter(&mut self) {
        if self.stage != Stage::List {
            self.shown.clear();
            self.selected = 0;
            return;
        }
        let needle = self.text.trim().to_lowercase();
        let matches = |tree: &Tree| needle.is_empty() || tree.branch.to_lowercase().contains(&needle) || tree.path.to_lowercase().contains(&needle);
        self.shown = std::iter::once(None).chain(self.trees.iter().enumerate().filter(|(_, t)| matches(t)).map(|(i, _)| Some(i))).collect();
        // Typing narrows to a worktree when one matches, else offers to create it.
        self.selected = if needle.is_empty() || self.shown.len() == 1 { 0 } else { 1 };
        self.offset = 0;
    }

    pub fn removing(&self) -> bool {
        self.removing.is_some()
    }

    pub fn prompt(&self) -> (&'static str, String, &'static str) {
        let repo = sanitize_terminal(&self.repo);
        match self.stage {
            Stage::List => ("filter, or name a new worktree…", format!("worktrees · {repo}"), "worktree ❯"),
            Stage::Branch => ("branch name, new or existing…", format!("+ worktree of {repo}"), "branch ❯"),
            Stage::Base => ("base ref…", format!("+ {}", sanitize_terminal(&self.branch)), "from ❯"),
        }
    }

    pub fn footer(&self, theme: &Theme, width: isize) -> String {
        if let Some(index) = self.removing {
            return render::render_confirm(theme, width, "remove", "remove worktree", &sanitize_terminal(&self.trees[index].name()), "");
        }
        let hints: Vec<(&str, &str)> = match self.stage {
            Stage::List => {
                let enter = match self.shown.get(self.selected).copied().flatten().map(|i| &self.trees[i]) {
                    Some(tree) if tree.workspace.is_some() => "jump",
                    Some(_) => "open",
                    None => "new",
                };
                vec![("↑↓", "move"), ("⏎", enter), ("^x", "remove"), ("esc", "back")]
            }
            Stage::Branch => vec![("⏎", "next"), ("esc", "back")],
            Stage::Base => vec![("⏎", "create"), ("^u", "clear"), ("esc", "back")],
        };
        let merged = self.trees.iter().filter(|t| t.merged).count();
        let counter = if merged > 0 { format!("{} · {merged} merged", self.trees.len()) } else { self.trees.len().to_string() };
        render::render_footer(theme, width, &hints, &counter)
    }

    pub fn rows(&mut self, theme: &Theme, width: isize, height: isize) -> Vec<String> {
        let height = height.max(1) as usize;
        match self.stage {
            Stage::Branch => return vec![theme.paint("unknown", &truncate("  an existing branch is checked out; a new one asks for its base", width))],
            Stage::Base => {
                let line = format!("  {} starts from this ref (⏎ on empty: {})", self.branch, if self.base.is_empty() { "HEAD" } else { &self.base });
                return vec![theme.paint("unknown", &truncate(&sanitize_terminal(&line), width))];
            }
            Stage::List => {}
        }
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + height {
            self.offset = self.selected + 1 - height;
        }
        let here = self.here();
        let column = |text: &dyn Fn(&Tree) -> String| {
            self.trees.iter().map(|t| display_width(&text(t))).max().unwrap_or(0).min((width / 2).max(8) as usize)
        };
        let name_width = column(&|t| t.name());
        let path_width = column(&|t| shorten_path(&t.path));
        let fixed = |text: String, width: usize| {
            let text = truncate(&sanitize_terminal(&text), width as isize);
            format!("{text}{}", " ".repeat(width.saturating_sub(display_width(&text))))
        };
        self.shown
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(height)
            .map(|(row, entry)| {
                let selected = row == self.selected;
                let Some(index) = entry else {
                    let typed = self.text.trim();
                    let label = if typed.is_empty() { "new worktree".to_string() } else { format!("new worktree “{}”", sanitize_terminal(typed)) };
                    return render::picker_row(theme, width, selected, Segment::new("", " "), vec![
                        Segment::new("unknown", icons::cell(theme.icon_set, icons::Role::New)),
                        Segment::bold("accent", label, selected),
                    ]);
                };
                let tree = &self.trees[*index];
                let dot = if tree.workspace.is_some() { Segment::new("idle", "●") } else { Segment::new("unknown", "○") };
                let mut segments = vec![
                    Segment::new("unknown", icons::cell(theme.icon_set, icons::Role::Worktree)),
                    Segment::bold("text", fixed(tree.name(), name_width), selected),
                    Segment::new("unknown", format!("  {}", fixed(shorten_path(&tree.path), path_width))),
                ];
                for (on, role, tag) in [
                    (Some(*index) == here, "accent", "here"),
                    (tree.main, "muted", "main"),
                    (tree.merged, "done", "merged"),
                    (tree.dirty == Some(true), "working", "dirty"),
                    (self.checking.as_deref() == Some(tree.path.as_str()), "muted", "checking…"),
                    (tree.prunable, "blocked", "missing"),
                ] {
                    if on {
                        segments.push(Segment::new(role, format!("  {tag}")));
                    }
                }
                render::picker_row(theme, width, selected, dot, segments)
            })
            .collect()
    }

    /// The worktree holding the folder the bar was opened from: the deepest one.
    fn here(&self) -> Option<usize> {
        let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| Path::new(p).to_path_buf());
        let cwd = real(&self.cwd);
        self.trees
            .iter()
            .enumerate()
            .filter(|(_, t)| cwd.starts_with(real(&t.path)))
            .max_by_key(|(_, t)| t.path.len())
            .map(|(i, _)| i)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::launch::{Launch, Step};
    use crate::pyjson::{self, Map};
    use crate::testutil::{self, TempDir};
    use std::sync::{Arc, Mutex};

    fn run_git(dir: &Path, args: &[&str]) {
        let mut argv: Vec<String> = ["git", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-C"]
            .iter().map(|s| s.to_string()).collect();
        argv.push(dir.to_string_lossy().into_owned());
        argv.extend(args.iter().map(|s| s.to_string()));
        let out = crate::proc::run(&argv, 30.0).ok().expect("git runs");
        assert!(out.success, "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// main; `done` merged into it, with only an untracked file; `wip` one
    /// commit ahead with a tracked change; `spare` merged and not open in
    /// Herdr; branch `old` with no checkout.
    struct Repo {
        _dir: TempDir,
        root: String,
        path: Box<dyn Fn(&str) -> String>,
    }

    fn repo() -> Repo {
        let dir = TempDir::new();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let root = base.join("repo");
        std::fs::create_dir(&root).unwrap();
        run_git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one").unwrap();
        run_git(&root, &["add", "a.txt"]);
        run_git(&root, &["commit", "-q", "-m", "one"]);
        run_git(&root, &["branch", "old"]);
        for name in ["done", "wip", "spare"] {
            run_git(&root, &["worktree", "add", "-q", "-b", name, &format!("../{name}")]);
        }
        run_git(&base.join("wip"), &["commit", "-q", "--allow-empty", "-m", "two"]);
        std::fs::write(base.join("wip/a.txt"), "draft").unwrap();
        std::fs::write(base.join("done/scratch.txt"), "untracked").unwrap();
        let base_text = base.to_string_lossy().into_owned();
        Repo {
            _dir: dir,
            root: root.to_string_lossy().into_owned(),
            path: Box::new(move |name| format!("{base_text}/{name}")),
        }
    }

    struct State {
        root: String,
        trees: Vec<Value>,
        calls: Vec<Vec<String>>,
    }

    struct Fake {
        state: Arc<Mutex<State>>,
        path: std::path::PathBuf,
        _env: std::sync::MutexGuard<'static, ()>,
    }

    fn tree(path: &str, branch: &str, workspace: Option<&str>, linked: bool) -> Value {
        let mut map = Map::new();
        map.insert("path", Value::str(path));
        map.insert("branch", Value::str(branch));
        map.insert("is_linked_worktree", Value::Bool(linked));
        map.insert("is_bare", Value::Bool(false));
        map.insert("is_detached", Value::Bool(false));
        map.insert("is_prunable", Value::Bool(false));
        if let Some(id) = workspace {
            map.insert("open_workspace_id", Value::str(id));
        }
        Value::Dict(map)
    }

    fn answer(state: &Mutex<State>, request: &Value) -> Value {
        let mut state = state.lock().unwrap();
        let params = request.get("params");
        let text = |key: &str| params.get(key).as_str().unwrap_or("").to_string();
        let method = request.get("method").as_str().unwrap_or("").to_string();
        let opened = |path: &str| {
            pyjson::loads(&format!(r#"{{"root_pane": {{"pane_id": "wN:p1"}}, "worktree": {{"path": "{path}"}}}}"#)).unwrap()
        };
        let result = match method.as_str() {
            "worktree.list" => {
                let mut source = Map::new();
                source.insert("repo_root", Value::str(state.root.clone()));
                source.insert("repo_name", Value::str("repo"));
                let mut map = Map::new();
                map.insert("source", Value::Dict(source));
                map.insert("worktrees", Value::List(state.trees.clone()));
                Value::Dict(map)
            }
            "worktree.open" => {
                state.calls.push(vec!["open".into(), text("path"), params.get("focus").is_true().to_string()]);
                opened(&text("path"))
            }
            "worktree.create" => {
                state.calls.push(vec!["create".into(), text("branch"), text("base")]);
                opened(&format!("/wt/{}", text("branch")))
            }
            "worktree.remove" => {
                let workspace = text("workspace_id");
                state.calls.push(vec!["remove".into(), workspace.clone(), params.get("force").is_true().to_string()]);
                state.trees.retain(|t| t.get("open_workspace_id").as_str() != Some(workspace.as_str()));
                Value::Dict(Map::new())
            }
            "workspace.focus" => {
                state.calls.push(vec!["focus".into(), text("workspace_id")]);
                Value::Dict(Map::new())
            }
            "server.agent_manifests" => pyjson::loads(r#"{"manifests": [{"agent": "sh"}]}"#).unwrap(),
            "agent.start" => {
                state.calls.push(vec!["start".into(), text("kind"), text("pane_id")]);
                Value::Dict(Map::new())
            }
            _ => return pyjson::loads(r#"{"error": {"message": "unknown method"}}"#).unwrap(),
        };
        let mut response = Map::new();
        response.insert("result", result);
        Value::Dict(response)
    }

    impl Fake {
        fn new(repo: &Repo) -> Fake {
            use std::io::{BufRead, BufReader, Write};
            let env = testutil::env_lock();
            let path = testutil::socket_path();
            let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind fake herdr");
            let trees = vec![
                tree(&repo.root, "main", Some("wMain"), false),
                tree(&(repo.path)("done"), "done", Some("wDone"), true),
                tree(&(repo.path)("wip"), "wip", Some("wWip"), true),
                tree(&(repo.path)("spare"), "spare", None, true),
            ];
            let state = Arc::new(Mutex::new(State { root: repo.root.clone(), trees, calls: Vec::new() }));
            let shared = state.clone();
            // Lives as long as the test binary; each test binds its own socket.
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(mut conn) = conn else { continue };
                    let mut line = String::new();
                    if BufReader::new(&conn).read_line(&mut line).is_err() {
                        continue;
                    }
                    let request = pyjson::loads(&line).unwrap_or(Value::Null);
                    let mut out = pyjson::dumps(&answer(&shared, &request), false);
                    out.push('\n');
                    let _ = conn.write_all(out.as_bytes());
                }
            });
            Fake { state, path, _env: env }
        }

        fn client(&self) -> HerdrClient {
            HerdrClient::new(Some(self.path.to_string_lossy().into_owned()), 4.0, true)
        }

        fn calls(&self) -> Vec<Vec<String>> {
            std::mem::take(&mut self.state.lock().unwrap().calls)
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn key(name: &str) -> Event {
        Event::Key(name.into())
    }

    fn select(picker: &mut Picker, branch: &str) {
        picker.selected = picker.shown.iter().position(|e| e.is_some_and(|i| picker.trees[i].branch == branch)).expect("row");
    }

    fn flash(next: Next) -> String {
        match next {
            Next::Flash(message) => message,
            _ => panic!("expected a flash"),
        }
    }

    /// Wait for the worker as the bar's loop would.
    fn settle(picker: &mut Picker) {
        let started = std::time::Instant::now();
        while { picker.poll(); picker.busy() } {
            assert!(started.elapsed() < Duration::from_secs(20), "worker stuck");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn setup() -> (Repo, Fake, HerdrClient, Picker) {
        let repo = repo();
        let fake = Fake::new(&repo);
        let mut client = fake.client();
        let picker = Picker::open(&mut client, &(repo.path)("wip")).expect("picker");
        (repo, fake, client, picker)
    }

    #[test]
    fn lists_worktrees_marking_merged_dirty_open_and_here() {
        let (_repo, _fake, _client, mut picker) = setup();
        assert_eq!(picker.base, "main");
        assert_eq!(picker.shown[0], None, "the first row creates a worktree");
        // The first frame has only what Herdr listed; git answers afterwards.
        assert!(picker.trees.iter().all(|t| !t.merged && t.dirty.is_none()));
        settle(&mut picker);
        assert!(picker.trees.iter().all(|t| t.dirty.is_none()), "dirty is checked for the selected row only");
        // One row at a time, as it is selected; untracked files don't count.
        for branch in ["main", "done", "wip", "spare"] {
            select(&mut picker, branch);
            picker.poll();
            assert!(picker.busy(), "{branch} is being checked");
            settle(&mut picker);
        }
        let marks: Vec<(&str, bool, bool, Option<bool>, bool)> =
            picker.trees.iter().map(|t| (t.branch.as_str(), t.main, t.merged, t.dirty, t.workspace.is_some())).collect();
        assert_eq!(marks, vec![
            ("main", true, false, Some(false), true),
            ("done", false, true, Some(false), true),
            ("wip", false, false, Some(true), true),
            ("spare", false, true, Some(false), false),
        ]);
        assert_eq!(picker.here().map(|i| picker.trees[i].branch.as_str()), Some("wip"));
        let footer = crate::textutil::strip_ansi(&picker.footer(&Theme::new(None, None, None), 80));
        assert!(footer.ends_with("4 · 2 merged"), "{footer}");
    }

    #[test]
    fn enter_jumps_to_an_open_worktree_or_opens_one_and_asks_for_an_agent() {
        let (repo, fake, mut client, mut picker) = setup();
        select(&mut picker, "done");
        assert!(matches!(picker.handle(&key("enter"), &mut client), Next::Close));
        assert_eq!(fake.calls(), vec![vec!["focus".to_string(), "wDone".into()]]);

        select(&mut picker, "spare");
        let Next::Agent { folder, pane } = picker.handle(&key("enter"), &mut client) else { panic!("expected the agent stage") };
        assert_eq!(fake.calls(), vec![vec!["open".to_string(), (repo.path)("spare"), "true".into()]]);
        assert_eq!((folder.as_str(), pane.as_str()), ((repo.path)("spare").as_str(), "wN:p1"));

        // launch_agent "ask" (the default) asks; the agent starts in the opened pane.
        let (launch, step) = Launch::for_pane(None, folder.clone(), pane.clone(), &mut client, &Config::default());
        assert!(matches!(step, Step::Stay));
        let mut launch = launch.expect("asks for the agent");
        assert_eq!(launch.choices, vec!["sh".to_string()]);
        assert!(matches!(launch.handle(&key("enter"), &mut client, &Config::default()), Step::Close));
        assert_eq!(fake.calls(), vec![vec!["start".to_string(), "sh".into(), "wN:p1".into()]]);

        // A configured agent starts at once; esc from the question starts nothing.
        let mut map = Map::new();
        map.insert("launch_agent", Value::str("sh"));
        let (launch, step) = Launch::for_pane(None, folder.clone(), pane.clone(), &mut client, &Config::from_values(&map));
        assert!(launch.is_none() && matches!(step, Step::Close));
        assert_eq!(fake.calls().len(), 1);
        let (launch, _) = Launch::for_pane(None, folder, pane, &mut client, &Config::default());
        assert!(matches!(launch.unwrap().handle(&key("esc"), &mut client, &Config::default()), Step::Back));
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn new_worktree_takes_a_branch_then_a_base_defaulting_to_the_default_branch() {
        {
            let (_repo, fake, mut client, mut picker) = setup();
            picker.handle(&Event::Text("feat-x".into()), &mut client);
            assert_eq!(picker.selected, 0, "nothing matches, so the new row is selected");
            picker.handle(&key("enter"), &mut client);
            assert_eq!((picker.stage, picker.text.as_str()), (Stage::Base, "main"));
            let Next::Agent { folder, .. } = picker.handle(&key("enter"), &mut client) else { panic!("expected the agent stage") };
            assert_eq!(folder, "/wt/feat-x");
            assert_eq!(fake.calls(), vec![vec!["create".to_string(), "feat-x".into(), "main".into()]]);
        }

        // A filter that matches selects the worktree, not the new row.
        let (_repo, fake, mut client, mut picker) = setup();
        picker.handle(&Event::Text("spa".into()), &mut client);
        assert_eq!(picker.shown[picker.selected].map(|i| picker.trees[i].branch.as_str()), Some("spare"));

        // Empty new row: ask for the name; bad names and checked-out branches are refused.
        picker.handle(&key("ctrl+u"), &mut client);
        picker.handle(&key("enter"), &mut client);
        assert_eq!(picker.stage, Stage::Branch);
        picker.handle(&Event::Text("bad..name".into()), &mut client);
        assert!(flash(picker.handle(&key("enter"), &mut client)).contains("not a valid branch name"));
        picker.handle(&key("ctrl+u"), &mut client);
        picker.handle(&Event::Text("done".into()), &mut client);
        assert!(flash(picker.handle(&key("enter"), &mut client)).contains("already checked out"));
        // An existing branch is checked out as it is, without a base.
        picker.handle(&key("ctrl+u"), &mut client);
        picker.handle(&Event::Text("old".into()), &mut client);
        assert!(matches!(picker.handle(&key("enter"), &mut client), Next::Agent { .. }));
        assert_eq!(fake.calls(), vec![vec!["create".to_string(), "old".into(), String::new()]]);
        picker.return_to_list(&mut client).unwrap();
        assert_eq!(picker.stage, Stage::List);
        assert!(picker.text.is_empty());
        assert!(matches!(picker.handle(&key("esc"), &mut client), Next::Back));
    }

    #[test]
    fn remove_confirms_first_and_never_forces() {
        let (repo, fake, mut client, mut picker) = setup();
        select(&mut picker, "main");
        assert!(flash(picker.handle(&key(REMOVE_KEY), &mut client)).contains("main checkout"));
        select(&mut picker, "wip");
        assert!(flash(picker.handle(&key(REMOVE_KEY), &mut client)).contains("uncommitted changes"));
        assert!(!picker.removing());

        // Checked again right before asking, whatever was cached.
        select(&mut picker, "spare");
        settle(&mut picker);
        assert_eq!(picker.trees.iter().find(|t| t.branch == "spare").unwrap().dirty, Some(false));
        std::fs::write((repo.path)("spare/a.txt"), "edited").unwrap();
        assert!(flash(picker.handle(&key(REMOVE_KEY), &mut client)).contains("uncommitted changes"));
        run_git(Path::new(&(repo.path)("spare")), &["checkout", "--", "a.txt"]);

        // git can't tell (not a checkout): unknown is refused, not assumed clean.
        fake.state.lock().unwrap().trees.push(tree(&(repo.path)("ghost"), "ghost", None, true));
        picker.return_to_list(&mut client).unwrap();
        select(&mut picker, "ghost");
        assert!(flash(picker.handle(&key(REMOVE_KEY), &mut client)).contains("couldn't check"));
        assert!(!picker.removing());
        fake.state.lock().unwrap().trees.pop();
        picker.return_to_list(&mut client).unwrap();

        // Any other key keeps it.
        select(&mut picker, "done");
        assert!(matches!(picker.handle(&key(REMOVE_KEY), &mut client), Next::Stay));
        let footer = crate::textutil::strip_ansi(&picker.footer(&Theme::new(None, None, None), 80));
        assert!(footer.starts_with("remove worktree “done”?"), "{footer}");
        picker.handle(&key("down"), &mut client);
        assert!(!picker.removing() && fake.calls().is_empty());

        // Open in Herdr: Herdr removes it, without --force.
        select(&mut picker, "done");
        picker.handle(&key(REMOVE_KEY), &mut client);
        let message = flash(picker.handle(&Event::Text("y".into()), &mut client));
        assert!(message.contains("branch done kept"), "{message}");
        assert_eq!(fake.calls(), vec![vec!["remove".to_string(), "wDone".into(), "false".into()]]);
        assert!(!picker.trees.iter().any(|t| t.branch == "done"));

        // Not open in Herdr: git removes it, also without --force.
        select(&mut picker, "spare");
        picker.handle(&key(REMOVE_KEY), &mut client);
        flash(picker.handle(&key("enter"), &mut client));
        assert!(!Path::new(&(repo.path)("spare")).exists());
    }

    #[test]
    fn focused_cwd_prefers_the_pane_then_the_workspace_checkout() {
        let snapshot = pyjson::loads(r#"{"focused_pane_id": "p2", "focused_workspace_id": "w1",
            "panes": [{"pane_id": "p1", "cwd": "/a"}, {"pane_id": "p2", "cwd": "/b"}],
            "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": "/repo"}}]}"#).unwrap();
        assert_eq!(focused_cwd(&snapshot).as_deref(), Some("/b"));
        let snapshot = pyjson::loads(r#"{"focused_pane_id": "p9", "focused_workspace_id": "w1",
            "workspaces": [{"workspace_id": "w1", "worktree": {"checkout_path": "/repo"}}]}"#).unwrap();
        assert_eq!(focused_cwd(&snapshot).as_deref(), Some("/repo"));
    }

    #[test]
    fn git_errors_read_as_their_fatal_line() {
        let message = "Preparing worktree (new branch 'x')\nfatal: 'x' is not a valid branch name\nhint: See 'git help'";
        assert_eq!(first_line(message), "'x' is not a valid branch name");
    }
}
