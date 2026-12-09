//! Launch an agent in a folder: `+`, then folder ⏎, agent ⏎, place ⏎.
//!
//! The last folders, agent and place are remembered, so an open bar, `+` and
//! three Enters start the same agent in the same folder again.

use crate::client::{dict, HerdrClient, HerdrError, Result};
use crate::config::Config;
use crate::icons;
use crate::items::shorten_path;
use crate::keys::{Event, MouseKind};
use crate::mru::write_atomic;
use crate::pyjson::{self, Map, Value};
use crate::render::{self, Segment};
use crate::textutil::{sanitize, sanitize_terminal};
use crate::theme::Theme;
use std::path::{Path, PathBuf, MAIN_SEPARATOR_STR};

pub const PREFIX_TARGET: &str = "launch";
const PLACES: &[(&str, &str)] = &[("tab", "new tab"), ("workspace", "new workspace")];
const MAX_RECENT: usize = 30;
const MAX_LISTED: usize = 200;
const MAX_SEEDED: usize = 12;
const REPO_TAG: &str = " (repo)";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Stage {
    Folder,
    Agent,
    Place,
}

pub enum Step {
    Stay,
    /// Leave launch mode, back to the bar.
    Back,
    /// Close the bar: launched, or asked to quit.
    Close,
    Flash(String),
}

pub struct Launch {
    pub stage: Stage,
    pub text: String,
    /// Values for the current stage: absolute folders, agent kinds, places.
    pub choices: Vec<String>,
    pub selected: usize,
    offset: usize,
    folder: String,
    agent: String,
    agents: Option<Vec<String>>,
    memory: Memory,
    force_ask: bool,
    place_back: Stage,
    /// A chat's resume command: the place stage runs it instead of starting an agent.
    resume: Option<String>,
    /// A pane that already exists (a freshly opened worktree's): the agent
    /// starts there and there is no place to ask for.
    pane: Option<String>,
    /// The (folder, place, pane) a failed start left as a shell; a retry reuses it.
    orphan: Option<(String, String, String)>,
    open_folders: Vec<String>,
    history_folders: Vec<String>,
    history_rx: Option<std::sync::mpsc::Receiver<Vec<String>>>,
    discovery: Option<crate::discover::Discovery>,
    repos: std::sync::Arc<Vec<crate::discover::Repo>>,
}

impl Launch {
    pub fn new(state_dir: Option<PathBuf>) -> Launch {
        let mut launch = Launch {
            stage: Stage::Folder,
            text: String::new(),
            choices: Vec::new(),
            selected: 0,
            offset: 0,
            folder: String::new(),
            agent: String::new(),
            agents: None,
            memory: Memory::load(state_dir.map(|d| d.join("launch.json"))),
            force_ask: false,
            place_back: Stage::Agent,
            resume: None,
            pane: None,
            orphan: None,
            open_folders: Vec::new(),
            history_folders: Vec::new(),
            history_rx: None,
            discovery: None,
            repos: Default::default(),
        };
        launch.refilter();
        launch
    }

    /// List git repos found under the configured roots in the folder stage.
    pub fn with_discovery(mut self, state_dir: Option<PathBuf>, config: &Config) -> Launch {
        let discovery = crate::discover::Discovery::start(state_dir, crate::discover::Settings::from_config(config));
        self.repos = discovery.repos();
        self.discovery = Some(discovery);
        self.refilter();
        self
    }

    /// Seed the recent folders: those of open panes and agents, then of past
    /// chats (`history` is None while a thread is still reading them).
    pub fn with_recents(mut self, open: Vec<String>, history: Option<Vec<String>>, pending: Option<std::sync::mpsc::Receiver<Vec<String>>>) -> Launch {
        self.open_folders = open;
        self.history_folders = history.unwrap_or_default();
        self.history_rx = pending;
        self.refilter();
        self
    }

    /// launch.json folders, then open folders, then chat folders: existing
    /// directories only, without repeats, at most `MAX_SEEDED`.
    fn recents(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        self.memory.folders.iter().chain(&self.open_folders).chain(&self.history_folders)
            .map(|f| if f.len() > 1 { f.trim_end_matches(std::path::is_separator) } else { f.as_str() })
            .filter(|f| Path::new(f).is_absolute() && seen.insert(f.to_string()) && Path::new(f).is_dir())
            .take(MAX_SEEDED)
            .map(String::from)
            .collect()
    }

    /// Pick up a finished scan, keeping the highlighted folder; true to redraw.
    pub fn poll_discovery(&mut self) -> bool {
        let history = self.history_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(folders) = &history {
            self.history_folders = folders.clone();
            self.history_rx = None;
        }
        let scanned = self.discovery.as_mut().is_some_and(|d| d.changed());
        if !scanned && history.is_none() {
            return false;
        }
        if let Some(discovery) = &self.discovery {
            self.repos = discovery.repos();
        }
        if self.stage == Stage::Folder {
            let keep = self.choices.get(self.selected).cloned();
            self.refilter();
            if let Some(at) = keep.and_then(|k| self.choices.iter().position(|c| *c == k)) {
                self.selected = at;
            }
        }
        true
    }

    /// Ask only which agent to start in `pane_id`, which sits in `folder`.
    /// `launch_agent` is honoured, so this may start it at once; None when
    /// there is nothing left to ask.
    pub fn for_pane(
        state_dir: Option<PathBuf>, folder: String, pane_id: String, client: &mut HerdrClient, config: &Config,
    ) -> (Option<Launch>, Step) {
        let mut launch = Launch::new(state_dir);
        launch.pane = Some(pane_id);
        launch.choices = vec![folder];
        launch.selected = 0;
        let step = launch.advance(client, config, false);
        let asking = launch.stage == Stage::Agent && !matches!(step, Step::Close);
        (asking.then_some(launch), step)
    }

    /// Ask only where to resume `command` in `folder`.
    pub fn for_resume(state_dir: Option<PathBuf>, command: String, folder: String) -> Launch {
        let mut launch = Launch::new(state_dir);
        launch.stage = Stage::Place;
        launch.folder = folder;
        launch.resume = Some(command);
        launch.refilter();
        launch
    }

    pub fn handle(&mut self, event: &Event, client: &mut HerdrClient, config: &Config) -> Step {
        match event {
            Event::Text(text) | Event::Paste(text) => {
                self.text.push_str(&sanitize(text, " "));
                self.refilter();
            }
            Event::Key(name) => match name.as_str() {
                name if self.stage == Stage::Folder && name == config.ask_key => return self.advance(client, config, true),
                "ctrl+c" | "ctrl+q" => return Step::Close,
                "esc" | "ctrl+g" => return self.back(),
                "enter" => return self.advance(client, config, false),
                "up" | "ctrl+p" | "ctrl+k" => self.move_by(-1),
                "down" | "ctrl+n" | "ctrl+j" => self.move_by(1),
                "tab" if self.stage == Stage::Folder => {
                    // Shell-style completion: descend into the selected folder.
                    if let Some(folder) = self.choices.get(self.selected) {
                        self.text = folder.clone();
                        if !self.text.ends_with(std::path::is_separator) {
                            self.text.push_str(MAIN_SEPARATOR_STR);
                        }
                        self.refilter();
                    }
                }
                "backspace" if self.text.is_empty() => return self.back(),
                "backspace" => {
                    self.text.pop();
                    self.refilter();
                }
                "ctrl+w" => {
                    let trimmed = self.text.trim_end_matches(['/', '\\', ' ']);
                    let cut = trimmed.rfind(['/', '\\', ' ']).map(|i| i + 1).unwrap_or(0);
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
        Step::Stay
    }

    fn back(&mut self) -> Step {
        self.text.clear();
        self.stage = match self.stage {
            Stage::Folder => return Step::Back,
            Stage::Agent if self.pane.is_some() => return Step::Back,
            Stage::Agent => Stage::Folder,
            Stage::Place if self.resume.is_some() => return Step::Back,
            Stage::Place => self.place_back,
        };
        self.refilter();
        Step::Stay
    }

    fn advance(&mut self, client: &mut HerdrClient, config: &Config, force_ask: bool) -> Step {
        let Some(choice) = self.choices.get(self.selected).cloned() else {
            return Step::Flash(match self.stage {
                Stage::Folder => "no such folder".into(),
                Stage::Agent => "no installed agent matches".into(),
                Stage::Place => "pick a tab or a workspace".into(),
            });
        };
        match self.stage {
            Stage::Folder => {
                if self.agents.is_none() {
                    match installed_agents(client) {
                        Ok(agents) => self.agents = Some(agents),
                        Err(error) => return Step::Flash(error.message),
                    }
                }
                self.text.clear();
                self.folder = choice;
                self.force_ask = force_ask;
                self.stage = Stage::Agent;
                self.refilter();
                if !self.force_ask {
                    let configured = Self::folder_agent(&self.folder, &config.launch_agent_by_folder).or_else(|| {
                        match config.launch_agent.as_str() {
                            "ask" => None,
                            "last" => Some(self.memory.agent.as_str()).filter(|agent| !agent.is_empty()),
                            kind => Some(kind),
                        }
                    });
                    if let Some(kind) = configured {
                        if !self.choices.iter().any(|agent| agent == kind) {
                            return Step::Flash(format!("{kind} is not available; choose an agent"));
                        }
                        self.agent = kind.to_string();
                        self.place_back = Stage::Folder;
                        return self.choose_place(config.launch_place, client);
                    }
                }
            }
            Stage::Agent => {
                self.agent = choice;
                self.place_back = Stage::Agent;
                return self.choose_place(config.launch_place.filter(|_| !self.force_ask), client);
            }
            Stage::Place => return self.start_at(&choice, client),
        }
        Step::Stay
    }

    pub fn choose_place(&mut self, place: Option<&str>, client: &mut HerdrClient) -> Step {
        if self.pane.is_some() {
            return self.start_at("", client);
        }
        self.stage = Stage::Place;
        self.text.clear();
        self.refilter();
        if let Some(place) = place {
            self.start_at(place, client)
        } else {
            Step::Stay
        }
    }

    fn start_at(&mut self, place: &str, client: &mut HerdrClient) -> Step {
        let started = match &self.resume {
            Some(command) => crate::history::resume(client, command, &self.folder, place),
            None => match &self.pane {
                Some(pane_id) => start_agent(client, &self.agent, pane_id),
                None => self.start(client, place),
            },
        };
        if let Err(error) = started {
            return Step::Flash(error.message);
        }
        if self.resume.is_none() {
            let place = if self.pane.is_some() { self.memory.place.clone() } else { place.to_string() };
            self.memory.remember(&self.folder, &self.agent, &place);
        }
        Step::Close
    }

    fn scroll(&mut self, delta: isize) {
        self.selected = (self.selected as isize + delta).clamp(0, self.choices.len() as isize - 1).max(0) as usize;
    }

    fn move_by(&mut self, delta: isize) {
        if !self.choices.is_empty() {
            self.selected = (self.selected as isize + delta).rem_euclid(self.choices.len() as isize) as usize;
        }
    }

    /// Rebuild the choices for the text, selecting the remembered default.
    fn refilter(&mut self) {
        let needle = self.text.to_lowercase();
        let filtered = |values: &mut dyn Iterator<Item = String>| -> Vec<String> {
            values.filter(|v| v.to_lowercase().contains(&needle)).collect()
        };
        let (choices, default) = match self.stage {
            Stage::Folder => {
                (folder_choices_in(&self.text, &self.recents(), &crate::pyos::path_home(), &self.repos), String::new())
            }
            Stage::Agent => {
                let agents = self.agents.clone().unwrap_or_default();
                (filtered(&mut agents.into_iter()), self.memory.agent.clone())
            }
            Stage::Place => {
                (filtered(&mut PLACES.iter().map(|(value, _)| value.to_string())), self.memory.place.clone())
            }
        };
        self.selected = choices.iter().position(|c| *c == default).unwrap_or(0);
        self.offset = 0;
        self.choices = choices;
    }

    pub fn prompt(&self) -> (&'static str, String) {
        match self.stage {
            Stage::Folder => ("folder to start an agent in…", "+ launch".into()),
            Stage::Agent => ("which agent…", format!("+ {}", sanitize_terminal(&shorten_path(&self.folder)))),
            Stage::Place => ("open it in…", format!("+ {} in {}", sanitize_terminal(&self.agent), sanitize_terminal(&shorten_path(&self.folder)))),
        }
    }

    pub fn hints<'a>(&self, ask_key: &'a str) -> Vec<(&'a str, &'static str)> {
        let confirm = if self.resume.is_some() {
            "resume"
        } else if self.stage == Stage::Place || self.pane.is_some() {
            "launch"
        } else {
            "next"
        };
        let mut hints = vec![("↑↓", "move"), ("⏎", confirm)];
        if self.stage == Stage::Folder {
            hints.push((ask_key, "ask"));
            hints.push(("⇥", "complete"));
        }
        hints.push(("esc", "back"));
        hints
    }

    fn folder_agent<'a>(folder: &str, rules: &'a [(PathBuf, String)]) -> Option<&'a str> {
        if rules.is_empty() {
            return None;
        }
        let folder = std::fs::canonicalize(folder).ok()?;
        rules.iter().filter_map(|(prefix, kind)| {
            let prefix = std::fs::canonicalize(prefix).ok()?;
            folder.starts_with(&prefix).then(|| (prefix.components().count(), kind.as_str()))
        }).max_by_key(|(length, _)| *length).map(|(_, kind)| kind)
    }

    pub fn rows(&mut self, theme: &Theme, width: isize, height: isize) -> Vec<String> {
        let height = height.max(1) as usize;
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + height {
            self.offset = self.selected + 1 - height;
        }
        let label = |value: &str| -> String {
            match self.stage {
                Stage::Folder => shorten_path(value),
                Stage::Agent => value.to_string(),
                Stage::Place => PLACES.iter().find(|(v, _)| *v == value).map(|(_, l)| l.to_string()).unwrap_or_default(),
            }
        };
        self.choices
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(height)
            .map(|(index, value)| {
                let selected = index == self.selected;
                let role = if self.stage == Stage::Agent { render::agent_role(Some(value)) } else { "text" };
                let is_repo = self.stage == Stage::Folder && self.repos.iter().any(|r| r.path == *value);
                let icon = icons::cell(theme.icon_set, match self.stage {
                    Stage::Folder if is_repo => icons::Role::Repo,
                    Stage::Folder => icons::Role::Folder,
                    Stage::Agent => icons::Role::Agent,
                    Stage::Place => icons::Role::New,
                });
                // Without icons, a discovered repo says so in words.
                let tag = if is_repo && icon.is_empty() { REPO_TAG } else { "" };
                render::picker_row(theme, width, selected, Segment::new("", " "), vec![
                    Segment::new("unknown", icon),
                    Segment::bold(role, sanitize_terminal(&label(value)), selected),
                    Segment::new("muted", tag),
                ])
            })
            .collect()
    }
}

/// Folders for the typed text: an exact match, recent folders containing it,
/// then subfolders completing its last segment. `~` and relative text are
/// read from `home`.
#[cfg(test)]
pub fn folder_choices(text: &str, recents: &[String], home: &str) -> Vec<String> {
    folder_choices_in(text, recents, home, &[])
}

/// `folder_choices` plus discovered `repos`. A typed absolute or `~` path
/// behaves as before; other text also fuzzy-matches repos, and no text lists
/// recents then repos.
pub fn folder_choices_in(text: &str, recents: &[String], home: &str, repos: &[crate::discover::Repo]) -> Vec<String> {
    if repos.is_empty() || crate::discover::is_path_text(text) {
        return plain_folder_choices(text, recents, home);
    }
    let mut out = Vec::new();
    if !text.is_empty() {
        let typed = Path::new(home).join(text);
        if typed.is_absolute() && typed.is_dir() {
            out.extend(typed.into_os_string().into_string().ok());
        }
    }
    out.extend(crate::discover::candidates(text, recents, repos, home, MAX_LISTED));
    if !text.is_empty() {
        out.extend(plain_folder_choices(text, &[], home));
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|path| seen.insert(path.clone()));
    out.truncate(MAX_LISTED);
    out
}

fn plain_folder_choices(text: &str, recents: &[String], home: &str) -> Vec<String> {
    let resolve = |text: &str| -> PathBuf {
        if text == "~" {
            PathBuf::from(home)
        } else if let Some(rest) = text.strip_prefix('~').filter(|s| s.starts_with(std::path::is_separator)) {
            Path::new(home).join(rest.trim_start_matches(std::path::is_separator))
        } else {
            Path::new(home).join(text)
        }
    };
    let needle = text.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    let typed = resolve(text);
    if !text.is_empty() && typed.is_absolute() && typed.is_dir() {
        out.extend(typed.into_os_string().into_string().ok());
    }
    out.extend(
        recents.iter().filter(|r| {
            (r.to_lowercase().contains(&needle) || shorten_path(r).to_lowercase().contains(&needle))
                && Path::new(r).is_absolute() && Path::new(r).is_dir()
        }).cloned(),
    );
    // Complete the last segment inside the folder before it.
    let (head, prefix) = match text.rfind(std::path::is_separator) {
        Some(at) => (&text[..=at], text[at + 1..].to_lowercase()),
        None => ("", needle.clone()),
    };
    if let Ok(entries) = std::fs::read_dir(resolve(head)) {
        let mut found: Vec<String> = entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                name.starts_with(&prefix) && (!name.starts_with('.') || prefix.starts_with('.'))
            })
            // metadata() follows symlinks, so a linked folder counts.
            .filter(|entry| std::fs::metadata(entry.path()).map(|m| m.is_dir()).unwrap_or(false))
            .filter_map(|entry| entry.path().into_os_string().into_string().ok())
            .collect();
        found.sort_by_key(|path| path.to_lowercase());
        out.extend(found);
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|path| seen.insert(path.clone()));
    out.truncate(MAX_LISTED);
    out
}

/// Herdr's detectable agents whose canonical executable is on PATH.
fn installed_agents(client: &mut HerdrClient) -> Result<Vec<String>> {
    let result = client.call("server.agent_manifests", dict(&[]), &["server", "agent-manifests", "--json"])?;
    let kinds: Vec<String> = match result.get("manifests") {
        Some(Value::List(manifests)) => {
            manifests.iter().filter_map(|m| m.get("agent").as_str().map(String::from)).collect()
        }
        _ => return Err(HerdrError::new("herdr listed no agent manifests")),
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let suffixes: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    Ok(kinds
        .into_iter()
        .filter(|kind| {
            dirs.iter().any(|dir| suffixes.iter().any(|s| crate::opener::is_executable_file(&dir.join(format!("{kind}{s}")))))
        })
        .collect())
}

impl Launch {
    /// Open a tab or workspace in the folder, then start the agent in its first pane.
    fn start(&mut self, client: &mut HerdrClient, place: &str) -> Result<()> {
        let (folder, agent) = (self.folder.clone(), self.agent.clone());
        let reuse = self.orphan.take().filter(|(f, p, _)| *f == folder && p == place).map(|(_, _, pane)| pane);
        let pane_id = match reuse {
            Some(pane) => pane,
            None => create(client, &folder, place)?,
        };
        if let Err(e) = start_agent(client, &agent, &pane_id) {
            self.orphan = Some((folder, place.to_string(), pane_id));
            return Err(HerdrError::new(format!("{agent} did not start: {} (new {place} left as a shell)", e.message)));
        }
        client.focus_pane(&pane_id)
    }
}

/// Open an unfocused tab or workspace in `folder` and return its shell pane,
/// so a start error still lands in this bar's footer.
fn create(client: &mut HerdrClient, folder: &str, place: &str) -> Result<String> {
    if !Path::new(folder).is_absolute() || !Path::new(folder).is_dir() {
        return Err(HerdrError::new("launch folder is no longer available"));
    }
    let params = dict(&[("cwd", Value::str(folder)), ("focus", Value::Bool(false))]);
    let created = client.call(&format!("{place}.create"), params, &[place, "create", "--cwd", folder, "--no-focus"])?;
    created
        .get("root_pane")
        .and_then(|p| p.get("pane_id").as_str())
        .map(String::from)
        .ok_or_else(|| HerdrError::new(format!("herdr created the {place} without a pane")))
}

/// Herdr agent names: lowercase slug, 1-32 chars. Pane ids like `wP:p1` are mixed case.
fn agent_name(pane_id: &str, attempt: usize) -> String {
    let slug: String = pane_id.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let name = format!("launch-{slug}");
    let name = if attempt == 0 { name } else { format!("{name}-{attempt}") };
    name.chars().take(32).collect()
}

/// Start `agent` in the shell pane `pane_id`, retrying briefly while the
/// shell is not ready yet or the name is held by an older agent.
fn start_agent(client: &mut HerdrClient, agent: &str, pane_id: &str) -> Result<()> {
    let mut starter = client.clone();
    // The usual socket deadline is shorter than Herdr's readiness check.
    starter.timeout = starter.timeout.max(31.0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut attempt = 0;
    loop {
        let name = agent_name(pane_id, attempt);
        let error = match starter.call(
            "agent.start",
            dict(&[("name", Value::str(name.clone())), ("kind", Value::str(agent)), ("pane_id", Value::str(pane_id))]),
            &["agent", "start", &name, "--kind", agent, "--pane", pane_id],
        ) {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        // shortcut: herdr's error codes are dropped by HerdrClient::unwrap, so match its messages.
        let taken = error.message.contains("is already used");
        let busy = error.message.contains("not an available shell");
        if !(taken || busy) || std::time::Instant::now() >= deadline {
            return Err(error);
        }
        if taken {
            attempt += 1;
        } else {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
}

/// The launch defaults, kept in `launch.json` beside `recent.json`.
struct Memory {
    path: Option<PathBuf>,
    folders: Vec<String>,
    agent: String,
    place: String,
}

impl Memory {
    fn load(path: Option<PathBuf>) -> Memory {
        let data = path.as_deref().and_then(pyjson::read_file).unwrap_or(Value::Null);
        let text = |key: &str| data.get(key).as_str().unwrap_or("").to_string();
        let folders = data.get("folders").list_or_empty().iter().filter_map(|f| f.as_str().map(String::from)).collect();
        Memory { folders, agent: text("agent"), place: text("place"), path }
    }

    fn remember(&mut self, folder: &str, agent: &str, place: &str) {
        self.folders.retain(|f| f != folder);
        self.folders.insert(0, folder.to_string());
        self.folders.truncate(MAX_RECENT);
        self.agent = agent.to_string();
        self.place = place.to_string();
        let Some(path) = &self.path else { return };
        let mut map = Map::new();
        map.insert("folders", Value::List(self.folders.iter().cloned().map(Value::str).collect()));
        map.insert("agent", Value::str(agent));
        map.insert("place", Value::str(place));
        // Losing the defaults is not worth failing a launch over.
        let _ = write_atomic(path, ".launch-", ".json", pyjson::dumps(&Value::Dict(map), false).as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn home() -> (TempDir, String) {
        let dir = TempDir::new();
        for name in ["code", "Coffee", ".hidden", "docs"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        std::fs::write(dir.path().join("cobol.txt"), "").unwrap();
        let home = dir.path().to_string_lossy().into_owned();
        (dir, home)
    }

    #[test]
    fn folders_complete_the_last_segment_skipping_files_and_hidden_ones() {
        let (_dir, home) = home();
        let names = |text: &str| -> Vec<String> {
            folder_choices(text, &[], &home).iter().map(|p| crate::pyos::basename(p).to_string()).collect()
        };
        assert_eq!(names("co"), ["code", "Coffee"]);
        assert_eq!(names(&format!("{home}/"))[1..], ["code", "Coffee", "docs"]);
        assert_eq!(names(".h"), [".hidden"]);
        // An exact folder comes first, before its own children.
        assert_eq!(names("docs")[0], "docs");
    }

    #[cfg(unix)]
    #[test]
    fn recent_folders_lead_and_are_not_repeated() {
        let (_dir, home) = home();
        let code = format!("{home}/code");
        let coffee = format!("{home}/Coffee");
        let found = folder_choices("co", &[coffee.clone(), "relative-co".into(), format!("{home}/gone-code")], &home);
        assert_eq!(found, [coffee, code]);
    }

    #[test]
    fn discovered_repos_lead_an_empty_query_and_typed_paths_keep_completing() {
        let (dir, home) = home();
        let repo = |name: &str, mtime| crate::discover::Repo { path: format!("{home}/{name}"), mtime };
        let repos = [repo("docs", 9), repo("code", 5)];
        let recents = [format!("{home}/code")];
        assert_eq!(folder_choices_in("", &recents, &home, &repos), [format!("{home}/code"), format!("{home}/docs")]);
        assert_eq!(folder_choices_in("dcs", &[], &home, &repos)[0], format!("{home}/docs"));
        let typed = format!("{home}/");
        assert_eq!(folder_choices_in(&typed, &[], &home, &repos), folder_choices(&typed, &[], &home));
        drop(dir);
    }

    #[test]
    fn recents_are_launch_json_then_open_then_chat_folders_without_repeats_capped() {
        let (_dir, home) = home();
        let dir = |name: &str| format!("{home}/{name}");
        let state = TempDir::new();
        let mut memory = Memory::load(Some(state.path().join("launch.json")));
        memory.remember(&dir("code"), "sh", "tab");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut launch = Launch::new(Some(state.path().into()))
            .with_recents(vec![dir("docs"), format!("{}/", dir("code")), "/gone".into()], None, Some(rx));
        assert_eq!(launch.recents(), [dir("code"), dir("docs")]);
        assert_eq!(launch.choices[..2], [dir("code"), dir("docs")]);
        tx.send(vec![dir("Coffee"), dir("docs")]).unwrap();
        assert!(launch.poll_discovery());
        assert_eq!(launch.recents(), [dir("code"), dir("docs"), dir("Coffee")]);
        assert_eq!(launch.choices[..3], [dir("code"), dir("docs"), dir("Coffee")]);
    }

    #[cfg(unix)]
    #[test]
    fn exact_folders_keep_root_and_unix_backslashes() {
        let (dir, home) = home();
        let folder = dir.path().join("repo\\");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(folder_choices("repo\\", &[], &home).first().map(String::as_str), folder.to_str());
        assert_eq!(folder_choices("/", &[], &home)[0], "/");
    }

    #[test]
    fn launch_labels_do_not_emit_path_controls() {
        let mut launch = Launch::new(None);
        launch.stage = Stage::Agent;
        launch.folder = "/tmp/repo\u{1b}[1A\u{009b}".into();
        assert!(!launch.prompt().1.contains(char::is_control));
    }

    #[test]
    fn tab_completes_the_actual_folder_not_its_display_label() {
        let (dir, home) = home();
        let _lock = crate::testutil::env_lock();
        let mut env = crate::testutil::EnvVars::new();
        env.set("HOME", dir.path().join("co")).set("USERPROFILE", dir.path().join("co"));
        let mut launch = Launch::new(None);
        launch.choices = vec![dir.path().join("code").to_str().unwrap().to_string()];
        let mut client = HerdrClient::new(None, 1.0, false);
        launch.handle(&Event::Key("tab".into()), &mut client, &Config::default());
        assert_eq!(launch.text, format!("{home}{MAIN_SEPARATOR_STR}code{MAIN_SEPARATOR_STR}"));
    }
    #[test]
    fn launch_remembers_folder_agent_and_place_as_defaults() {
        let dir = TempDir::new();
        let mut memory = Memory::load(Some(dir.path().join("launch.json")));
        memory.remember("/a", "claude", "workspace");
        memory.remember("/b", "codex", "tab");
        memory.remember("/a", "codex", "tab");
        let memory = Memory::load(Some(dir.path().join("launch.json")));
        assert_eq!(memory.folders, ["/a", "/b"]);
        assert_eq!((memory.agent.as_str(), memory.place.as_str()), ("codex", "tab"));
    }
}
