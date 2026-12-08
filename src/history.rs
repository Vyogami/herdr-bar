//! Past agent chats, read from each agent's own session store, and resuming
//! one in a new Herdr tab.
//!
//! Only the newest `PER_AGENT` chats of each agent are read, and only the head
//! of each file: the folder and first prompt are always near the top.

use crate::client::{HerdrClient, HerdrError, Result};
use crate::items::{clean_str, shorten_path, Item, ItemInit, KIND_HISTORY};
use crate::pyjson::{self, Value};
use crate::pyos::expanduser;
use crate::textutil::sanitize_terminal;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const PER_AGENT: usize = 200;
const HEAD: u64 = 256 * 1024;
const TAIL: u64 = 16 * 1024;
/// Marks the row of the newest chat in the folder the bar was opened in.
pub const LAST_HERE: &str = "last here · ";
const TITLE_CHARS: usize = 100;

struct Chat {
    agent: &'static str,
    id: String,
    title: String,
    cwd: String,
    when: SystemTime,
}

/// The first `HEAD` bytes of a file as lines (a cut last line just fails to parse).
fn head(path: &Path) -> Vec<String> {
    let mut data = Vec::new();
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else { return Vec::new() };
    if !file.metadata().is_ok_and(|m| m.is_file()) || file.take(HEAD + 1).read_to_end(&mut data).is_err() {
        return Vec::new();
    }
    if data.len() as u64 > HEAD {
        data.truncate(data[..HEAD as usize].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1));
    }
    data.split(|&b| b == b'\n').filter_map(|line| std::str::from_utf8(line).ok().map(String::from)).collect()
}

fn json_lines(path: &Path) -> impl Iterator<Item = Value> {
    head(path).into_iter().filter_map(|line| pyjson::loads(&line).ok())
}

fn newest(mut files: Vec<(PathBuf, SystemTime)>) -> Vec<(PathBuf, SystemTime)> {
    files.sort_by_key(|f| std::cmp::Reverse(f.1));
    files.truncate(PER_AGENT);
    files
}

fn modified(path: &Path) -> Option<SystemTime> {
    let metadata = std::fs::metadata(path).ok()?;
    metadata.is_file().then(|| metadata.modified().ok()).flatten()
}

/// Seconds since the epoch of a UTC "YYYY-MM-DDTHH:MM:SS[.fff]Z" stamp.
fn parse_utc(s: &str) -> Option<SystemTime> {
    let n = |a: usize, b: usize| -> Option<i64> { s.get(a..b)?.parse().ok() };
    if s.as_bytes().get(10) != Some(&b'T') || !matches!(s.as_bytes().get(19), Some(b'.' | b'Z')) {
        return None;
    }
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let y = y - (m <= 2) as i64;
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let days = y.div_euclid(400) * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    let secs = days * 86400 + n(11, 13)? * 3600 + n(14, 16)? * 60 + n(17, 19)?;
    u64::try_from(secs).ok().map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s))
}

/// The last event time in a session file: the final `"timestamp":"…"` in its
/// tail, which is cheap even when the last line is a huge tool result.
fn last_activity(path: &Path) -> Option<SystemTime> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut data = Vec::new();
    file.take(TAIL).read_to_end(&mut data).ok()?;
    let text = String::from_utf8_lossy(&data);
    const KEY: &str = "\"timestamp\":\"";
    let at = text.rfind(KEY)? + KEY.len();
    parse_utc(text.get(at..at + 20)?)
}

fn children(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

fn title_of(text: &str) -> String {
    let first = text.lines().map(clean_str).find(|l| !l.is_empty()).unwrap_or_default();
    sanitize_terminal(&first).chars().take(TITLE_CHARS).collect()
}

fn workspace_scalar(value: &str) -> Option<String> {
    let value = value.trim();
    if value.starts_with('"') {
        return pyjson::loads(value).ok()?.as_str().map(String::from);
    }
    if let Some(value) = value.strip_prefix('\'') {
        return Some(value.strip_suffix('\'')?.replace("''", "'"));
    }
    Some(value.to_string())
}

fn is_block_scalar(value: &str) -> bool {
    let value = value.trim();
    let Some(rest) = value.strip_prefix(['|', '>']) else { return false };
    rest.bytes().all(|b| matches!(b, b'-' | b'+' | b'1'..=b'9'))
}

fn copilot() -> Vec<Chat> {
    let root = PathBuf::from(expanduser("~/.copilot/session-state"));
    let files = children(&root).into_iter().filter_map(|d| {
        let events = d.join("events.jsonl");
        // Copilot cannot resume a session without saved events.
        if std::fs::metadata(&events).ok()?.len() == 0 {
            return None;
        }
        Some((d.join("workspace.yaml"), modified(&events)?))
    });
    newest(files.collect())
        .into_iter()
        .filter_map(|(file, saved)| {
            let when = last_activity(&file.with_file_name("events.jsonl")).unwrap_or(saved);
            let (mut id, mut cwd, mut name, mut in_name_block) = (String::new(), String::new(), String::new(), false);
            for line in head(&file) {
                if in_name_block {
                    if line.starts_with(' ') || line.starts_with('\t') {
                        if name.is_empty() {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                name = trimmed.to_string();
                            }
                        }
                        continue;
                    }
                    if line.trim().is_empty() {
                        continue;
                    }
                    in_name_block = false;
                }
                let Some((key, value)) = line.split_once(": ") else { continue };
                if key == "name" && is_block_scalar(value) {
                    name.clear();
                    in_name_block = true;
                    continue;
                }
                let Some(value) = workspace_scalar(value) else { continue };
                match key {
                    "id" => id = value,
                    "cwd" => cwd = value,
                    "name" => name = value,
                    _ => {}
                }
            }
            (!id.is_empty() && !cwd.is_empty()).then(|| Chat { agent: "copilot", id, title: title_of(&name), cwd, when })
        })
        .collect()
}

/// A user prompt's text from a Claude `message.content` (a string or blocks).
fn claude_text(content: &Value) -> String {
    match content {
        Value::Str(text) => text.clone(),
        Value::List(blocks) => blocks.iter().filter_map(|b| b.get("text").as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn claude(extra_dirs: &[String]) -> Vec<Chat> {
    let primary = std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "~/.claude".into());
    let mut roots = vec![expanduser(&primary)];
    roots.extend(extra_dirs.iter().map(|d| expanduser(d)));
    let mut files = Vec::new();
    for root in roots {
        for project in children(&Path::new(&root).join("projects")) {
            for file in children(&project) {
                if file.extension().is_some_and(|e| e == "jsonl")
                    && !file.file_stem().is_some_and(|s| s.to_string_lossy().starts_with("agent-"))
                {
                    files.extend(modified(&file).map(|when| (file, when)));
                }
            }
        }
    }
    newest(files)
        .into_iter()
        .filter_map(|(file, when)| {
            let (mut id, mut cwd, mut title) = (String::new(), String::new(), String::new());
            for entry in json_lines(&file) {
                if matches!(entry.get("isSidechain"), Value::Bool(true)) {
                    return None;
                }
                if id.is_empty() {
                    id = entry.get("sessionId").as_str().unwrap_or("").to_string();
                }
                if cwd.is_empty() {
                    cwd = entry.get("cwd").as_str().unwrap_or("").to_string();
                }
                // Skip the injected "<command-...>" / "<local-command-...>" turns.
                if title.is_empty() && entry.get("type").as_str() == Some("user") {
                    let text = claude_text(entry.get("message").get("content"));
                    if !text.trim_start().starts_with('<') {
                        title = title_of(&text);
                    }
                }
                if !id.is_empty() && !cwd.is_empty() && !title.is_empty() {
                    break;
                }
            }
            if id.is_empty() {
                id = file.file_stem()?.to_string_lossy().into_owned();
            }
            (!cwd.is_empty() && !title.is_empty()).then_some(Chat { agent: "claude", id, title, cwd, when: last_activity(&file).unwrap_or(when) })
        })
        .collect()
}

fn codex() -> Vec<Chat> {
    let home = std::env::var("CODEX_HOME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| expanduser("~/.codex"));
    // sessions/<year>/<month>/<day>/rollout-*.jsonl
    let mut files = Vec::new();
    for year in children(&Path::new(&home).join("sessions")) {
        for month in children(&year) {
            for day in children(&month) {
                for file in children(&day) {
                    if file.extension().is_some_and(|e| e == "jsonl") {
                        files.extend(modified(&file).map(|when| (file, when)));
                    }
                }
            }
        }
    }
    newest(files)
        .into_iter()
        .filter_map(|(file, when)| {
            let (mut id, mut cwd, mut title) = (String::new(), String::new(), String::new());
            for entry in json_lines(&file) {
                let payload = entry.get("payload");
                match entry.get("type").as_str() {
                    Some("session_meta") if id.is_empty() || cwd.is_empty() => {
                        id = payload.get("id").as_str().unwrap_or("").to_string();
                        cwd = payload.get("cwd").as_str().unwrap_or("").to_string();
                    }
                    Some("event_msg") if title.is_empty() && payload.get("type").as_str() == Some("user_message") => {
                        title = title_of(payload.get("message").as_str().unwrap_or(""));
                    }
                    _ => {}
                }
                if !id.is_empty() && !cwd.is_empty() && !title.is_empty() {
                    break;
                }
            }
            (!id.is_empty() && !cwd.is_empty() && !title.is_empty())
                .then_some(Chat { agent: "codex", id, title, cwd, when: last_activity(&file).unwrap_or(when) })
        })
        .collect()
}

/// `%XX` escapes in a file URI path, decoded as UTF-8.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// "YYYY-MM-DD HH:MM:SS[.fff]+00:00" (SQLite, UTC) as a time.
fn parse_sqlite_utc(s: &str) -> Option<SystemTime> {
    let rest = s.get(19..)?;
    if !(rest.ends_with("+00:00") || rest.ends_with('Z')) || s.as_bytes().get(10) != Some(&b' ') {
        return None;
    }
    parse_utc(&format!("{}T{}Z", s.get(..10)?, s.get(11..19)?))
}

/// Antigravity keeps its conversation index in a SQLite database and the bar
/// has no SQLite library, so this asks the `sqlite3` CLI; without it (or the
/// database) agy simply has no chats.
fn antigravity() -> Vec<Chat> {
    let dir = std::env::var("ANTIGRAVITY_CLI_DIR").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| expanduser("~/.gemini/antigravity-cli"));
    let db = Path::new(&dir).join("conversation_summaries.db");
    if !db.is_file() {
        return Vec::new();
    }
    let query = format!(
        "select conversation_id, replace(replace(title, char(10), ' '), char(13), ' '), workspace_uris, last_modified_time \
         from conversation_summaries where coalesce(parent_conversation_id, '') = '' and step_count > 0 and title <> '' \
         order by last_modified_time desc limit {PER_AGENT}"
    );
    let Ok(mut child) = std::process::Command::new("sqlite3")
        .args(["-readonly", "-separator", "\x1f"])
        .arg(&db)
        .arg(query)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let Some(mut stdout) = child.stdout.take() else { return Vec::new() };
    // Read on a thread so a stuck sqlite3 can be killed after the deadline.
    let reader = std::thread::spawn(move || {
        let mut data = Vec::new();
        let _ = stdout.read_to_end(&mut data);
        data
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while child.try_wait().ok().flatten().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = child.wait();
    let data = reader.join().unwrap_or_default();
    String::from_utf8_lossy(&data)
        .lines()
        .filter_map(|line| {
            let mut f = line.split('\x1f');
            let (id, title, uris, when) = (f.next()?, f.next()?, f.next()?, f.next()?);
            let uris = pyjson::loads(uris).ok()?;
            let cwd = percent_decode(uris.list_or_empty().iter().find_map(|u| u.as_str()?.strip_prefix("file://"))?);
            let title = title_of(title);
            (!title.is_empty() && !cwd.is_empty())
                .then(|| Chat { agent: "agy", id: id.to_string(), title, cwd, when: parse_sqlite_utc(when).unwrap_or(SystemTime::UNIX_EPOCH) })
        })
        .collect()
}

/// Newest first, deduplicated only by exact (agent, session id).
fn newest_unique(mut chats: Vec<Chat>) -> Vec<Chat> {
    chats.sort_by_key(|c| std::cmp::Reverse(c.when));
    let mut seen = std::collections::HashSet::new();
    chats.retain(|c| seen.insert((c.agent, c.id.clone())));
    chats
}

/// Compact time since `when`: 5m, 2h, 3d.
pub fn ago(when: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(when).map(|d| d.as_secs()).unwrap_or(0);
    match secs {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// The folder the bar shows the last segment of; `detail` keeps the full
/// original folder for resuming.
fn subtitle(chat: &Chat) -> String {
    sanitize_terminal(&shorten_path(&chat.cwd))
}

/// `2h`, `3d`, `1w` as a duration.
fn parse_span(text: &str) -> Option<Duration> {
    let unit = match text.chars().last()? {
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        'w' => 7 * 86400,
        _ => return None,
    };
    Some(Duration::from_secs(text[..text.len() - 1].parse::<u64>().ok()?.checked_mul(unit)?))
}

/// The `:h` search split into tokens (`in:`, `agent:`, `since:`, `open:`)
/// and the rest, which fuzzy-matches the title.
#[derive(Default)]
pub struct Filter {
    folder: Option<String>,
    agent: Option<String>,
    since: Option<Duration>,
    open: bool,
    pub rest: String,
}

impl Filter {
    pub fn parse(query: &str) -> Filter {
        let mut filter = Filter::default();
        let mut rest = Vec::new();
        for word in query.split_whitespace() {
            match word.split_once(':') {
                Some(("in", v)) => filter.folder = Some(v.to_lowercase()).filter(|v| !v.is_empty()),
                Some(("agent", v)) => filter.agent = Some(v.to_lowercase()).filter(|v| !v.is_empty()),
                Some(("since", v)) => filter.since = parse_span(v),
                Some(("open", "")) => filter.open = true,
                _ => rest.push(word),
            }
        }
        filter.rest = rest.join(" ");
        filter
    }

    pub fn matches(&self, item: &Item) -> bool {
        let used = item.last_used.and_then(|t| SystemTime::now().duration_since(t).ok());
        self.folder.as_ref().is_none_or(|f| item.detail.to_lowercase().contains(f))
            && self.agent.as_ref().is_none_or(|a| item.agent.as_deref().is_some_and(|i| i.starts_with(a.as_str())))
            && self.since.is_none_or(|span| used.is_some_and(|used| used <= span))
            && (!self.open || item.pane_id.is_some())
    }
}

/// Where the bar was opened and which chats already run in an agent.
#[derive(Default)]
pub struct Context {
    here: String,
    root: String,
    open: Vec<Open>,
}

struct Open {
    agent: String,
    session: String,
    pane: String,
    tab: String,
    workspace: String,
    status: String,
}

impl Context {
    /// From the raw socket answer Herdr last gave; empty (no context) when
    /// the bar runs over the CLI, which keeps no answer.
    pub fn from_answer(answer: &[u8]) -> Context {
        let Ok(value) = pyjson::loads(&String::from_utf8_lossy(answer)) else { return Context::default() };
        let snapshot = value.get("result").get("snapshot");
        Context::from_snapshot(if snapshot.is_null() { &value } else { snapshot })
    }

    pub fn from_snapshot(snapshot: &Value) -> Context {
        let list = |key: &str| match snapshot.get(key) {
            Value::List(items) => items.clone(),
            _ => Vec::new(),
        };
        let text = |value: &Value| value.as_str().unwrap_or("").to_string();
        let focused = snapshot.get("focused_pane_id");
        let here = list("panes").iter().find(|p| p.get("pane_id") == focused).map(|p| text(p.get("cwd"))).unwrap_or_default();
        let workspace = snapshot.get("focused_workspace_id");
        let root = list("workspaces")
            .iter()
            .find(|w| w.get("workspace_id") == workspace)
            .map(|w| text(w.get("worktree").get("checkout_path")))
            .unwrap_or_default();
        let open = list("agents")
            .iter()
            .filter_map(|a| {
                let agent_session = a.get("agent_session");
                let kind = text(agent_session.get("kind"));
                if !kind.is_empty() && kind != "id" {
                    return None;
                }
                let session = text(agent_session.get("value"));
                let agent = text(agent_session.get("agent"));
                let agent = if agent.is_empty() { text(a.get("agent")) } else { agent };
                (!session.is_empty()).then(|| Open {
                    agent,
                    session,
                    pane: text(a.get("pane_id")),
                    tab: text(a.get("tab_id")),
                    workspace: text(a.get("workspace_id")),
                    status: text(a.get("agent_status")),
                })
            })
            .collect();
        Context { here, root, open }
    }

    /// 0: the folder you are in; 1: inside it or the workspace's folder; 2: elsewhere.
    fn rank(&self, cwd: &str) -> u8 {
        let inside = |dir: &str| !dir.is_empty() && Path::new(cwd).starts_with(dir);
        if !self.here.is_empty() && cwd == self.here {
            0
        } else if inside(&self.here) || inside(&self.root) {
            1
        } else {
            2
        }
    }
}

/// Rows for `chats`: this folder's first, newest first within each group. A
/// chat that is open in an agent carries that agent's pane, so Enter can jump to it.
fn rows(chats: Vec<Chat>, context: &Context) -> Vec<Item> {
    let mut chats = newest_unique(chats);
    chats.sort_by_key(|c| context.rank(&c.cwd)); // stable: keeps newest first
    let last_here = chats.first().is_some_and(|c| context.rank(&c.cwd) == 0);
    chats
        .into_iter()
        .enumerate()
        .map(|(index, chat)| {
            let subtitle = subtitle(&chat);
            let mut title = if chat.title.is_empty() { format!("{} chat", chat.agent) } else { chat.title };
            if index == 0 && last_here {
                title = format!("{LAST_HERE}{title}");
            }
            let open = context.open.iter().find(|o| o.session == chat.id && (o.agent.is_empty() || o.agent == chat.agent));
            let some = |text: Option<&String>| text.cloned().filter(|t| !t.is_empty());
            let mut item = Item::new(ItemInit {
                kind: KIND_HISTORY,
                key: format!("history:{}:{}", chat.agent, chat.id),
                title,
                detail: chat.cwd.clone(),
                subtitle,
                workspace_id: open.map(|o| o.workspace.clone()).unwrap_or_default(),
                workspace_label: String::new(),
                tab_id: some(open.map(|o| &o.tab)),
                pane_id: some(open.map(|o| &o.pane)),
                agent: Some(chat.agent.to_string()),
                agent_name: None,
                status: open.map(|o| o.status.clone()).unwrap_or_default(),
                tab_number: None,
                focused: false,
                extra_terms: Vec::new(),
            });
            item.last_used = Some(chat.when);
            item
        })
        .collect()
}

/// Every agent's recent chats as rows.
pub fn load(claude_dirs: &[String], context: &Context) -> Vec<Item> {
    let mut chats: Vec<Chat> = copilot();
    chats.extend(claude(claude_dirs));
    chats.extend(codex());
    chats.extend(antigravity());
    rows(chats, context)
}

/// Only accept IDs that remain literal arguments on both the shell and agent CLI.
fn resume_command(agent: &str, id: &str) -> Option<String> {
    if !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return None;
    }
    let uuid = || {
        id.len() == 36 && id.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
    };
    Some(match agent {
        "copilot" => format!("copilot --resume={}", id),
        "claude" => format!("claude --resume {}", id),
        "codex" if uuid() => format!("codex resume {}", id),
        "agy" if uuid() => format!("agy --conversation {}", id),
        _ => return None,
    })
}

pub fn command_for_item(item: &Item) -> Option<String> {
    let agent = item.agent.as_deref()?;
    let key = item.key.strip_prefix("history:")?.strip_prefix(agent)?.strip_prefix(':')?;
    resume_command(agent, key)
}

/// Run a resume `command` in a new tab or workspace (`place`) at `cwd`.
pub fn resume(client: &HerdrClient, command: &str, cwd: &str, place: &str) -> Result<()> {
    if !Path::new(cwd).is_absolute() || !Path::new(cwd).is_dir() {
        return Err(HerdrError::new(format!("not an available absolute folder: {}", sanitize_terminal(cwd))));
    }
    let tab = client.run_cli(&[place, "create", "--cwd", cwd, "--focus"])?;
    let pane = tab.get("root_pane").map(|p| p.get("pane_id")).and_then(|p| p.as_str().map(String::from));
    let pane = pane.ok_or_else(|| HerdrError::new("herdr did not report the new pane"))?;
    client.run_pane(&pane, command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_commands_refuse_anything_but_a_plain_id() {
        assert_eq!(resume_command("claude", "ab-12_C").as_deref(), Some("claude --resume ab-12_C"));
        assert_eq!(resume_command("copilot", "x").as_deref(), Some("copilot --resume=x"));
        let id = "49931668-e61b-4adc-8039-88b6d84db7fa";
        assert_eq!(resume_command("codex", id), Some(format!("codex resume {id}")));
        assert_eq!(resume_command("codex", "not-a-uuid"), None);
        for bad in ["", "a b", "a;b", "extra:ab-12_C", "-option"] {
            assert!(resume_command("claude", bad).is_none(), "{}", bad);
        }
        assert!(resume_command("agy", "x").is_none());
        let agy = "850107c3-6317-480b-a57c-92da70c5e7bd";
        assert_eq!(resume_command("agy", agy), Some(format!("agy --conversation {agy}")));
    }

    #[test]
    fn subtitle_is_the_folder_and_ago_is_short() {
        let at = |s| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s);
        let chat = Chat { agent: "claude", id: "x".into(), title: "t".into(), cwd: "/work/app".into(), when: at(0) };
        assert_eq!(subtitle(&chat), "/work/app");
        assert_eq!(ago(at(100), at(400)), "5m");
        assert_eq!(ago(at(10 * 86400 - 7300), at(10 * 86400)), "2h");
        assert_eq!(ago(at(7 * 86400), at(10 * 86400)), "3d");
        assert_eq!(ago(at(400), at(100)), "now");
    }

    #[test]
    fn last_activity_is_the_final_timestamp_not_the_file_time() {
        let dir = crate::testutil::TempDir::new();
        let path = dir.path().join("events.jsonl");
        let big = "x".repeat(TAIL as usize * 2);
        let lines = [
            r#"{"type":"a","timestamp":"2026-12-06T11:14:24.892Z"}"#.to_string(),
            format!(r#"{{"type":"b","data":"{big}","timestamp":"2026-12-07T01:02:03Z"}}"#),
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        let secs = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs(last_activity(&path).unwrap()), 1_796_605_323);
        assert_eq!(secs(parse_utc("1970-01-02T00:00:01.5Z").unwrap()), 86401);
        assert!(parse_utc("2026-12-06T11:14:24+05:30").is_none());
        std::fs::write(&path, "no stamp here").unwrap();
        assert!(last_activity(&path).is_none());
    }

    #[test]
    fn query_tokens_filter_chats_and_the_rest_is_the_title() {
        let now = SystemTime::now();
        let chat = |agent, cwd: &str, ago: u64, open: bool| {
            let mut item = rows(
                vec![Chat { agent, id: "x".into(), title: "Fix".into(), cwd: cwd.into(), when: now - Duration::from_secs(ago) }],
                &Context::default(),
            )
            .remove(0);
            item.pane_id = open.then(|| "w1:p1".to_string());
            item
        };
        let items = [chat("copilot", "/work/App", 3600, false), chat("claude", "/other", 3 * 86400, true)];
        let hits = |query: &str| {
            let filter = Filter::parse(query);
            (items.iter().filter(|i| filter.matches(i)).count(), filter.rest)
        };
        assert_eq!(hits("in:app fix"), (1, "fix".to_string()));
        assert_eq!(hits("agent:cl"), (1, String::new()));
        assert_eq!(hits("since:2h"), (1, String::new()));
        assert_eq!(hits("since:1w"), (2, String::new()));
        assert_eq!(hits("open: agent:claude in:other"), (1, String::new()));
        assert_eq!(hits("in: since:x open:"), (1, String::new()));
    }

    #[test]
    fn this_folder_sorts_first_and_open_chats_point_at_their_agent() {
        let snapshot = pyjson::loads(
            r#"{"focused_pane_id":"w1:p1","focused_workspace_id":"w1",
                "panes":[{"pane_id":"w1:p1","cwd":"/work/app"}],
                "workspaces":[{"workspace_id":"w1","worktree":{"checkout_path":"/work"}}],
                "agents":[{"agent_session":{"value":"open-1"},"pane_id":"w1:p2","tab_id":"w1:t2","workspace_id":"w1","agent_status":"working"}]}"#,
        )
        .unwrap();
        let context = Context::from_snapshot(&snapshot);
        let at = |s| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s);
        let chat = |id: &str, cwd: &str, when| Chat { agent: "copilot", id: id.into(), title: id.into(), cwd: cwd.into(), when: at(when) };
        let items = rows(
            vec![chat("other", "/elsewhere", 9), chat("sibling", "/work/lib", 8), chat("open-1", "/work/app", 5), chat("here", "/work/app", 4)],
            &context,
        );
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["last here · open-1", "here", "sibling", "other"]);
        assert_eq!(items[0].pane_id.as_deref(), Some("w1:p2"));
        assert_eq!((items[0].tab_id.as_deref(), items[0].status.as_str()), (Some("w1:t2"), "working"));
        assert!(items[1].pane_id.is_none());
        // Without a snapshot there is no context: plain newest first, nothing marked.
        let plain = rows(vec![chat("a", "/x", 1), chat("b", "/y", 2)], &Context::from_answer(b""));
        assert_eq!(plain[0].title, "b");
    }

    #[test]
    fn dedup_keeps_distinct_sessions_with_same_title_and_drops_duplicate_ids() {
        let at = |s| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s);
        let chat = |id: &str, cwd: &str, when| Chat { agent: "copilot", id: id.into(), title: "Fix".into(), cwd: cwd.into(), when: at(when) };
        let chats = newest_unique(vec![
            chat("old", "/a", 1),
            chat("new", "/a", 3),
            chat("old", "/a", 4),
            chat("other", "/b", 2),
        ]);
        assert_eq!(chats.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["old", "new", "other"]);
        assert_eq!(chats[0].when, at(4));
    }

    #[test]
    fn copilot_parses_yaml_block_scalar_names() {
        let _lock = crate::testutil::env_lock();
        let dir = crate::testutil::TempDir::new();
        let mut env = crate::testutil::EnvVars::new();
        env.set("HOME", dir.path()).set("USERPROFILE", dir.path());
        let session = dir.path().join(".copilot/session-state/s1");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(
            session.join("workspace.yaml"),
            "id: s1\ncwd: /work/app\nname: |-\n  Research task first line\n\n  Second paragraph\nuser_named: false\n",
        )
        .unwrap();
        std::fs::write(session.join("events.jsonl"), "{}\n").unwrap();
        let chats = copilot();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].title, "Research task first line");
    }

    #[test]
    fn claude_prefers_session_id_and_skips_sidechain_files() {
        let _lock = crate::testutil::env_lock();
        let dir = crate::testutil::TempDir::new();
        let mut env = crate::testutil::EnvVars::new();
        env.set("HOME", dir.path()).set("USERPROFILE", dir.path()).set("CLAUDE_CONFIG_DIR", dir.path());
        let project = dir.path().join("projects/p");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("renamed-file.jsonl"),
            r#"{"type":"user","sessionId":"real-session-1","cwd":"/work/app","message":{"content":"Real chat"}}"#,
        )
        .unwrap();
        std::fs::write(
            project.join("agent-sub1.jsonl"),
            r#"{"type":"user","sessionId":"real-session-1","isSidechain":true,"cwd":"/work/app","message":{"content":"Subagent"}}"#,
        )
        .unwrap();
        std::fs::write(
            project.join("sidechain.jsonl"),
            r#"{"type":"user","sessionId":"sub-2","isSidechain":true,"cwd":"/work/app","message":{"content":"Sidechain"}}"#,
        )
        .unwrap();
        let chats = claude(&[]);
        assert_eq!(chats.len(), 1);
        assert_eq!((chats[0].id.as_str(), chats[0].title.as_str()), ("real-session-1", "Real chat"));
    }

    #[test]
    fn open_chat_matching_checks_agent_and_ignores_path_sessions() {
        let snapshot = pyjson::loads(
            r#"{"agents":[
                {"agent_session":{"agent":"claude","kind":"id","value":"s1"},"pane_id":"w1:p1","tab_id":"w1:t1","workspace_id":"w1","agent_status":"idle"},
                {"agent_session":{"agent":"copilot","kind":"path","value":"s2"},"pane_id":"w1:p2","tab_id":"w1:t2","workspace_id":"w1","agent_status":"idle"}
            ]}"#,
        )
        .unwrap();
        let context = Context::from_snapshot(&snapshot);
        let at = |s| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s);
        let items = rows(
            vec![
                Chat { agent: "copilot", id: "s1".into(), title: "Copilot".into(), cwd: "/w".into(), when: at(3) },
                Chat { agent: "claude", id: "s1".into(), title: "Claude".into(), cwd: "/w".into(), when: at(2) },
                Chat { agent: "copilot", id: "s2".into(), title: "Path".into(), cwd: "/w".into(), when: at(1) },
            ],
            &context,
        );
        assert!(items[0].pane_id.is_none());
        assert_eq!(items[1].pane_id.as_deref(), Some("w1:p1"));
        assert!(items[2].pane_id.is_none());
    }

    #[test]
    fn copilot_skips_sessions_without_saved_events() {
        let _lock = crate::testutil::env_lock();
        let dir = crate::testutil::TempDir::new();
        let mut env = crate::testutil::EnvVars::new();
        env.set("HOME", dir.path()).set("USERPROFILE", dir.path());
        for (id, events) in [("with", Some("{}\n")), ("empty", Some("")), ("none", None)] {
            let session = dir.path().join(".copilot/session-state").join(id);
            std::fs::create_dir_all(&session).unwrap();
            std::fs::write(session.join("workspace.yaml"), format!("id: {}\ncwd: /w\nname: n\n", id)).unwrap();
            if let Some(text) = events {
                std::fs::write(session.join("events.jsonl"), text).unwrap();
            }
        }
        assert_eq!(copilot().iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["with"]);
    }

    #[test]
    fn copilot_paths_keep_quoted_characters_and_spaces() {
        assert_eq!(workspace_scalar(r#" "/work/Arun's \"repo\" " "#).as_deref(), Some("/work/Arun's \"repo\" "));
        assert_eq!(workspace_scalar("' /work/Arun''s '").as_deref(), Some(" /work/Arun's "));
        assert_eq!(workspace_scalar("'unterminated"), None);
    }

    #[test]
    fn session_head_ignores_invalid_utf8_and_truncated_tail() {
        let dir = crate::testutil::TempDir::new();
        let path = dir.path().join("session.jsonl");
        let mut data = b"good\n\xff\n".to_vec();
        data.resize(HEAD as usize + 1, b'x');
        std::fs::write(&path, data).unwrap();
        assert_eq!(head(&path), ["good", ""]);
    }

    #[test]
    fn codex_uses_the_original_folder_and_keeps_controls_out_of_the_subtitle() {
        let _lock = crate::testutil::env_lock();
        let dir = crate::testutil::TempDir::new();
        let mut env = crate::testutil::EnvVars::new();
        env.set("HOME", dir.path()).set("USERPROFILE", dir.path()).set("CODEX_HOME", dir.path());
        let month = dir.path().join("sessions/2026/12/06");
        std::fs::create_dir_all(&month).unwrap();
        let lines = [
            r#"{"type":"session_meta","payload":{"id":"49931668-e61b-4adc-8039-88b6d84db7fa","cwd":"/work/Arun\u001b[1A"}}"#,
            "unfinished JSON",
            r#"{"type":"session_meta","payload":{"id":"49931668-e61b-4adc-8039-88b6d84db7fa","cwd":"/work/other"}}"#,
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"Fix login"}}"#,
        ];
        std::fs::write(month.join("rollout.jsonl"), lines.join("\n")).unwrap();
        let mut items = load(&[], &Context::default());
        let item = &mut items[0];
        assert_eq!(item.title, "Fix login");
        assert_eq!(item.detail, "/work/Arun\u{1b}[1A");
        assert_eq!(item.subtitle, "/work/Arun");
        assert!(item.last_used.is_some());
        assert!(command_for_item(item).is_some());
        item.key = item.key.replacen("history:codex:", "history:codex:extra:", 1);
        assert!(command_for_item(item).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn session_reader_skips_named_pipes() {
        use std::os::unix::ffi::OsStrExt;
        let dir = crate::testutil::TempDir::new();
        let path = dir.path().join("session.jsonl");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!(modified(&path), None);
        assert!(head(&path).is_empty());
    }

    #[test]
    fn claude_chats_come_from_the_first_prompt_and_folder() {
        let dir = std::env::temp_dir().join(format!("herdr-bar-history-{}", std::process::id()));
        let project = dir.join("projects/p");
        std::fs::create_dir_all(&project).unwrap();
        let lines = [
            r#"{"type":"user","cwd":"/work/app","message":{"content":"<command-name>/x</command-name>"}}"#,
            r#"{"type":"user","cwd":"/work/app","message":{"content":[{"type":"text","text":"fix the login bug"}]}}"#,
        ];
        std::fs::write(project.join("abc-123.jsonl"), lines.join("\n")).unwrap();
        let chats = claude(&[dir.to_string_lossy().into_owned()]);
        std::fs::remove_dir_all(&dir).unwrap();
        let chat = chats.iter().find(|c| c.id == "abc-123").unwrap();
        assert_eq!((chat.cwd.as_str(), chat.title.as_str()), ("/work/app", "fix the login bug"));
    }

    #[test]
    fn antigravity_chats_come_from_the_summaries_database() {
        if std::process::Command::new("sqlite3").arg("-version").output().is_err() {
            eprintln!("sqlite3 not on PATH; skipping");
            return;
        }
        let _lock = crate::testutil::env_lock();
        let dir = crate::testutil::TempDir::new();
        let mut env = crate::testutil::EnvVars::new();
        env.set("ANTIGRAVITY_CLI_DIR", dir.path());
        assert!(antigravity().is_empty());
        let (a, b, c, d) = (
            "850107c3-6317-480b-a57c-92da70c5e7bd",
            "11111111-6317-480b-a57c-92da70c5e7bd",
            "22222222-6317-480b-a57c-92da70c5e7bd",
            "33333333-6317-480b-a57c-92da70c5e7bd",
        );
        let sql = format!(
            "create table conversation_summaries(conversation_id text primary key, title text, step_count int, \
             last_modified_time text, workspace_uris text, parent_conversation_id text);\
             insert into conversation_summaries values\
             ('{a}','High CPU',63,'2026-12-08 07:43:05.150431612+00:00','[\"file:///home/my%20dir\"]',''),\
             ('{b}','Subagent',5,'2026-12-08 07:44:05.1+00:00','[\"file:///home/x\"]','{a}'),\
             ('{c}','',5,'2026-12-08 07:45:05.1+00:00','[\"file:///home/x\"]',NULL),\
             ('{d}','Empty',0,'2026-12-08 07:46:05.1+00:00','[\"file:///home/x\"]',NULL);"
        );
        let made = std::process::Command::new("sqlite3").arg(dir.path().join("conversation_summaries.db")).arg(sql).status().unwrap();
        assert!(made.success());
        let chats = antigravity();
        assert_eq!(chats.len(), 1);
        let chat = &chats[0];
        assert_eq!((chat.agent, chat.id.as_str(), chat.title.as_str(), chat.cwd.as_str()), ("agy", a, "High CPU", "/home/my dir"));
        assert_eq!(chat.when.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs(), 1_796_715_785);

        let items = rows(chats, &Context::default());
        assert_eq!(command_for_item(&items[0]), Some(format!("agy --conversation {a}")));
        assert!(Filter::parse("agent:agy").matches(&items[0]));
        assert!(!Filter::parse("agent:claude").matches(&items[0]));
        assert_eq!(crate::render::capitalize("agy"), "Agy");
        assert_eq!(crate::icons::hint_role("", "agy"), Some(crate::icons::Role::Agent));
    }

    #[test]
    fn titles_are_the_first_nonblank_line_cut_short() {
        assert_eq!(title_of("\n  fix the bug \nmore"), "fix the bug");
        assert_eq!(title_of(&"x".repeat(500)).len(), TITLE_CHARS);
    }
}
