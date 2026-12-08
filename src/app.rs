//! The bar itself: state, key handling, and the draw loop.

use crate::age::{elapsed_seconds_many, pid_for};
use crate::client::{HerdrClient, Result};
use crate::config::Config;
use crate::fuzzy::{match_prepared, split_query, Match, Term};
use crate::fxhash::FxHashMap;
use crate::items::{build_action_items, build_items, build_pane_items, Item, KIND_ACTION, KIND_AGENT, KIND_HISTORY, KIND_PANE, KIND_SPACE, KIND_TAB, PLATFORM};
use crate::keys::{Event, KeyDecoder, MouseKind};
use crate::launch::{self, Launch, Step};
use crate::settings;
use crate::worktree;
use crate::mru::Recents;
use crate::paint::Painter;
use crate::pystr;
use crate::pyjson::Value;
use crate::render::{self, compute_layout, scrollbar_column, Layout, Row, Tree};
use crate::term::Terminal;
use crate::textutil::{display_width, pad, sanitize, sanitize_terminal, truncate};
use crate::theme::Theme;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Instant;

/// The filters, in `tab` order. "action" only exists with the action rows,
/// so it stays last: without them, `tab` cycles through the rest.
pub const SCOPES: &[&str] = &["all", "agent", "pane", "tab", "blocked", "action"];

/// The chat-history filters: all of them, or one agent's. Not part of the
/// `tab` cycle, and loaded from disk only once one is used.
pub const HISTORY_SCOPES: &[&str] = &["history", "copilot", "claude", "codex", "agy"];
pub const PREFIX_HELP_SIGIL: &str = "?";

pub fn known_scope(name: &str) -> Option<&'static str> {
    SCOPES.iter().chain(HISTORY_SCOPES).copied().find(|scope| *scope == name)
}

fn is_history(scope: &str) -> bool {
    HISTORY_SCOPES.contains(&scope)
}

fn scope_label(scope: &str) -> &'static str {
    match scope {
        "all" => "everything",
        "agent" => "agents",
        "pane" => "panes",
        "tab" => "shells",
        "blocked" => "needs you",
        "action" => "actions",
        "history" => "chats",
        "copilot" => "copilot",
        "claude" => "claude",
        "codex" => "codex",
        "agy" => "agy",
        launch::PREFIX_TARGET => "new",
        worktree::PREFIX_TARGET => "worktrees",
        settings::PREFIX_TARGET => "settings",
        _ => "",
    }
}

pub const TITLE_BONUS: i64 = 40;
pub const PREVIEW_DEBOUNCE: f64 = 0.07;
pub const PREVIEW_TTL: f64 = 1.5;
pub const ESC_TIMEOUT: f64 = 0.04;
pub const STATUS_TTL: f64 = 2.5;

pub const PLACEHOLDER: &str = "jump to a tab, pane or agent…";
pub const PLACEHOLDER_ACTIONS: &str = "jump to a tab, pane or agent, or run an action…";
pub const PLACEHOLDER_ACTIONS_SHORT: &str = "jump, or run an action…";

/// time.monotonic(): seconds on a clock that only moves forward. It starts
/// far from zero, as Python's does, so "never" (0.0) is long ago.
pub fn monotonic() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() + 1_000_000.0
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn char_slice(text: &str, start: usize, stop: usize) -> String {
    text.chars().skip(start).take(stop.saturating_sub(start)).collect()
}

fn char_from(text: &str, start: usize) -> String {
    text.chars().skip(start).collect()
}

/// The words of a backward delete: `head.rstrip()`, cut after its last space.
fn delete_word_head(text: &str, cursor: usize) -> String {
    let head = char_slice(text, 0, cursor);
    let head = pystr::rstrip(&head);
    match head.rfind(' ') {
        Some(space) => head[..space + 1].to_string(),
        None => String::new(),
    }
}

/// `" ".join(text.split())`
fn squeeze(text: &str) -> String {
    pystr::split_whitespace(text).join(" ")
}

pub type Memo<'a> = FxHashMap<(usize, &'a str), Option<Match>>;

/// Score one row: every term must match one field, best field wins.
///
/// Positions come back keyed by the field that won the term, so a caller can
/// light up whichever of those fields it actually draws -- and terms that were
/// answered by a field nobody can see simply have nowhere to land.
///
/// `memo` is scratch shared across the rows of one pass. Whole fields repeat
/// across a session -- every agent is "claude", every other one is "working"
/// -- and scoring the same term against the same string twice cannot give a
/// different answer.
pub fn score_item<'a>(terms: &[Term], item: &'a Item, memo: &mut Memo<'a>) -> Option<(i64, BTreeMap<usize, Vec<usize>>)> {
    let mut total = 0;
    let mut found_positions: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (term_index, term) in terms.iter().enumerate() {
        let mut best: Option<(i64, usize, &Match)> = None;
        for (index, field) in item.fields.iter().enumerate() {
            let key = (term_index, field.as_str());
            memo.entry(key).or_insert_with(|| match_prepared(term, &item.prepared[index]));
        }
        for (index, field) in item.fields.iter().enumerate() {
            let Some(found) = memo.get(&(term_index, field.as_str())).and_then(|f| f.as_ref()) else { continue };
            let value = found.score + if index == 0 { TITLE_BONUS } else { 0 };
            if best.map(|(b, _, _)| value > b).unwrap_or(true) {
                best = Some((value, index, found));
            }
        }
        let (value, index, found) = best?;
        total += value;
        if !found.positions.is_empty() {
            found_positions.entry(index).or_default().extend_from_slice(&found.positions);
        }
    }
    for marks in found_positions.values_mut() {
        marks.sort_unstable();
        marks.dedup();
    }
    Some((total, found_positions))
}

pub enum Outcome {
    Cancel,
    Confirm,
}

/// How a match ranks: score, then places before actions, recency, status,
/// and shorter titles first.
type SortKey = (i64, bool, usize, i64, usize);

/// The rows one snapshot makes, before the bar takes them in.

#[derive(Clone)]
pub struct Pool {
    /// The tab and agent items, then the pane items.
    items: Vec<Item>,
    item_count: usize,
}

impl Pool {
    /// Pure: depends on the snapshot and the config alone, so it can be
    /// built on another thread.
    pub fn build(snapshot: &Value, config: &Config) -> Pool {
        let workspace_count = match snapshot.get("workspaces") {
            Value::List(list) => list.len(),
            Value::Dict(map) => map.len(),
            Value::Str(text) => pystr::len(text),
            _ => 0,
        };
        let mut items = build_items(snapshot);
        if !config.wants_workspaces(workspace_count) {
            items.retain(|item| item.kind != KIND_SPACE);
        }
        let item_count = items.len();
        items.extend(build_pane_items(snapshot));
        Pool { items, item_count }
    }
}

pub struct Bar {
    pub client: HerdrClient,
    pub config: Config,
    pub recents: Recents,
    pub theme: Theme,
    /// Rows point into this: the tab and agent items, the pane items, then
    /// the action items.
    pub pool: Vec<Item>,
    item_count: usize,
    pane_end: usize,
    /// Where the chat-history rows start in `pool`, after the actions.
    history_start: usize,
    history: Option<Vec<Item>>,
    /// Whether `history` was loaded with a live snapshot context.
    history_has_context: bool,
    /// Chats sort by name instead of last use.
    history_by_name: bool,
    /// The opposite of the sort's default direction.
    history_reversed: bool,
    /// A sort key was pressed on a search: order matches by it, not by relevance.
    history_sorted: bool,
    /// Navigation moved focus from the query to the results.
    list_focus: bool,
    /// The action rows, read once per run: plugins cannot change while the
    /// popup owns the screen.
    pub actions: Vec<Item>,
    pub rows: Vec<Row>,
    /// Workspace headings in `rows` that the filter did not keep itself.
    tree_headers: usize,
    collapsed_workspaces: HashSet<String>,
    pub query: String,
    pub cursor: usize,
    pub scope: &'static str,
    pub selected: usize,
    pub offset: usize,
    pub preview_enabled: bool,
    pub preview_chosen: bool,
    preview_showing: bool,
    pub current_key: Option<String>,
    pub current_title: String,
    pub status: Option<String>,
    pub status_until: f64,
    pub pending_close: Option<(String, String, usize)>,
    pub pending_rename: Option<(String, String)>,
    pub rename_text: String,
    pub rename_cursor: usize,
    /// Set while `+` walks through folder, agent and place.
    pub launch: Option<Launch>,
    /// Set while `:w` lists the git worktrees.
    pub worktree: Option<worktree::Picker>,
    /// Set while `:s` lists herdr settings.
    pub settings: Option<settings::Settings>,
    prefix_help: Option<usize>,
    /// Herdr's answer the pool was last built from (see `snapshot_since`).
    snapshot_answer: Vec<u8>,
    preview_cache: HashMap<String, (f64, Vec<String>)>,
    preview_pending: Option<(String, f64)>,
    ages: HashMap<String, Option<(f64, f64)>>,
    age_queue: Vec<String>,
    last_refresh: f64,
    dirty: bool,
    list_top: isize,
    list_height: isize,
    painter: Painter,
    initial_refresh: Option<std::sync::mpsc::Receiver<(Result<Pool>, Vec<u8>)>>,
}

impl Bar {
    pub fn new(client: HerdrClient, config: Config, recents: Recents, mut theme: Theme) -> Bar {
        theme.agent_icons = config.agent_icons.as_str() == Some("font");
        let preview = config.preview_starts_on();
        let scope = config.scope;
        Bar {
            client,
            config,
            recents,
            theme,
            pool: Vec::new(),
            item_count: 0,
            pane_end: 0,
            history_start: 0,
            history: None,
            history_has_context: false,
            history_by_name: false,
            history_reversed: false,
            history_sorted: false,
            list_focus: false,
            actions: Vec::new(),
            rows: Vec::new(),
            tree_headers: 0,
            collapsed_workspaces: HashSet::new(),
            query: String::new(),
            cursor: 0,
            scope,
            selected: 0,
            offset: 0,
            preview_enabled: preview,
            preview_chosen: false,
            preview_showing: preview,
            current_key: None,
            current_title: String::new(),
            status: None,
            status_until: 0.0,
            pending_close: None,
            pending_rename: None,
            rename_text: String::new(),
            rename_cursor: 0,
            launch: None,
            worktree: None,
            settings: None,
            prefix_help: None,
            snapshot_answer: Vec::new(),
            preview_cache: HashMap::new(),
            preview_pending: None,
            ages: HashMap::new(),
            age_queue: Vec::new(),
            last_refresh: 0.0,
            dirty: true,
            list_top: 2,
            list_height: 10,
            painter: Painter::new(),
            initial_refresh: None,
        }
    }

    pub fn items(&self) -> &[Item] {
        &self.pool[..self.item_count]
    }

    pub fn pane_items(&self) -> &[Item] {
        &self.pool[self.item_count..self.pane_end]
    }

    pub fn action_items(&self) -> &[Item] {
        &self.pool[self.pane_end..self.history_start]
    }

    // -- data ---------------------------------------------------------------

    /// First load, outside the alt screen, so failures can be reported.
    ///
    /// The caller fetches the snapshot and builds its rows itself, so that
    /// work can overlap the rest of startup.
    pub fn bootstrap(&mut self, pool: Result<Pool>, answer: Vec<u8>) -> Result<()> {
        let pool = pool?;
        self.snapshot_answer = answer;
        self.install(pool, false);
        if self.config.select_current {
            // Open on the row you are in instead of the one you came from.
            // The order stays alt-tab's: that row follows the recent ones.
            self.reselect(self.current_key.clone());
        }
        Ok(())
    }

    pub fn install_actions(&mut self, actions: Vec<Item>) {
        let keep = (!self.rows.is_empty()).then(|| self.selected_item().key.clone());
        self.pool.truncate(self.pane_end);
        self.pool.extend(actions.iter().cloned());
        self.history_start = self.pool.len();
        self.pool.extend(self.history.iter().flatten().cloned());
        self.actions = actions;
        self.rebuild(keep);
    }

    pub fn set_initial_refresh(&mut self, refresh: std::sync::mpsc::Receiver<(Result<Pool>, Vec<u8>)>) {
        self.initial_refresh = Some(refresh);
    }

    fn pump_initial_refresh(&mut self) {
        let Some(refresh) = &self.initial_refresh else { return };
        match refresh.try_recv() {
            Ok((Ok(pool), answer)) => {
                self.initial_refresh = None;
                self.snapshot_answer = answer;
                self.install(pool, false);
            }
            Ok((Err(error), _)) => {
                self.initial_refresh = None;
                self.flash(error.message);
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.initial_refresh = None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    pub fn refresh(&mut self, force: bool) {
        match self.client.snapshot_since(&mut self.snapshot_answer) {
            Ok(Some(snapshot)) => {
                crate::snapshot_cache::save(&snapshot);
                self.apply(&snapshot, force);
                crate::par::drop_aside(snapshot, self.pool.len() >= crate::par::MIN_PARALLEL);
            }
            Ok(None) => self.reapply(force),
            Err(error) => {
                self.flash(error.message);
                self.last_refresh = monotonic();
            }
        }
    }

    /// `apply` for a snapshot identical to the one the pool was built from.
    ///
    /// Building it again would give the same items, the same current row
    /// and -- since every change to the query, scope or pool already
    /// rebuilt them -- the same rows, so only what depends on the moment is
    /// redone: the refresh clock and keeping the selection on its row.
    fn reapply(&mut self, force: bool) {
        let keep = if self.rows.is_empty() || force { None } else { Some(self.selected_item().key.clone()) };
        self.last_refresh = monotonic();
        self.reselect(keep);
    }

    fn apply(&mut self, snapshot: &Value, force: bool) {
        self.install(Pool::build(snapshot, &self.config), force);
    }

    fn install(&mut self, pool: Pool, force: bool) {
        let keep = if self.rows.is_empty() { None } else { Some(self.selected_item().key.clone()) };
        for item in &pool.items[..pool.item_count] {
            if item.focused && item.kind != KIND_SPACE {
                self.current_key = Some(item.key.clone());
                self.current_title = item.title.clone();
                break;
            }
        }
        self.item_count = pool.item_count;
        let mut items = pool.items;
        self.pane_end = items.len();
        items.extend(self.actions.iter().cloned());
        self.history_start = items.len();
        if self.history.is_some() && !self.history_has_context && !self.snapshot_answer.is_empty() {
            let context = crate::history::Context::from_answer(&self.snapshot_answer);
            self.history = Some(crate::history::load(&self.config.claude_config_dirs, &context));
            self.history_has_context = true;
        }
        items.extend(self.history.iter().flatten().cloned());
        let old = std::mem::replace(&mut self.pool, items);
        crate::par::drop_aside(old, self.pool.len() >= crate::par::MIN_PARALLEL);
        self.last_refresh = monotonic();
        self.rebuild(if force { None } else { keep });
    }

    pub fn rebuild(&mut self, keep_key: Option<String>) {
        let mut keep_key = keep_key.filter(|key| !key.is_empty());
        let rows = self.filter();
        if self.tree_layout() {
            // The row the flat list would put first: the best match, or with
            // no query the place you came from. The tree moves it, so the
            // selection follows it there instead of landing on a heading --
            // also when a refresh takes away the row that was selected.
            let preferred = rows.first().map(|row| row.item);
            let (rows, added) = self.tree(rows);
            self.rows = rows;
            self.tree_headers = added;
            let lost = match &keep_key {
                Some(key) => !self.rows.iter().any(|row| &self.pool[row.item].key == key),
                None => self.selected == 0,
            };
            if lost {
                keep_key = None;
                self.selected = preferred.and_then(|item| self.rows.iter().position(|row| row.item == item)).unwrap_or(0);
            }
        } else {
            self.rows = rows;
            self.tree_headers = 0;
        }
        self.reselect(keep_key);
    }

    fn tree_layout(&self) -> bool {
        self.config.layout == "tree" && self.scope != "action" && !is_history(self.scope)
    }

    /// `rows` grouped under their workspaces, with how many headings were
    /// added that the filter had not kept.
    ///
    /// Groups follow Herdr's workspace order with no query, and their best
    /// match with one; inside a group rows keep Herdr's tab order. Every
    /// group with a row is headed by its workspace, matched or not, and rows
    /// outside any workspace (plugin actions) follow the groups.
    fn tree(&self, rows: Vec<Row>) -> (Vec<Row>, usize) {
        struct Group {
            workspace: String,
            header: Option<Row>,
            children: Vec<Row>,
        }
        let headers: Vec<usize> = (0..self.item_count).filter(|&i| self.pool[i].kind == KIND_SPACE).collect();
        let header_of = |workspace: &str| headers.iter().position(|&i| self.pool[i].workspace_id == workspace);
        let mut groups: Vec<Group> = Vec::new();
        let mut loose: Vec<Row> = Vec::new();
        for row in rows {
            let item = &self.pool[row.item];
            if item.workspace_id.is_empty() || item.kind == KIND_ACTION {
                loose.push(row);
                continue;
            }
            let at = match groups.iter().position(|g| g.workspace == item.workspace_id) {
                Some(at) => at,
                None => {
                    groups.push(Group { workspace: item.workspace_id.clone(), header: None, children: Vec::new() });
                    groups.len() - 1
                }
            };
            if item.kind == KIND_SPACE {
                groups[at].header = Some(row);
            } else {
                groups[at].children.push(row);
            }
        }
        if split_query(&self.query).is_empty() {
            groups.sort_by_key(|g| header_of(&g.workspace).unwrap_or(usize::MAX));
        }
        let mut added = 0;
        let mut out = Vec::new();
        for mut group in groups {
            let header = group.header.take().or_else(|| {
                let index = headers[header_of(&group.workspace)?];
                added += 1;
                Some(Row { item: index, positions: Vec::new(), field_positions: BTreeMap::new(), tree: Tree::None })
            });
            let pool = &self.pool;
            group.children.sort_by_key(|row| (pool[row.item].tab_number.unwrap_or(i128::MAX), pool[row.item].kind == KIND_PANE, row.item));
            let nested = header.is_some();
            if let Some(mut header) = header {
                let collapsed = self.collapsed_workspaces.contains(&group.workspace);
                header.tree = if collapsed { Tree::Collapsed } else { Tree::Header };
                out.push(header);
                if collapsed {
                    continue;
                }
            }
            let count = group.children.len();
            for (index, mut row) in group.children.into_iter().enumerate() {
                row.tree = match (nested, index + 1 == count) {
                    (false, _) => Tree::None,
                    (true, false) => Tree::Branch,
                    (true, true) => Tree::Last,
                };
                out.push(row);
            }
        }
        out.extend(loose);
        (out, added)
    }

    fn reselect(&mut self, keep_key: Option<String>) {
        if let Some(keep) = keep_key.filter(|k| !k.is_empty()) {
            match self.rows.iter().position(|row| self.pool[row.item].key == keep) {
                Some(index) => self.selected = index,
                None => self.selected = 0,
            }
        }
        self.selected = if self.rows.is_empty() { 0 } else { self.selected.min(self.rows.len() - 1) };
        self.dirty = true;
    }

    fn in_scope(&self, item: &Item) -> bool {
        match self.scope {
            "agent" => item.kind == KIND_AGENT,
            "pane" => item.kind == KIND_PANE,
            "tab" => item.kind == KIND_TAB,
            "blocked" => item.status == "blocked" || item.status == "done",
            "action" => item.kind == KIND_ACTION,
            "history" => item.kind == KIND_HISTORY,
            scope if is_history(scope) => item.kind == KIND_HISTORY && item.agent.as_deref() == Some(scope),
            "all" if self.query.is_empty() => !self.config.hide_by_default.contains(&item.kind),
            _ => true,
        }
    }

    fn filter(&self) -> Vec<Row> {
        let source: Vec<usize> = match self.scope {
            "pane" => (self.item_count..self.pane_end).collect(),
            "action" => (self.pane_end..self.history_start).collect(),
            scope if is_history(scope) => (self.history_start..self.pool.len()).collect(),
            "all" => (0..self.pool.len()).collect(),
            _ => (0..self.item_count).collect(),
        };
        let represented_panes: HashSet<&str> = if self.scope == "all" && self.query.is_empty()
            && !self.pane_items().is_empty() && !self.config.hide_by_default.contains(&KIND_PANE)
        {
            self.items().iter().filter(|item| self.in_scope(item)).filter_map(|item| item.pane_id.as_deref()).collect()
        } else {
            HashSet::new()
        };
        let chat_filter = is_history(self.scope).then(|| crate::history::Filter::parse(&self.query));
        let candidates: Vec<usize> = source.into_iter().filter(|&i| {
            let item = &self.pool[i];
            self.in_scope(item)
                && !(item.kind == KIND_PANE && item.pane_id.as_deref().is_some_and(|id| represented_panes.contains(id)))
                && chat_filter.as_ref().is_none_or(|f| f.matches(item))
        }).collect();
        let terms = split_query(chat_filter.as_ref().map_or(&self.query, |f| &f.rest));
        if terms.is_empty() {
            let mut rows: Vec<Row> = self
                .resting_order(&candidates)
                .into_iter()
                .map(|item| Row { item, positions: Vec::new(), field_positions: BTreeMap::new(), tree: Tree::None })
                .collect();
            self.sort_chats(&mut rows);
            return rows;
        }
        let terms: Vec<Term> = terms.iter().map(|t| Term::new(t)).collect();
        let (pool, recents) = (&self.pool, &self.recents);
        // Rows score independently, so a big list is scored in chunks (see
        // `par`); each chunk keeps its own memo, which only saves work.
        let mut scored: Vec<(SortKey, Row)> = crate::par::map_chunks(&candidates, |chunk| {
            let mut memo: Memo = Memo::default();
            let mut scored = Vec::new();
            for &index in chunk {
                let item = &pool[index];
                let Some((score, by_field)) = score_item(&terms, item, &mut memo) else { continue };
                let rank = recents.rank(&item.key, &item.title).unwrap_or(999);
                let positions = by_field.get(&0).cloned().unwrap_or_default();
                // On a tie the place beats the action: Enter should go somewhere.
                scored.push((
                    (-score, matches!(item.kind, KIND_ACTION | KIND_HISTORY), rank, item.status_rank(), char_len(&item.title)),
                    Row { item: index, positions, field_positions: by_field, tree: Tree::None },
                ));
            }
            scored
        });
        // A stable sort on the keys alone, carrying positions instead of
        // whole rows, is the same order as sorting the rows by key.
        let mut order: Vec<usize> = (0..scored.len()).collect();
        order.sort_by_key(|&at| scored[at].0);
        let mut rows: Vec<Option<Row>> = scored.drain(..).map(|(_, row)| Some(row)).collect();
        let mut rows: Vec<Row> = order.into_iter().filter_map(|at| rows[at].take()).collect();
        self.sort_chats(&mut rows);
        rows
    }

    /// Once a sort key was used, chats are ordered by it, over relevance. They
    /// are sorted into the slots chats already hold, so other rows stay put.
    fn sort_chats(&self, rows: &mut Vec<Row>) {
        if !self.history_sorted {
            return;
        }
        let pool = &self.pool;
        let mut rest: Vec<Option<Row>> = rows.drain(..).map(Some).collect();
        let mut chats: Vec<Row> = rest.iter_mut().filter(|r| r.as_ref().is_some_and(|r| pool[r.item].kind == KIND_HISTORY)).filter_map(Option::take).collect();
        let name = |row: &Row| pool[row.item].title.trim_start_matches(crate::history::LAST_HERE).to_lowercase();
        chats.sort_by(|a, b| {
            let order = if self.history_by_name { name(a).cmp(&name(b)) } else { pool[b.item].last_used.cmp(&pool[a.item].last_used) };
            if self.history_reversed { order.reverse() } else { order }
        });
        let mut chats = chats.into_iter();
        rows.extend(rest.into_iter().filter_map(|row| row.or_else(|| chats.next())));
    }

    fn shows_chats(&self) -> bool {
        is_history(self.scope) || self.rows.iter().any(|row| self.pool[row.item].kind == KIND_HISTORY)
    }

    /// `s` cycles date and name; `n` and `d` pick theirs, or flip it when already there.
    fn sort_by_key(&mut self, key: &str) {
        let by_name = self.history_by_name;
        self.history_sorted = true;
        match key {
            "s" => (self.history_by_name, self.history_reversed) = (!by_name, false),
            key if (key == "n") == by_name => self.history_reversed = !self.history_reversed,
            key => (self.history_by_name, self.history_reversed) = (key == "n", false),
        }
        let keep = self.rows.get(self.selected).map(|row| self.pool[row.item].key.clone());
        self.rebuild(keep);
    }

    fn resting_order(&self, items: &[usize]) -> Vec<usize> {
        let mut recent: Vec<(usize, usize)> = Vec::new();
        let mut rest: Vec<usize> = Vec::new();
        let mut current: Option<usize> = None;
        for &index in items {
            let item = &self.pool[index];
            if Some(&item.key) == self.current_key.as_ref() || (self.scope == "pane" && item.kind == KIND_PANE && item.focused) {
                current = Some(index);
                continue;
            }
            match self.recents.rank(&item.key, &item.title).filter(|_| !is_history(self.scope)) {
                None => rest.push(index),
                Some(rank) => recent.push((rank, index)),
            }
        }
        recent.sort_by_key(|entry| entry.0);
        rest.sort_by(|&a, &b| {
            let (a, b) = (&self.pool[a], &self.pool[b]);
            let key = |item: &Item| (
                matches!(item.kind, KIND_ACTION | KIND_HISTORY), item.kind == KIND_ACTION, item.kind == KIND_SPACE, item.status_rank()
            );
            key(a).cmp(&key(b)).then_with(|| {
                if a.kind == KIND_ACTION || a.kind == KIND_HISTORY {
                    // Last, in Herdr's order, which keeps each plugin's together;
                    // chats stay newest first unless sorted otherwise.
                    if a.kind == KIND_HISTORY && b.kind == KIND_HISTORY {
                        let name = |item: &Item| item.title.trim_start_matches(crate::history::LAST_HERE).to_lowercase();
                        let order = if self.history_by_name { name(a).cmp(&name(b)) } else { std::cmp::Ordering::Equal };
                        return match (self.history_by_name, self.history_reversed) {
                            (false, true) => a.last_used.cmp(&b.last_used),
                            (true, true) => order.reverse(),
                            _ => order,
                        };
                    }
                    return std::cmp::Ordering::Equal;
                }
                a.workspace_label
                    .cmp(&b.workspace_label)
                    .then_with(|| a.tab_number.unwrap_or(1 << 30).cmp(&b.tab_number.unwrap_or(1 << 30)))
                    .then_with(|| a.title.cmp(&b.title))
            })
        });
        let mut ordered: Vec<usize> = recent.iter().map(|(_, item)| *item).collect();
        let recent_count = recent.len();
        ordered.extend(rest);
        if let Some(current) = current {
            // Never first: open-then-Enter should take you somewhere else, the
            // way alt-tab does. Right after the recents block is close enough
            // to stay findable.
            let at = ordered.len().min(recent_count.max(1));
            ordered.insert(at, current);
        }
        ordered
    }

    pub fn selected_item(&self) -> &Item {
        &self.pool[self.rows[self.selected].item]
    }

    // -- interaction --------------------------------------------------------

    pub fn flash(&mut self, message: impl Into<String>) {
        self.status = Some(message.into());
        self.status_until = monotonic() + STATUS_TTL;
        self.dirty = true;
    }

    fn move_by(&mut self, delta: isize, wrap: bool) {
        if self.rows.is_empty() {
            return;
        }
        let count = self.rows.len() as isize;
        let mut target = self.selected as isize + delta;
        if wrap && delta.abs() == 1 {
            target = target.rem_euclid(count);
        }
        self.selected = target.clamp(0, count - 1) as usize;
        self.list_focus = true;
        self.dirty = true;
    }

    fn navigate_list(&self) -> bool {
        self.list_focus || self.query.is_empty()
    }

    fn fold_workspace(&mut self, collapse: bool) {
        let Some(row) = self.rows.get(self.selected).filter(|row| row.tree != Tree::None) else { return };
        let workspace = &self.pool[row.item].workspace_id;
        let Some(header) = self.rows.iter().find(|row| row.tree.is_header() && self.pool[row.item].workspace_id == *workspace) else { return };
        let key = self.pool[header.item].key.clone();
        let changed = if collapse { self.collapsed_workspaces.insert(workspace.clone()) } else { self.collapsed_workspaces.remove(workspace) };
        if changed {
            self.list_focus = true;
            self.rebuild(Some(key));
        }
    }

    fn set_query(&mut self, query: String, cursor: Option<usize>) {
        let length = char_len(&query);
        self.cursor = cursor.map(|c| c.min(length)).unwrap_or(length);
        self.query = query;
        self.history_sorted = false;
        self.list_focus = false;
        self.selected = 0;
        self.offset = 0;
        self.load_visible_history();
        self.rebuild(None);
    }

    /// The filters `tab` cycles through.
    fn scopes(&self) -> &'static [&'static str] {
        if self.config.actions {
            SCOPES
        } else {
            &SCOPES[..SCOPES.len() - 1]
        }
    }

    fn cycle_scope(&mut self, step: isize) {
        let scopes = self.scopes();
        let index = scopes.iter().position(|s| *s == self.scope).unwrap_or(0) as isize;
        self.use_scope(scopes[(index + step).rem_euclid(scopes.len() as isize) as usize]);
    }

    pub fn insert(&mut self, text: &str, pasted: bool) {
        let mut text = sanitize(text, " ");
        if pasted {
            text = squeeze(&text);
        }
        if text.is_empty() || (self.query.is_empty() && pystr::strip(&text).is_empty()) {
            return;
        }
        if self.list_focus && !is_history(self.scope) && !pasted && text == "/" {
            self.list_focus = false;
            self.dirty = true;
            return;
        }
        if self.list_focus && !pasted && matches!(text.as_str(), "s" | "n" | "d" | "/") && self.shows_chats() {
            if text == "/" {
                self.list_focus = false;
                self.dirty = true;
            } else {
                self.sort_by_key(&text);
            }
            return;
        }
        if self.query.is_empty() && text == PREFIX_HELP_SIGIL {
            self.prefix_help = Some(0);
            self.dirty = true;
            return;
        }
        let query = format!("{}{}{}", char_slice(&self.query, 0, self.cursor), text, char_from(&self.query, self.cursor));
        if let Some(target) = self.matched_prefix(&query, false) {
            self.activate_prefix(target);
        } else {
            let cursor = self.cursor + char_len(&text);
            self.set_query(query, Some(cursor));
        }
    }

    /// The target a configured prefix stands for, if it can be used now.
    fn prefix_target(&self, key: &str) -> Option<&'static str> {
        let (_, target) = self.config.prefixes.iter().find(|(k, _)| k == key)?;
        self.prefix_available(target).then_some(*target)
    }

    fn prefix_available(&self, target: &str) -> bool {
        target == launch::PREFIX_TARGET || target == worktree::PREFIX_TARGET || target == settings::PREFIX_TARGET || is_history(target) || self.scopes().contains(&target)
    }

    fn active_prefixes(&self) -> impl Iterator<Item = (&str, &'static str)> + Clone {
        self.config.prefixes.iter().filter(|(_, target)| self.prefix_available(target)).map(|(key, target)| (key.as_str(), *target))
    }

    fn handle_prefix_help(&mut self, selected: usize, event: &Event) -> Option<Outcome> {
        if let Event::Mouse { kind: kind @ (MouseKind::WheelUp | MouseKind::WheelDown), .. } = event {
            let count = self.active_prefixes().count();
            if count != 0 {
                let next = if *kind == MouseKind::WheelUp { selected.saturating_sub(3) } else { (selected + 3).min(count - 1) };
                self.prefix_help = Some(next);
                self.dirty = true;
            }
            return None;
        }
        let Event::Key(key) = event else { return None };
        match key.as_str() {
            "ctrl+c" | "ctrl+q" => return Some(Outcome::Cancel),
            "esc" | "backspace" | "ctrl+g" => self.prefix_help = None,
            "enter" => {
                let target = self.active_prefixes().nth(selected).map(|(_, target)| target);
                if let Some(target) = target {
                    self.prefix_help = None;
                    self.activate_prefix(target);
                }
            }
            "up" | "down" | "ctrl+p" | "ctrl+n" | "ctrl+k" | "ctrl+j" => {
                let count = self.active_prefixes().count();
                if count != 0 {
                    let delta = if matches!(key.as_str(), "up" | "ctrl+p" | "ctrl+k") { count - 1 } else { 1 };
                    self.prefix_help = Some((selected + delta) % count);
                }
            }
            _ => {}
        }
        self.dirty = true;
        None
    }

    fn load_visible_history(&mut self) -> bool {
        let visible = is_history(self.scope) || (self.scope == "all" &&
            (!self.query.is_empty() || !self.config.hide_by_default.contains(&KIND_HISTORY)));
        if !visible || self.history.is_some() {
            return false;
        }
        let context = crate::history::Context::from_answer(&self.snapshot_answer);
        let rows = crate::history::load(&self.config.claude_config_dirs, &context);
        self.pool.extend(rows.iter().cloned());
        self.history = Some(rows);
        self.history_has_context = !self.snapshot_answer.is_empty();
        true
    }

    fn use_scope(&mut self, scope: &'static str) {
        self.scope = scope;
        self.list_focus = false;
        self.selected = 0;
        self.load_visible_history();
        self.rebuild(None);
    }

    /// An exact prefix that can still grow waits for space or Enter.
    fn matched_prefix(&self, query: &str, enter: bool) -> Option<&'static str> {
        let (key, spaced) = match query.strip_suffix(' ') {
            Some(key) => (key, true),
            None => (query, false),
        };
        let target = self.prefix_target(key)?;
        let longer = self.active_prefixes().any(|(prefix, _)| prefix.len() > key.len() && prefix.starts_with(key));
        (enter || spaced || !longer).then_some(target)
    }

    fn activate_prefix(&mut self, target: &'static str) {
        if target == settings::PREFIX_TARGET {
            self.set_query(String::new(), None);
            self.settings = Some(settings::Settings::open());
            self.dirty = true;
        } else if target == worktree::PREFIX_TARGET {
            self.set_query(String::new(), None);
            self.open_worktrees();
        } else if target == launch::PREFIX_TARGET {
            if !self.query.is_empty() {
                self.set_query(String::new(), None);
            }
            let state_dir = self.recents.path.as_ref().and_then(|p| p.parent()).map(|p| p.to_path_buf());
            let launch = Launch::new(state_dir.clone()).with_discovery(state_dir, &self.config);
            self.launch = Some(self.seed_launch_recents(launch));
            self.dirty = true;
        } else {
            self.clear_query_for_scope(target);
        }
    }

    /// Folders of open panes and agents, then of past chats (read on a
    /// thread when the history is not loaded yet).
    fn seed_launch_recents(&self, launch: Launch) -> Launch {
        let folders = |kinds: &[&str]| -> Vec<String> {
            self.pool.iter().filter(|item| kinds.contains(&item.kind))
                .map(|item| if item.kind == KIND_HISTORY { item.detail.clone() } else { crate::pyos::expanduser(&item.subtitle) })
                .collect()
        };
        let open = folders(&[crate::items::KIND_AGENT, crate::items::KIND_PANE]);
        if self.history.is_some() {
            return launch.with_recents(open, Some(folders(&[KIND_HISTORY])), None);
        }
        let (dirs, answer) = (self.config.claude_config_dirs.clone(), self.snapshot_answer.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let context = crate::history::Context::from_answer(&answer);
            let _ = tx.send(crate::history::load(&dirs, &context).into_iter().map(|i| i.detail).collect());
        });
        launch.with_recents(open, None, Some(rx))
    }

    fn clear_query_for_scope(&mut self, scope: &'static str) {
        self.query.clear();
        self.cursor = 0;
        self.offset = 0;
        self.use_scope(scope);
    }

    fn backspace(&mut self) {
        if self.query.is_empty() {
            if self.scope != "all" {
                self.scope = "all";
                self.load_visible_history();
                self.rebuild(None);
                return;
            }
            // Nothing left to unwind, and this is the key labelled "delete" on
            // a Mac keyboard: offer to close the row instead of doing nothing.
            self.request_close();
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let query = format!("{}{}", char_slice(&self.query, 0, self.cursor - 1), char_from(&self.query, self.cursor));
        self.set_query(query, Some(self.cursor - 1));
    }

    fn delete_word(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let head = delete_word_head(&self.query, self.cursor);
        let cursor = char_len(&head);
        let query = format!("{}{}", head, char_from(&self.query, self.cursor));
        self.set_query(query, Some(cursor));
    }

    pub fn handle_key(&mut self, name: &str) -> Option<Outcome> {
        match name {
            "esc" => {
                if self.preview_showing {
                    self.preview_enabled = false;
                    self.preview_chosen = true;
                    self.preview_showing = false;
                    self.dirty = true;
                } else if !self.query.is_empty() {
                    self.set_query(String::new(), None);
                } else if self.scope != "all" {
                    self.use_scope("all");
                } else {
                    return Some(Outcome::Cancel);
                }
            }
            "ctrl+c" | "ctrl+g" | "ctrl+q" => return Some(Outcome::Cancel),
            name if name == self.config.ask_key && !self.rows.is_empty()
                && self.selected_item().kind == KIND_HISTORY && self.selected_item().pane_id.is_none() =>
            {
                return self.resume_chat(self.selected_item().detail.clone(), true);
            }
            "enter" => {
                if let Some(target) = self.matched_prefix(&self.query, true) {
                    self.activate_prefix(target);
                } else {
                    return self.confirm_selected();
                }
            }
            "up" | "ctrl+p" | "ctrl+k" | "k" => self.move_by(-1, true),
            "down" | "ctrl+n" | "ctrl+j" | "j" => self.move_by(1, true),
            "tab" => self.cycle_scope(1),
            "shift+tab" => self.cycle_scope(-1),
            // From the search box, where plain letters are text.
            "alt+s" | "alt+d" if self.shows_chats() => self.sort_by_key(if name == "alt+s" { "s" } else if self.history_by_name { "n" } else { "d" }),
            "alt+v" => self.move_by(-self.page(), false),
            "ctrl+v" => self.move_by(self.page(), false),
            "pgup" => self.move_by(-self.half_page(), false),
            "pgdn" => self.move_by(self.half_page(), false),
            "ctrl+u" if self.navigate_list() => self.move_by(-self.half_page(), false),
            "ctrl+d" if self.navigate_list() => self.move_by(self.half_page(), false),
            "g" | "home" if self.navigate_list() => self.move_by(-(self.selected as isize), false),
            "G" | "end" if self.navigate_list() => self.move_by(self.rows.len() as isize - self.selected as isize - 1, false),
            name if matches!(name.as_bytes(), [b'a', b'l', b't', b'+', b'1'..=b'9']) => {
                let index = usize::from(name.as_bytes()[4] - b'1');
                let target = self.offset + index;
                if index < self.list_height.max(0) as usize && target < self.rows.len() {
                    self.selected = target;
                    self.dirty = true;
                    return self.confirm_selected();
                }
            }
            "home" | "ctrl+home" | "ctrl+a" => {
                self.list_focus = false;
                self.cursor = 0;
                self.dirty = true;
            }
            "end" | "ctrl+end" | "ctrl+e" => {
                self.list_focus = false;
                self.cursor = char_len(&self.query);
                self.dirty = true;
            }
            "left" | "right" if self.navigate_list() && self.tree_layout() => self.fold_workspace(name == "left"),
            "left" => {
                self.list_focus = false;
                self.cursor = self.cursor.saturating_sub(1);
                self.dirty = true;
            }
            "right" => {
                self.list_focus = false;
                self.cursor = (self.cursor + 1).min(char_len(&self.query));
                self.dirty = true;
            }
            "backspace" => self.backspace(),
            "delete" => self.request_close(),
            "ctrl+d" => {
                // Forward delete lives here now that ⌦ closes tabs.
                if self.cursor < char_len(&self.query) {
                    let query = format!("{}{}", char_slice(&self.query, 0, self.cursor), char_from(&self.query, self.cursor + 1));
                    self.set_query(query, Some(self.cursor));
                }
            }
            "ctrl+u" => {
                // Start over: the filter the bar opened with, not necessarily all.
                self.scope = self.config.scope;
                self.set_query(String::new(), None);
            }
            "ctrl+w" => self.delete_word(),
            "ctrl+o" => {
                // Flip what is on screen, not a hidden wish: in a popup too
                // narrow for "auto" the preview is off even though it is
                // enabled, and one press should bring it up.
                self.preview_enabled = !self.preview_showing;
                self.preview_chosen = true;
                self.dirty = true;
            }
            "ctrl+r" => self.request_rename(),
            "ctrl+f" => self.request_folder(),
            _ => {}
        }
        None
    }

    /// Open the editor for the folder to resume the selected chat in.
    fn request_folder(&mut self) {
        if self.rows.is_empty() || self.selected_item().kind != KIND_HISTORY {
            self.flash("^f picks a folder for a chat (:h)");
            return;
        }
        let item = self.selected_item();
        let (title, folder) = (item.title.clone(), item.detail.clone());
        // An empty tab id marks the editor as a folder prompt, not a rename.
        self.pending_rename = Some((String::new(), title));
        self.set_rename_text(folder, None);
    }

    fn folder_mode(&self) -> bool {
        self.pending_rename.as_ref().is_some_and(|(tab_id, _)| tab_id.is_empty())
    }

    fn confirm_selected(&mut self) -> Option<Outcome> {
        if self.rows.is_empty() {
            return None;
        }
        let item = self.selected_item();
        if item.kind == KIND_HISTORY && item.pane_id.is_none() {
            self.resume_chat(item.detail.clone(), false)
        } else {
            Some(Outcome::Confirm)
        }
    }

    fn confirm_folder(&mut self, force_ask: bool) -> Option<Outcome> {
        let folder = crate::pyos::expanduser(&self.rename_text);
        let folder = std::path::Path::new(&self.selected_item().detail).join(folder);
        let Some(folder) = folder.to_str().filter(|_| !self.rename_text.is_empty() && folder.is_absolute() && folder.is_dir()) else {
            self.flash("not a folder");
            return None;
        };
        let folder = folder.to_string();
        self.resume_chat(folder, force_ask)
    }

    fn resume_chat(&mut self, folder: String, force_ask: bool) -> Option<Outcome> {
        let Some(command) = crate::history::command_for_item(self.selected_item()) else {
            self.flash("cannot resume this chat");
            return None;
        };
        let state_dir = self.recents.path.as_ref().and_then(|p| p.parent()).map(|p| p.to_path_buf());
        let mut launch = Launch::for_resume(state_dir, command, folder);
        if let Some(place) = self.config.launch_place.filter(|_| !force_ask) {
            match launch.choose_place(Some(place), &mut self.client) {
                Step::Close => return Some(Outcome::Cancel),
                Step::Flash(message) => self.flash(sanitize_terminal(&message)),
                Step::Stay | Step::Back => {}
            }
        }
        self.launch = Some(launch);
        self.dirty = true;
        None
    }

    fn page(&self) -> isize {
        (self.list_height - 1).max(1)
    }

    fn half_page(&self) -> isize {
        (self.list_height / 2).max(1)
    }

    // -- worktrees (see worktree.rs) ------------------------------------------

    fn open_worktrees(&mut self) {
        let snapshot = crate::pyjson::loads(&String::from_utf8_lossy(&self.snapshot_answer)).ok()
            .map(|answer| answer.get("result").get("snapshot").clone())
            .filter(|snapshot| !snapshot.is_null())
            .or_else(|| self.client.snapshot().ok());
        let Some(cwd) = snapshot.as_ref().and_then(worktree::focused_cwd) else {
            self.flash("no folder to find a git repository in");
            return;
        };
        match worktree::Picker::open(&mut self.client, &cwd) {
            Ok(picker) => self.worktree = Some(picker),
            Err(error) => self.flash(sanitize_terminal(&error.message)),
        }
        self.dirty = true;
    }

    fn handle_settings(&mut self, event: &Event) -> Option<Outcome> {
        let panel = self.settings.as_mut()?;
        match panel.handle(event, &mut self.client) {
            settings::Next::Stay => {}
            settings::Next::Back => self.settings = None,
            settings::Next::Close => return Some(Outcome::Cancel),
            settings::Next::Flash(message) => self.flash(sanitize_terminal(&message)),
        }
        None
    }

    fn handle_worktree(&mut self, event: &Event) -> Option<Outcome> {
        let picker = self.worktree.as_mut()?;
        match picker.handle(event, &mut self.client) {
            worktree::Next::Stay => {}
            worktree::Next::Back => self.worktree = None,
            worktree::Next::Close => return Some(Outcome::Cancel),
            worktree::Next::Flash(message) => self.flash(sanitize_terminal(&message)),
            worktree::Next::Agent { folder, pane } => {
                let state_dir = self.recents.path.as_ref().and_then(|p| p.parent()).map(|p| p.to_path_buf());
                let (launch, step) = Launch::for_pane(state_dir, folder, pane, &mut self.client, &self.config);
                let refresh = if launch.is_none() && !matches!(step, Step::Close) {
                    picker.return_to_list(&mut self.client)
                } else {
                    Ok(())
                };
                match step {
                    Step::Close => return Some(Outcome::Cancel),
                    Step::Flash(message) => self.flash(sanitize_terminal(&message)),
                    Step::Stay | Step::Back => {}
                }
                // No agent stage (herdr listed no agents): stay to show why.
                self.launch = launch;
                if let Err(error) = refresh {
                    self.flash(sanitize_terminal(&error.message));
                }
            }
        }
        None
    }

    // -- renaming -----------------------------------------------------------

    /// Open an inline editor for the tab behind the selected row.
    fn request_rename(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let item = self.selected_item();
        let tab_id = item.tab_id.clone().filter(|t| !t.is_empty());
        if item.kind == KIND_PANE || item.kind == KIND_SPACE || tab_id.is_none() {
            self.flash("only tabs and agents can be renamed");
            return;
        }
        self.pending_rename = Some((tab_id.unwrap(), item.title.clone()));
        self.rename_text.clear();
        self.rename_cursor = 0;
        self.dirty = true;
    }

    fn cancel_rename(&mut self) {
        self.pending_rename = None;
        self.rename_text.clear();
        self.rename_cursor = 0;
        self.dirty = true;
    }

    fn set_rename_text(&mut self, text: String, cursor: Option<usize>) {
        let length = char_len(&text);
        self.rename_cursor = cursor.map(|c| c.min(length)).unwrap_or(length);
        self.rename_text = text;
        self.dirty = true;
    }

    fn insert_rename(&mut self, text: &str, pasted: bool) {
        let mut text = sanitize(text, " ");
        if pasted && !self.folder_mode() {
            text = squeeze(&text);
        }
        if text.is_empty() {
            return;
        }
        let joined = format!(
            "{}{}{}",
            char_slice(&self.rename_text, 0, self.rename_cursor),
            text,
            char_from(&self.rename_text, self.rename_cursor)
        );
        let cursor = self.rename_cursor + char_len(&text);
        self.set_rename_text(joined, Some(cursor));
    }

    fn rename_delete_word(&mut self) {
        if self.rename_cursor == 0 {
            return;
        }
        let head = delete_word_head(&self.rename_text, self.rename_cursor);
        let cursor = char_len(&head);
        let text = format!("{}{}", head, char_from(&self.rename_text, self.rename_cursor));
        self.set_rename_text(text, Some(cursor));
    }

    fn confirm_rename(&mut self) {
        let Some((tab_id, old_title)) = self.pending_rename.clone() else { return };
        let label = pystr::strip(&self.rename_text).to_string();
        if label.is_empty() || label == old_title {
            self.cancel_rename();
            self.flash("name unchanged");
            return;
        }
        if let Err(error) = self.client.rename_tab(&tab_id, &label) {
            self.flash(error.message);
            return;
        }
        self.cancel_rename();
        self.refresh(false);
        self.flash(format!("renamed to {}", label));
    }

    /// The rename editor owns input until it is saved or cancelled.
    fn handle_rename(&mut self, event: &Event) -> Option<Outcome> {
        let name = match event {
            Event::Text(text) => {
                self.insert_rename(text, false);
                return None;
            }
            Event::Paste(text) => {
                self.insert_rename(text, true);
                return None;
            }
            Event::Key(name) => name.as_str(),
            Event::Mouse { .. } => return None,
        };
        match name {
            name if self.folder_mode() && (name == "enter" || name == self.config.ask_key) => {
                return self.confirm_folder(name == self.config.ask_key);
            }
            "esc" | "ctrl+g" => self.cancel_rename(),
            "ctrl+c" | "ctrl+q" => {
                self.cancel_rename();
                return Some(Outcome::Cancel);
            }
            "enter" => self.confirm_rename(),
            "home" | "ctrl+home" | "ctrl+a" => {
                self.rename_cursor = 0;
                self.dirty = true;
            }
            "end" | "ctrl+end" | "ctrl+e" => {
                self.rename_cursor = char_len(&self.rename_text);
                self.dirty = true;
            }
            "left" => {
                self.rename_cursor = self.rename_cursor.saturating_sub(1);
                self.dirty = true;
            }
            "right" => {
                self.rename_cursor = (self.rename_cursor + 1).min(char_len(&self.rename_text));
                self.dirty = true;
            }
            "backspace" | "ctrl+h" => {
                if self.rename_cursor > 0 {
                    let text = format!(
                        "{}{}",
                        char_slice(&self.rename_text, 0, self.rename_cursor - 1),
                        char_from(&self.rename_text, self.rename_cursor)
                    );
                    self.set_rename_text(text, Some(self.rename_cursor - 1));
                }
            }
            "delete" | "ctrl+d" => {
                if self.rename_cursor < char_len(&self.rename_text) {
                    let text = format!(
                        "{}{}",
                        char_slice(&self.rename_text, 0, self.rename_cursor),
                        char_from(&self.rename_text, self.rename_cursor + 1)
                    );
                    self.set_rename_text(text, Some(self.rename_cursor));
                }
            }
            "ctrl+u" => self.set_rename_text(String::new(), None),
            "ctrl+w" => self.rename_delete_word(),
            _ => {}
        }
        None
    }

    // -- closing ------------------------------------------------------------

    /// Arm the confirmation for the selected row's tab.
    ///
    /// Rows are per agent, so a tab running two of them shows up twice; the
    /// confirmation says how many are going, because the tab takes them all.
    fn request_close(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let item = self.selected_item();
        let tab_id = item.tab_id.clone().filter(|t| !t.is_empty());
        if item.kind == KIND_PANE || item.kind == KIND_SPACE || tab_id.is_none() {
            self.flash("only tabs and agents can be closed");
            return;
        }
        let tab_id = tab_id.unwrap();
        let agents = self.items().iter().filter(|o| o.kind == KIND_AGENT && o.tab_id.as_deref() == Some(tab_id.as_str())).count();
        self.pending_close = Some((tab_id, item.title.clone(), agents));
        self.dirty = true;
    }

    fn confirm_close(&mut self) {
        let Some((tab_id, title, _)) = self.pending_close.take() else { return };
        if let Err(error) = self.client.close_tab(&tab_id) {
            self.flash(error.message);
            return;
        }
        self.refresh(true);
        self.flash(format!("closed {}", title));
    }

    /// An armed close owns the keyboard: every key answers it, once.
    ///
    /// Deliberately not the delete keys themselves -- they repeat when held,
    /// and a repeat should never be read as a yes.
    fn handle_confirm(&mut self, event: &Event) -> Option<Outcome> {
        match event {
            Event::Key(name) if name == "enter" => {
                self.confirm_close();
                return None;
            }
            Event::Key(name) if name == "ctrl+c" || name == "ctrl+q" => {
                // The panic exit stays the panic exit.
                self.pending_close = None;
                return Some(Outcome::Cancel);
            }
            Event::Text(text) if text == "y" || text == "Y" => {
                self.confirm_close();
                return None;
            }
            _ => {}
        }
        self.pending_close = None;
        self.dirty = true;
        None
    }

    fn handle_mouse(&mut self, kind: MouseKind, y: i128) -> Option<Outcome> {
        match kind {
            MouseKind::WheelUp => {
                self.move_by(-3, false);
                return None;
            }
            MouseKind::WheelDown => {
                self.move_by(3, false);
                return None;
            }
            MouseKind::Release => return None,
            MouseKind::Press => {}
        }
        let row_index = y - 1 - self.list_top as i128;
        if row_index < 0 || row_index >= self.list_height as i128 {
            return None;
        }
        let target = self.offset as i128 + row_index;
        if target >= self.rows.len() as i128 {
            return None;
        }
        if target == self.selected as i128 {
            return self.confirm_selected();
        }
        self.selected = target as usize;
        self.list_focus = true;
        self.dirty = true;
        None
    }

    // -- preview ------------------------------------------------------------

    fn preview_lines(&mut self, item: Option<usize>) -> (Vec<String>, bool) {
        let Some(index) = item else { return (Vec::new(), false) };
        let item = &self.pool[index];
        let Some(pane_id) = item.pane_id.clone().filter(|p| !p.is_empty()) else { return (Vec::new(), false) };
        if item.kind == KIND_SPACE {
            return (Vec::new(), false);
        }
        let cached = self.preview_cache.get(&pane_id);
        let now = monotonic();
        if let Some((taken, lines)) = cached {
            if now - taken < PREVIEW_TTL {
                return (lines.clone(), false);
            }
        }
        let lines = cached.map(|(_, lines)| lines.clone()).unwrap_or_default();
        if self.preview_pending.as_ref().map(|(p, _)| *p != pane_id).unwrap_or(true) {
            self.preview_pending = Some((pane_id, now + PREVIEW_DEBOUNCE));
        }
        (lines, true)
    }

    fn pump_preview(&mut self, height: isize) {
        let Some((pane_id, due)) = self.preview_pending.clone() else { return };
        if monotonic() < due {
            return;
        }
        self.preview_pending = None;
        let text = self.client.read_pane(&pane_id, height.max(4) as i64, "visible").unwrap_or_default();
        let mut lines: Vec<String> = pystr::splitlines(&text).iter().map(|line| sanitize(line, " ")).collect();
        while lines.last().map(|l| pystr::strip(l).is_empty()).unwrap_or(false) {
            lines.pop();
        }
        self.preview_cache.insert(pane_id, (monotonic(), lines));
        self.dirty = true;
    }

    // -- running time -------------------------------------------------------

    /// How long the row's process has been up, queueing a first reading.
    ///
    /// A start time never moves, so each pane is read once and then ticked
    /// locally -- the list stays live without paying for it every refresh.
    fn age_of(&mut self, index: usize) -> Option<f64> {
        let item = &self.pool[index];
        let pane_id = item.pane_id.as_deref().filter(|p| !p.is_empty())?;
        if item.kind == KIND_SPACE || !self.config.running_time {
            // Disabled: never enqueue, so pump_ages never runs ps/process_info.
            return None;
        }
        match self.ages.get(pane_id) {
            None => {
                if !self.age_queue.iter().any(|p| p == pane_id) {
                    self.age_queue.push(pane_id.to_string());
                }
                None
            }
            Some(None) => None,
            Some(Some((taken, seconds))) => Some(seconds + (monotonic() - taken)),
        }
    }

    /// Date every queued pane in one pass.
    ///
    /// Each pane still costs its own `pane.process_info`, in queue order, but
    /// the process table is read once for all of them: a screenful of new
    /// rows waits on one `ps` rather than one each, so input waits on at
    /// most one too.
    fn pump_ages(&mut self) {
        let mut panes: Vec<String> = Vec::new();
        for pane_id in std::mem::take(&mut self.age_queue) {
            if !self.ages.contains_key(&pane_id) && !panes.contains(&pane_id) {
                panes.push(pane_id);
            }
        }
        if panes.is_empty() {
            return;
        }
        let pids: Vec<Option<Value>> =
            self.client.process_infos(&panes).into_iter().map(|info| info.ok().and_then(|info| pid_for(&info))).collect();
        let readings = elapsed_seconds_many(&pids);
        for (pane_id, seconds) in panes.into_iter().zip(readings) {
            // A pane that cannot be dated is remembered as such: one failed
            // reading is enough, and the row simply shows no time.
            self.ages.insert(pane_id, seconds.map(|s| (monotonic(), s)));
        }
        self.dirty = true;
    }

    // -- drawing ------------------------------------------------------------

    pub fn draw(&mut self, terminal: &mut Terminal) {
        let (width, height) = terminal.size();
        let (width, height) = (width as isize, height as isize);
        let rows = self.compose(width, height);
        let payload = self.painter.frame(&rows, width.max(0) as usize, height.max(0) as usize);
        if !payload.is_empty() {
            // A frame with nothing to say says nothing: no bytes, no syscall.
            terminal.write(&payload);
            terminal.flush();
        }
        self.dirty = false;
    }

    pub fn benchmark_first_frame(&mut self, width: isize, height: isize) {
        let rows = self.compose(width, height);
        let _ = self.painter.frame(&rows, width.max(0) as usize, height.max(0) as usize);
    }

    /// The rows of one frame at this size, before painting.
    fn compose(&mut self, width: isize, height: isize) -> Vec<String> {
        let preview_on = self.prefix_help.is_none() && self.launch.is_none() && self.worktree.is_none() && self.settings.is_none() && self.preview_enabled
            && self.config.fits_preview((width - 2).max(0), self.preview_chosen);
        let layout = compute_layout(width, height, preview_on);
        self.preview_showing = layout.preview_width != 0;
        if !self.preview_showing {
            self.preview_pending = None;
        }
        self.list_top = layout.list_top;
        self.list_height = layout.list_height;
        self.scroll_into_view(layout.list_height);

        let mut rows: Vec<String> = Vec::new();
        let mut rule_role = "unknown";
        let chip = scope_label(self.scope);
        let placeholder = match (self.config.actions, layout.inner_width >= 62) {
            (false, _) => PLACEHOLDER,
            (true, true) => PLACEHOLDER_ACTIONS,
            (true, false) => PLACEHOLDER_ACTIONS_SHORT,
        };
        if self.prefix_help.is_some() {
            rows.push(format!(" {}", render::render_input(
                &self.theme, "", 0, layout.inner_width, "choose a prefix…", "", PREFIX_HELP_SIGIL
            )));
        } else if let Some((_, old_title)) = self.pending_rename.as_ref().filter(|_| self.launch.is_none()) {
            let (hint, chip, prompt) = if self.folder_mode() {
                (format!("folder for “{}”", old_title), "⏎ resume · esc back", "folder ❯")
            } else {
                (format!("new name for “{}”", old_title), "⏎ save · esc keep", "rename ❯")
            };
            let folder_text;
            let display = if self.folder_mode() {
                folder_text = self.rename_text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>();
                &folder_text
            } else {
                &self.rename_text
            };
            rows.push(format!(
                " {}",
                render::render_input(&self.theme, display, self.rename_cursor, layout.inner_width, &hint, chip, prompt)
            ));
        } else if let Some(panel) = self.settings.as_ref() {
            let (hint, chip, prompt) = panel.prompt();
            rows.push(format!(" {}", render::render_input(&self.theme, "", 0, layout.inner_width, hint, &chip, prompt)));
        } else if let Some(picker) = self.worktree.as_ref().filter(|_| self.launch.is_none()) {
            let (hint, chip, prompt) = picker.prompt();
            rows.push(format!(
                " {}",
                render::render_input(&self.theme, &sanitize_terminal(&picker.text), char_len(&picker.text), layout.inner_width, hint, &chip, prompt)
            ));
        } else if let Some(launch) = &self.launch {
            let (hint, chip) = launch.prompt();
            rows.push(format!(
                " {}",
                render::render_input(&self.theme, &sanitize_terminal(&launch.text), char_len(&launch.text), layout.inner_width, hint, &chip, "new ❯")
            ));
        } else {
            if !self.list_focus {
                rule_role = "accent";
            }
            rows.push(format!(
                " {}",
                render::render_search_input(&self.theme, &self.query, self.cursor, layout.inner_width, placeholder, chip, !self.list_focus)
            ));
        }
        if layout.rules {
            rows.push(format!(" {}", render::render_rule(&self.theme, layout.inner_width, rule_role)));
        }

        let selected = if self.rows.is_empty() { None } else { Some(self.rows[self.selected].item) };
        let mut preview_body: Vec<String> = Vec::new();
        if layout.preview_width != 0 {
            let (lines, loading) = self.preview_lines(selected);
            preview_body = render::render_preview(
                &self.theme,
                selected.map(|i| &self.pool[i]),
                &lines,
                layout.preview_width,
                layout.list_height,
                loading,
            );
        }

        let list_body = if let Some(selected) = self.prefix_help {
            self.prefix_rows(selected, &layout)
        } else if let Some(panel) = self.settings.as_mut() {
            panel.rows(&self.theme, layout.list_width, layout.list_height)
        } else if let Some(launch) = self.launch.as_mut() {
            launch.rows(&self.theme, layout.list_width, layout.list_height)
        } else if let Some(picker) = self.worktree.as_mut() {
            picker.rows(&self.theme, layout.list_width, layout.list_height)
        } else {
            self.list_rows(&layout)
        };
        for index in 0..layout.list_height.max(0) as usize {
            let left = list_body.get(index).map(|s| s.as_str()).unwrap_or("");
            if layout.preview_width != 0 {
                let right = preview_body.get(index).map(|s| s.as_str()).unwrap_or("");
                let left = pad(left, layout.list_width);
                let separator = self.theme.paint("unknown", render::SEPARATOR);
                rows.push(format!(" {}{}{}", left, separator, right));
            } else {
                rows.push(format!(" {}", left));
            }
        }

        if layout.footer {
            if layout.rules {
                rows.push(format!(" {}", render::render_rule(&self.theme, layout.inner_width, "unknown")));
            }
            rows.push(format!(" {}", self.footer(layout.inner_width)));
        }
        rows
    }

    /// Forget what is on screen, so the next draw repaints all of it.
    pub fn invalidate(&mut self) {
        self.painter.reset();
        self.dirty = true;
    }

    fn scroll_into_view(&mut self, height: isize) {
        if self.rows.is_empty() {
            self.offset = 0;
            return;
        }
        let (selected, mut offset) = (self.selected as isize, self.offset as isize);
        if selected < offset {
            offset = selected;
        } else if selected >= offset + height {
            offset = selected - height + 1;
        }
        self.offset = offset.min((self.rows.len() as isize - height).max(0)).max(0) as usize;
    }

    fn prefix_rows(&self, selected: usize, layout: &Layout) -> Vec<String> {
        let prefixes = self.active_prefixes();
        let mut height = layout.list_height as usize;
        let mut rows = Vec::new();
        if height > 1 {
            rows.push(render::render_footer(&self.theme, layout.list_width, &[
                ("↑↓/j/k/^n/^p", "move"), ("g/G/Home/End", "ends"), ("PgUp/PgDn/^u/^d", "½ page"),
                ("←→", "fold"), ("alt+1–9", "pick"),
            ], ""));
            height -= 1;
        }
        let Some(key_width) = prefixes.clone().map(|(key, _)| display_width(key) as isize).max() else {
            rows.push(truncate("no prefixes configured", layout.list_width));
            return rows;
        };
        let key_width = key_width.min((layout.list_width / 3).max(1));
        // Reserve room for the icon legend; the prefix list scrolls instead.
        let legend = if height >= 8 { crate::icons::legend_rows(&self.theme, layout.list_width, 3) } else { Vec::new() };
        let legend_height = if legend.is_empty() { 0 } else { legend.len() + 1 };
        let height = height - legend_height;
        let offset = (selected + 1).saturating_sub(height);
        rows.extend(prefixes.enumerate().skip(offset).take(height).map(|(i, (key, scope))| {
            let marker = if i == selected { "▌ " } else { "  " };
            let line = truncate(&format!("{marker}{}  {}", pad(&truncate(key, key_width), key_width), scope_label(scope)), layout.list_width);
            if i == selected { self.theme.paint("accent", &line) } else { line }
        }));
        if legend_height > 0 {
            rows.push(self.theme.paint("muted", "  icons"));
            rows.extend(legend);
        }
        rows
    }

    fn list_rows(&mut self, layout: &Layout) -> Vec<String> {
        if self.rows.is_empty() {
            let filter = if self.scope != "all" { scope_label(self.scope) } else { "" };
            let empty = render::render_empty_state(&self.theme, layout.list_width, &self.query, !self.items().is_empty(), filter);
            let top = ((layout.list_height - empty.len() as isize).max(0) / 2) as usize;
            let mut out = vec![String::new(); top];
            out.extend(empty);
            return out;
        }
        let marks = scrollbar_column(self.rows.len() as isize, layout.list_height, self.offset as isize, layout.list_height);
        let content_width = layout.list_width - if marks.is_empty() { 0 } else { 1 };
        let mut out = Vec::new();
        for index in 0..layout.list_height.max(0) {
            let position = self.offset + index as usize;
            let mut body = if position >= self.rows.len() {
                String::new()
            } else {
                let item_index = self.rows[position].item;
                let age = self.age_of(item_index);
                render::render_row(
                    &self.theme,
                    &self.pool[item_index],
                    &self.rows[position],
                    content_width,
                    position == self.selected,
                    self.list_focus,
                    age,
                )
            };
            if !marks.is_empty() {
                let mark = marks.get(&index).copied().unwrap_or(" ");
                body = format!("{}{}", pad(&body, content_width), self.theme.paint("unknown", mark));
            }
            out.push(body);
        }
        out
    }

    fn footer(&self, width: isize) -> String {
        if self.prefix_help.is_some() {
            return render::render_footer(&self.theme, width, &[("↑↓", "move"), ("⏎", "apply"), ("esc", "back")], "prefixes");
        }
        if let Some((_, title, agents)) = &self.pending_close {
            let detail = if *agents > 1 { format!(" and {agents} agents") } else { String::new() };
            return render::render_confirm(&self.theme, width, "close", "close", title, &detail);
        }
        if let Some(panel) = self.settings.as_ref().filter(|p| p.confirming()) {
            return panel.footer(&self.theme, width);
        }
        if let Some(picker) = self.worktree.as_ref().filter(|p| p.removing()) {
            return picker.footer(&self.theme, width);
        }
        if let Some(status) = &self.status {
            if !status.is_empty() && monotonic() < self.status_until {
                return self.theme.paint("accent", status);
            }
        }
        if self.pending_rename.is_some() && self.launch.is_none() {
            return if self.folder_mode() {
                render::render_footer(&self.theme, width, &[("⏎", "resume"), (&self.config.ask_key, "ask"), ("esc", "keep"), ("^u", "clear")], "folder")
            } else {
                render::render_footer(&self.theme, width, &[("⏎", "save"), ("esc", "keep"), ("^u", "clear")], "renaming")
            };
        }
        if let Some(launch) = &self.launch {
            return render::render_footer(&self.theme, width, &launch.hints(&self.config.ask_key), &launch.choices.len().to_string());
        }
        if let Some(panel) = &self.settings {
            return panel.footer(&self.theme, width);
        }
        if let Some(picker) = &self.worktree {
            return picker.footer(&self.theme, width);
        }
        // Headings the tree adds to give a match its place are not matches.
        let shown = self.rows.len() - self.tree_headers;
        let total = match self.scope {
            "pane" => self.pane_items().len(),
            "action" => self.action_items().len(),
            scope if is_history(scope) => self.pool.len() - self.history_start,
            "all" if self.query.is_empty() => shown,
            "all" => self.pool.len(),
            _ => self.items().len(),
        };
        let headers_above = self.rows.iter().take(self.selected).filter(|r| r.tree.is_header()).count();
        let position = (self.selected + 1).saturating_sub(headers_above).min(shown);
        let counter = match (shown, shown != total) {
            (0, true) => format!("0/{}", total),
            (0, false) => total.to_string(),
            (_, true) => format!("{}/{} of {}", position, shown, total),
            _ => format!("{}/{}", position, shown),
        };
        if is_history(self.scope) && width >= 52 {
            let open = !self.rows.is_empty() && self.selected_item().pane_id.is_some();
            // Date runs newest first and name A-Z by default; the arrow shows the direction.
            let sort = format!("{} {}", if self.history_by_name { "name" } else { "date" }, if self.history_by_name != self.history_reversed { "↑" } else { "↓" });
            let sort_label = format!("sort {sort}");
            let mut hints = vec![("↑↓", "move"), ("⏎", if open { "jump" } else { "resume" }), (if self.list_focus { "sort" } else { "alt+s" }, if self.list_focus { sort.as_str() } else { sort_label.as_str() })];
            if self.list_focus {
                hints.extend([("s", "mode"), ("n", "name"), ("d", "date")]);
            }
            hints.extend([("in:", "folder"), ("agent:", "name"), ("since:", "2h"), ("open:", ""), ("^f", "folder"), ("esc", "back")]);
            return render::render_mode_footer(&self.theme, width, &hints, &counter, self.list_focus);
        }
        let chats = self.shows_chats();
        if self.query.is_empty() && self.config.show_prefix_hints && !chats {
            let mut seen = HashSet::new();
            let (general, chats): (Vec<_>, Vec<_>) = self.active_prefixes()
                .filter(|(_, scope)| seen.insert(*scope))
                .partition(|(_, scope)| !is_history(scope) || *scope == "history");
            let hints: Vec<(&str, &str)> = general.into_iter()
                .map(|(key, scope)| (key, scope_label(scope)))
                .chain(std::iter::once((PREFIX_HELP_SIGIL, "help")))
                .chain(chats.into_iter().map(|(key, scope)| (key, scope_label(scope))))
                .collect();
            return render::render_mode_footer(&self.theme, width, &hints, &counter, self.list_focus);
        }
        let kind = if self.rows.is_empty() { "" } else { self.selected_item().kind };
        let mut hints: Vec<(&str, &str)> = vec![
            ("↑↓", "move"),
            (
                "⏎",
                match kind {
                    KIND_ACTION => "run",
                    KIND_HISTORY => "resume",
                    _ => "jump",
                },
            ),
            ("⇥", "scope"),
            (if self.query.is_empty() && self.scope == "all" { "⌫" } else { "⌦" }, "close"),
            if kind == KIND_HISTORY { ("^f", "folder") } else { ("^r", "rename") },
            ("^o", "preview"),
            ("esc", if self.preview_showing || !self.query.is_empty() || self.scope != "all" { "back" } else { "quit" }),
        ];
        let sort = format!("{} {}", if self.history_by_name { "name" } else { "date" }, if self.history_by_name != self.history_reversed { "↑" } else { "↓" });
        let sort_label = format!("sort {sort}");
        if chats {
            let sort_hints = if self.list_focus { vec![("sort", sort.as_str()), ("s", "mode"), ("n", "name"), ("d", "date")] } else { vec![("alt+s", sort_label.as_str())] };
            hints.splice(2..2, sort_hints);
        }
        if width < 52 {
            hints = vec![("↑↓", ""), ("⏎", ""), ("esc", "")];
        }
        render::render_mode_footer(&self.theme, width, &hints, &counter, self.list_focus)
    }

    // -- main loop ----------------------------------------------------------

    pub fn run(&mut self, terminal: &mut Terminal, mut appearance_pending: bool) -> Option<usize> {
        let mut decoder = KeyDecoder::new();
        if self.load_visible_history() {
            let keep = self.rows.get(self.selected).map(|row| self.pool[row.item].key.clone());
            self.rebuild(keep);
        }
        self.draw(terminal);
        let appearance_deadline = monotonic() + 0.03;
        let mut escape_deadline: Option<f64> = None;
        loop {
            self.pump_initial_refresh();
            if self.dirty {
                self.draw(terminal);
            }
            let timeout = if appearance_pending && escape_deadline.is_none() && monotonic() < appearance_deadline {
                appearance_deadline - monotonic()
            } else {
                self.next_timeout(escape_deadline)
            };
            if terminal.wait(timeout) {
                let data = terminal.read();
                if data.is_empty() {
                    return None;
                }
                let events = decoder.feed(&data);
                if let Some(appearance) = decoder.take_appearance().filter(|_| appearance_pending) {
                    appearance_pending = false;
                    let mut theme = self.config.bar_theme(Some(appearance));
                    theme.agent_icons = self.theme.agent_icons;
                    self.theme = theme;
                    self.invalidate();
                }
                let outcome = self.consume(&events);
                escape_deadline = if decoder.pending_escape() { Some(monotonic() + ESC_TIMEOUT) } else { None };
                match outcome {
                    Some(Outcome::Cancel) => return None,
                    Some(Outcome::Confirm) => return if self.rows.is_empty() { None } else { Some(self.rows[self.selected].item) },
                    None => {}
                }
            } else if let Some(deadline) = escape_deadline {
                if monotonic() >= deadline {
                    escape_deadline = None;
                    let events = decoder.flush();
                    if let Some(Outcome::Cancel) = self.consume(&events) {
                        return None;
                    }
                }
            }

            if terminal.take_resize() {
                self.invalidate();
            }
            let now = monotonic();
            if now - self.last_refresh >= self.config.refresh_ms as f64 / 1000.0 {
                self.refresh(false);
            }
            if self.launch.as_mut().is_some_and(Launch::poll_discovery) {
                self.dirty = true;
            }
            if self.worktree.as_mut().is_some_and(worktree::Picker::poll) {
                self.dirty = true;
            }
            if !appearance_pending || now >= appearance_deadline {
                self.pump_preview(self.list_height);
                self.pump_ages();
            }
            if self.status.as_deref().map(|s| !s.is_empty()).unwrap_or(false) && now >= self.status_until {
                self.status = None;
                self.dirty = true;
            }
            if self.dirty {
                self.draw(terminal);
            }
        }
    }

    fn consume(&mut self, events: &[Event]) -> Option<Outcome> {
        let mut outcome: Option<Outcome> = None;
        for event in events {
            if matches!(event, Event::Key(name) if matches!(name.as_str(), "ctrl+alt+k" | "cmd+k")) {
                return Some(Outcome::Cancel);
            }
            if let Some(selected) = self.prefix_help {
                if let Some(outcome) = self.handle_prefix_help(selected, event) {
                    return Some(outcome);
                }
                continue;
            }
            if self.pending_close.is_some() {
                if let Some(found) = self.handle_confirm(event) {
                    outcome = Some(found);
                }
                if matches!(outcome, Some(Outcome::Cancel)) {
                    return outcome;
                }
                continue;
            }
            if self.settings.is_some() {
                self.dirty = true;
                if let Some(outcome) = self.handle_settings(event) {
                    return Some(outcome);
                }
                continue;
            }
            if self.launch.is_none() && self.worktree.is_some() {
                self.dirty = true;
                if let Some(outcome) = self.handle_worktree(event) {
                    return Some(outcome);
                }
                continue;
            }
            if let Some(launch) = self.launch.as_mut() {
                self.dirty = true;
                match launch.handle(event, &mut self.client, &self.config) {
                    Step::Stay => {}
                    Step::Back => {
                        self.launch = None;
                        if let Some(picker) = &mut self.worktree {
                            if let Err(error) = picker.return_to_list(&mut self.client) {
                                self.flash(sanitize_terminal(&error.message));
                            }
                        }
                    }
                    Step::Close => return Some(Outcome::Cancel),
                    Step::Flash(message) => self.flash(sanitize_terminal(&message)),
                }
                continue;
            }
            if self.pending_rename.is_some() {
                if let Some(found) = self.handle_rename(event) {
                    return Some(found);
                }
                continue;
            }
            let found = match event {
                Event::Key(name) => self.handle_key(name),
                Event::Text(text) if matches!(text.as_str(), "j" | "k" | "g" | "G")
                    && (self.list_focus || (self.query.is_empty() && !is_history(self.scope)))
                    && !(self.query.is_empty() && self.active_prefixes().any(|(key, _)| key.starts_with(text))) =>
                {
                    self.handle_key(text)
                }
                Event::Text(text) => {
                    self.insert(text, false);
                    None
                }
                Event::Paste(text) => {
                    self.insert(text, true);
                    None
                }
                Event::Mouse { kind, y, .. } => self.handle_mouse(*kind, *y),
            };
            if found.is_some() {
                outcome = found;
            }
            if outcome.is_some() {
                return outcome;
            }
        }
        outcome
    }

    fn next_timeout(&self, escape_deadline: Option<f64>) -> f64 {
        let now = monotonic();
        if self.initial_refresh.is_some() {
            return 0.01;
        }
        if !self.age_queue.is_empty() {
            // Readings outstanding: come straight back for them, so a freshly
            // drawn list fills in its times in the next frame. A zero wait
            // still takes any input that is already waiting first.
            return 0.0;
        }
        let mut deadline = self.last_refresh + self.config.refresh_ms as f64 / 1000.0;
        if let Some((_, due)) = &self.preview_pending {
            deadline = deadline.min(*due);
        }
        if let Some(escape) = escape_deadline {
            deadline = deadline.min(escape);
        }
        if self.status.as_deref().map(|s| !s.is_empty()).unwrap_or(false) {
            deadline = deadline.min(self.status_until);
        }
        if self.worktree.as_ref().is_some_and(worktree::Picker::busy) {
            deadline = deadline.min(now + 0.05);
        }
        (deadline - now).max(0.01)
    }
}

/// The action rows for this platform, or none when Herdr cannot list them:
/// the session rows still work, so a failure is not worth a message.
pub fn load_actions(client: &mut HerdrClient) -> Vec<Item> {
    let Ok(actions) = client.plugin_actions() else { return Vec::new() };
    // Actions of a disabled plugin are listed but refused.
    let enabled: Option<Vec<String>> = crate::renaming_guard::installed_plugins(client).ok().map(|plugins| {
        plugins
            .iter()
            .filter(|plugin| plugin.get("enabled").map(|v| v.truthy()).unwrap_or(false))
            .filter_map(|plugin| plugin.get("plugin_id").and_then(|v| v.as_str()).map(String::from))
            .collect()
    });
    build_action_items(&actions, enabled.as_deref(), PLATFORM)
}

/// Whether the bar runs in Herdr's popup, which exports no pane id.
pub fn in_popup() -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    set("HERDR_PLUGIN_ENTRYPOINT_ID") && !set("HERDR_PANE_ID")
}

/// Run an action row's action, then get out of its way.
///
/// Herdr holds one popup at a time and refuses a second, and many actions
/// open one. The bar's own popup would otherwise close only once Herdr sees
/// the process exit, so it is closed here, right after the invoke, well
/// before the action's command has started and asked for its own.
pub fn run_action(client: &mut HerdrClient, item: &Item, popup: bool) -> Result<()> {
    let Some((plugin_id, action_id)) = &item.plugin_action else { return Ok(()) };
    client.invoke_action(plugin_id, action_id)?;
    if popup {
        // Closing the popup ends this process; a failure leaves the exit to do it.
        let _ = client.close_popup();
    }
    Ok(())
}

/// Focus whatever the row points at.
pub fn jump(client: &mut HerdrClient, item: &Item) -> Result<()> {
    if item.kind == KIND_SPACE {
        return client.focus_workspace(&item.workspace_id);
    }
    if let Some(tab_id) = item.tab_id.as_deref().filter(|t| !t.is_empty()) {
        client.focus_tab(tab_id)?;
    }
    if let Some(pane_id) = item.pane_id.as_deref().filter(|p| !p.is_empty()) {
        if item.kind == KIND_AGENT || item.kind == KIND_HISTORY {
            client.focus_agent(pane_id)?;
        } else if item.kind == KIND_PANE {
            client.focus_pane(pane_id)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::items::ItemInit;
    #[cfg(unix)]
    use crate::pyjson;
    use crate::pyjson::Map;
    #[cfg(unix)]
    use crate::testutil;

    fn item_with(fields: &[&str]) -> Item {
        let get = |i: usize| fields.get(i).map(|s| s.to_string()).unwrap_or_default();
        Item::new(ItemInit {
            kind: KIND_TAB,
            key: "k".into(),
            title: get(0),
            detail: get(1),
            subtitle: get(2),
            workspace_id: String::new(),
            workspace_label: get(3),
            tab_id: None,
            pane_id: None,
            agent: None,
            agent_name: None,
            status: String::new(),
            tab_number: None,
            focused: false,
            extra_terms: fields.iter().skip(4).map(|s| s.to_string()).collect(),
        })
    }

    fn score(terms: &[&str], fields: &[&str]) -> Option<(i64, BTreeMap<usize, Vec<usize>>)> {
        let item = item_with(fields);
        assert_eq!(item.fields.len(), fields.len());
        let terms: Vec<Term> = terms.iter().map(|t| Term::new(t)).collect();
        let mut memo = Memo::default();
        score_item(&terms, &item, &mut memo)
    }

    #[test]
    fn terms_may_match_different_fields() {
        assert!(score(&["retry", "codex"], &["retry queue backoff", "erestor", "codex"]).is_some());
    }

    #[test]
    fn a_term_matching_nothing_rejects_the_row() {
        assert!(score(&["nope"], &["retry queue", "erestor"]).is_none());
    }

    #[test]
    fn positions_are_keyed_by_the_field_that_won_the_term() {
        let (_, positions) = score(&["codex"], &["retry queue backoff", "codex"]).unwrap();
        assert_eq!(positions, BTreeMap::from([(1, vec![0, 1, 2, 3, 4])]));
    }

    #[test]
    fn each_term_highlights_its_own_field() {
        let (_, positions) = score(&["retry", "codex"], &["retry queue", "codex"]).unwrap();
        assert_eq!(positions.keys().copied().collect::<Vec<_>>(), vec![0, 1]);
    }

    #[test]
    fn title_matches_outrank_field_matches() {
        let (title_hit, _) = score(&["retry"], &["retry queue", "other"]).unwrap();
        let (field_hit, _) = score(&["retry"], &["something else", "retry"]).unwrap();
        assert!(title_hit > field_hit);
    }

    #[test]
    fn false_hides_the_preview_to_begin_with() {
        let config = config_of(&[("preview", Value::Bool(false))]);
        assert!(!config.preview_starts_on());
        assert!(config.fits_preview(120, true));
    }

    #[test]
    fn auto_waits_for_a_wide_popup_unless_asked() {
        let config = Config::default();
        assert!(config.preview_starts_on());
        assert!(!config.fits_preview(88, false));
        assert!(config.fits_preview(88, true));
        assert!(config.fits_preview(120, false));
    }

    #[test]
    fn true_keeps_the_preview_in_narrower_popups() {
        let config = config_of(&[("preview", Value::Bool(true))]);
        assert!(config.preview_starts_on());
        assert!(config.fits_preview(70, false));
        assert!(!config.fits_preview(40, false));
    }

    fn config_of(entries: &[(&str, Value)]) -> Config {
        let mut map = Map::new();
        for (key, value) in entries {
            map.insert(*key, value.clone());
        }
        Config::from_values(&map)
    }

    // -- a fake Herdr ---------------------------------------------------------

    #[cfg(unix)]
    const PLUGIN_ACTIONS: &str = r#"[
        {"plugin_id": "herdr-servers", "action_id": "open", "title": "Open servers", "description": "Every dev server running"},
        {"plugin_id": "herdr-servers", "action_id": "broken", "title": "Broken servers"},
        {"plugin_id": "herdr-servers", "action_id": "week", "title": "Weekly digest"},
        {"plugin_id": "herdr-stats", "action_id": "open", "title": "Open stats"},
        {"plugin_id": "herdr-bar", "action_id": "open", "title": "Open bar"}
    ]"#;

    #[cfg(unix)]
    const PLUGINS: &str = r#"[
        {"plugin_id": "herdr-servers", "enabled": true},
        {"plugin_id": "herdr-stats", "enabled": false},
        {"plugin_id": "herdr-bar", "enabled": true}
    ]"#;

    /// What the Python tests' FakeClient held.
    #[cfg(unix)]
    struct State {
        snapshot: Value,
        calls: Vec<Vec<String>>,
        fail: bool,
        close_error: Option<String>,
        rename_error: Option<String>,
        /// Panes the fake can date (it reports this test process for them).
        ages: Value,
        age_error: bool,
        start_delay: std::time::Duration,
        /// Errors the next `agent.start` calls return, in order.
        start_errors: Vec<String>,
    }

    #[cfg(unix)]
    type Shared = std::sync::Arc<std::sync::Mutex<State>>;

    #[cfg(unix)]
    struct Fake {
        state: Shared,
        path: std::path::PathBuf,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(unix)]
    fn s(value: &Value, key: &str) -> String {
        value.get(key).as_str().unwrap_or("").to_string()
    }

    #[cfg(unix)]
    fn ok(result: Map) -> Value {
        let mut response = Map::new();
        response.insert("result", Value::Dict(result));
        Value::Dict(response)
    }

    #[cfg(unix)]
    fn err(message: &str) -> Value {
        let mut error = Map::new();
        error.insert("message", Value::str(message));
        let mut response = Map::new();
        response.insert("error", Value::Dict(error));
        Value::Dict(response)
    }

    #[cfg(unix)]
    fn answer(state: &Shared, request: &Value) -> Value {
        let mut state = state.lock().unwrap();
        let params = request.get("params").clone();
        let method = s(request, "method");
        let mut result = Map::new();
        match method.as_str() {
            "session.snapshot" => {
                if state.fail {
                    return err("herdr is not running");
                }
                result.insert("snapshot", state.snapshot.clone());
            }
            "pane.read" => {
                state.calls.push(vec!["read".into(), s(&params, "pane_id")]);
                let mut read = Map::new();
                read.insert("text", Value::str(testutil::preview_text()));
                result.insert("read", Value::Dict(read));
            }
            "pane.process_info" => {
                let pane = s(&params, "pane_id");
                state.calls.push(vec!["age".into(), pane.clone()]);
                if state.age_error {
                    return err("herdr is not running");
                }
                let mut info = Map::new();
                if !state.ages.get(&pane).is_null() {
                    info.insert("shell_pid", Value::Int(std::process::id() as i128));
                }
                result.insert("process_info", Value::Dict(info));
            }
            "tab.close" => {
                let tab = s(&params, "tab_id");
                state.calls.push(vec!["close".into(), tab.clone()]);
                if let Some(message) = state.close_error.clone() {
                    return err(&message);
                }
                let snapshot = state.snapshot.as_dict_mut().unwrap();
                for key in ["tabs", "agents", "panes"] {
                    if let Some(Value::List(records)) = snapshot.get_mut(key) {
                        records.retain(|record| record.get("tab_id").as_str() != Some(tab.as_str()));
                    }
                }
            }
            "tab.rename" => {
                let (tab, label) = (s(&params, "tab_id"), s(&params, "label"));
                state.calls.push(vec!["rename".into(), tab.clone(), label.clone()]);
                if let Some(message) = state.rename_error.clone() {
                    return err(&message);
                }
                if let Some(Value::List(tabs)) = state.snapshot.as_dict_mut().unwrap().get_mut("tabs") {
                    for record in tabs.iter_mut() {
                        if record.get("tab_id").as_str() == Some(tab.as_str()) {
                            record.as_dict_mut().unwrap().insert("label", Value::str(label.clone()));
                        }
                    }
                }
            }
            "workspace.focus" => state.calls.push(vec!["workspace".into(), s(&params, "workspace_id")]),
            "tab.focus" => state.calls.push(vec!["tab".into(), s(&params, "tab_id")]),
            "agent.focus" => state.calls.push(vec!["agent".into(), s(&params, "target")]),
            "pane.focus" => state.calls.push(vec!["pane".into(), s(&params, "pane_id")]),
            "plugin.action.list" => {
                result.insert("actions", pyjson::loads(PLUGIN_ACTIONS).unwrap());
            }
            "plugin.list" => {
                result.insert("plugins", pyjson::loads(PLUGINS).unwrap());
            }
            "plugin.action.invoke" => {
                let action = s(&params, "action_id");
                state.calls.push(vec!["invoke".into(), s(&params, "plugin_id"), action.clone()]);
                if action == "broken" {
                    return err("plugin action not found");
                }
            }
            "popup.close" => state.calls.push(vec!["popup".into()]),
            "server.agent_manifests" => {
                result.insert("manifests", pyjson::loads(r#"[{"agent": "sh"}, {"agent": "not-on-path-agent"}]"#).unwrap());
            }
            "tab.create" | "workspace.create" => {
                state.calls.push(vec!["create".into(), method.clone(), s(&params, "cwd")]);
                result.insert("root_pane", pyjson::loads(r#"{"pane_id": "wP:p9"}"#).unwrap());
            }
            "agent.start" => {
                std::thread::sleep(state.start_delay);
                let name = s(&params, "name");
                state.calls.push(vec!["start".into(), s(&params, "kind"), s(&params, "pane_id"), name.clone()]);
                // Herdr's own name rule.
                if name.len() > 32 || !name.starts_with(|c: char| c.is_ascii_lowercase()) || name.chars().any(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')) {
                    return err("agent name must start with a lowercase letter");
                }
                if !state.start_errors.is_empty() {
                    return err(&state.start_errors.remove(0));
                }
            }
            _ => return err("unknown method"),
        }
        ok(result)
    }

    #[cfg(unix)]
    impl Fake {
        fn new(snapshot: Value) -> Fake {
            use std::io::{BufRead, BufReader, Write};
            let path = testutil::socket_path();
            let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind fake herdr");
            let state: Shared = std::sync::Arc::new(std::sync::Mutex::new(State {
                snapshot,
                calls: Vec::new(),
                fail: false,
                close_error: None,
                rename_error: None,
                ages: testutil::pane_ages(),
                age_error: false,
                start_delay: std::time::Duration::ZERO,
                start_errors: Vec::new(),
            }));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (shared, halt) = (state.clone(), stop.clone());
            let thread = std::thread::spawn(move || {
                for conn in listener.incoming() {
                    if halt.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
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
            Fake { state, path, stop, thread: Some(thread) }
        }

        fn client(&self) -> HerdrClient {
            let client = HerdrClient::new(Some(self.path.to_string_lossy().into_owned()), 4.0, false);
            assert!(client.socket_ok());
            client
        }

        fn set(&self, change: impl FnOnce(&mut State)) {
            change(&mut self.state.lock().unwrap());
        }

        fn calls(&self, kind: &str) -> Vec<Vec<String>> {
            self.state.lock().unwrap().calls.iter().filter(|c| c[0] == kind).cloned().collect()
        }

        fn all_calls(&self) -> Vec<Vec<String>> {
            self.state.lock().unwrap().calls.clone()
        }

        fn clear_calls(&self) {
            self.state.lock().unwrap().calls.clear();
        }
    }

    #[cfg(unix)]
    impl Drop for Fake {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::os::unix::net::UnixStream::connect(&self.path);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// The Python tests' `bar()` fixture, plus the fake behind it.
    #[cfg(unix)]
    struct T {
        bar: Bar,
        fake: Fake,
        _env: std::sync::MutexGuard<'static, ()>,
    }

    #[cfg(unix)]
    fn bar_with(snapshot: Value, config: Config, recents: Recents) -> T {
        let env = testutil::env_lock();
        let fake = Fake::new(snapshot);
        let mut client = fake.client();
        let pool = client.snapshot().map(|snapshot| Pool::build(&snapshot, &config));
        let mut bar = Bar::new(client, config, recents, Theme::new(None, None, None));
        bar.history = Some(Vec::new());
        bar.bootstrap(pool, Vec::new()).expect("bootstrap");
        T { bar, fake, _env: env }
    }

    #[cfg(unix)]
    fn bar() -> T {
        bar_with(testutil::snapshot(), Config::default(), Recents::new(None))
    }

    /// `bar()` with `"actions": true`, loading them the way the CLI does.
    #[cfg(unix)]
    fn action_bar() -> T {
        let env = testutil::env_lock();
        let fake = Fake::new(testutil::snapshot());
        let mut client = fake.client();
        let config = config_of(&[("actions", Value::Bool(true))]);
        let actions = load_actions(&mut client);
        let pool = client.snapshot().map(|snapshot| Pool::build(&snapshot, &config));
        let mut bar = Bar::new(client, config, Recents::new(None), Theme::new(None, None, None));
        bar.actions = actions;
        bar.history = Some(Vec::new());
        bar.bootstrap(pool, Vec::new()).expect("bootstrap");
        T { bar, fake, _env: env }
    }

    #[cfg(unix)]
    fn kinds(bar: &Bar) -> Vec<&'static str> {
        bar.rows.iter().map(|row| bar.pool[row.item].kind).collect()
    }

    #[cfg(unix)]
    fn titles(bar: &Bar) -> Vec<String> {
        bar.rows.iter().map(|row| bar.pool[row.item].title.clone()).collect()
    }

    #[cfg(unix)]
    fn row_item(bar: &Bar, index: usize) -> &Item {
        &bar.pool[bar.rows[index].item]
    }

    #[cfg(unix)]
    fn name(outcome: Option<Outcome>) -> Option<&'static str> {
        outcome.map(|o| match o {
            Outcome::Cancel => "cancel",
            Outcome::Confirm => "confirm",
        })
    }

    #[cfg(unix)]
    fn press(bar: &mut Bar, keys: &[&[u8]]) -> Option<&'static str> {
        let mut decoder = KeyDecoder::new();
        let mut outcome = None;
        for key in keys {
            let events = decoder.feed(key);
            outcome = name(bar.consume(&events)).or(outcome);
        }
        outcome
    }

    #[cfg(unix)]
    fn escape(bar: &mut Bar) -> Option<&'static str> {
        let mut decoder = KeyDecoder::new();
        decoder.feed(b"\x1b");
        let events = decoder.flush();
        name(bar.consume(&events))
    }

    #[cfg(unix)]
    fn index_of(bar: &Bar, find: impl Fn(&Item) -> bool) -> usize {
        bar.rows.iter().position(|row| find(&bar.pool[row.item])).expect("row")
    }

    #[cfg(unix)]
    fn item_index(bar: &Bar, find: impl Fn(&Item) -> bool) -> usize {
        bar.items().iter().position(find).expect("item")
    }

    #[cfg(unix)]
    const DELETE: &[u8] = b"\x1b[3~";

    // -- FilterTest -------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn empty_query_hides_duplicate_tab_panes_but_keeps_distinct_splits() {
        let t = bar();
        let titles = titles(&t.bar);
        assert!(titles.contains(&"server".to_string()) && titles.contains(&"server logs".to_string()));
        assert!(!titles.contains(&"web server".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn typing_filters_the_list() {
        let mut t = bar();
        t.bar.set_query("retry".into(), None);
        assert_eq!(titles(&t.bar)[0], "retry queue backoff");
    }

    #[cfg(unix)]
    #[test]
    fn everything_search_includes_named_panes() {
        let mut t = bar();
        t.bar.set_query("server logs".into(), None);
        assert_eq!(titles(&t.bar)[0], "server logs");
        assert_eq!(row_item(&t.bar, 0).kind, KIND_PANE);
    }

    #[cfg(unix)]
    #[test]
    fn named_agent_pane_is_hidden_only_in_empty_everything() {
        let mut snapshot = testutil::snapshot();
        if let Some(Value::List(panes)) = snapshot.as_dict_mut().unwrap().get_mut("panes") {
            let focused = panes.iter_mut().find(|p| p.get("pane_id").as_str() == Some("w1:p3")).unwrap();
            focused.as_dict_mut().unwrap().insert("label", Value::str("current editor"));
        }
        let mut t = bar_with(snapshot, Config::default(), Recents::new(None));
        let has_row = |bar: &Bar, key| bar.rows.iter().any(|row| bar.pool[row.item].key == key);
        assert!(has_row(&t.bar, "w1:p3"));
        assert!(!has_row(&t.bar, "pane:w1:p3"));
        t.bar.set_query("current editor".into(), None);
        assert!(has_row(&t.bar, "pane:w1:p3"));
        for prefix in [":p", "%"] {
            t.bar.clear_query_for_scope("all");
            t.bar.insert(prefix, false);
            assert_eq!(t.bar.scope, "pane");
            assert!(has_row(&t.bar, "pane:w1:p3"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn search_reaches_the_working_directory() {
        let mut t = bar();
        t.bar.set_query("worktrees".into(), None);
        assert!(titles(&t.bar).contains(&"library depth battery".to_string()));
    }

    #[test]
    fn search_reaches_the_agent_kind() {
        let mut t = bar();
        t.bar.set_query("gemini".into(), None);
        assert_eq!(titles(&t.bar), vec!["migrations"]);
    }

    #[cfg(unix)]
    #[test]
    fn terms_are_combined_with_and() {
        let mut t = bar();
        t.bar.set_query("cards codex".into(), None);
        assert_eq!(titles(&t.bar), vec!["cards meaningless"]);
    }

    #[cfg(unix)]
    #[test]
    fn current_row_is_never_first_at_rest() {
        let t = bar();
        let current = t.bar.current_key.clone().unwrap();
        assert_ne!(row_item(&t.bar, 0).key, current);
        assert!(t.bar.rows.iter().any(|row| t.bar.pool[row.item].key == current));
    }

    #[cfg(unix)]
    #[test]
    fn recents_float_to_the_top() {
        let mut recents = Recents::new(None);
        recents.touch("w1:p5", "library depth battery");
        let t = bar_with(testutil::snapshot(), Config::default(), recents);
        assert_eq!(titles(&t.bar)[0], "library depth battery");
    }

    #[cfg(unix)]
    #[test]
    fn current_row_sits_right_after_the_recents() {
        let mut recents = Recents::new(None);
        recents.touch("w1:p5", "");
        let t = bar_with(testutil::snapshot(), Config::default(), recents);
        assert_eq!(Some(&row_item(&t.bar, 1).key), t.bar.current_key.as_ref());
    }

    #[cfg(unix)]
    #[test]
    fn select_current_opens_on_the_row_you_are_in() {
        let mut recents = Recents::new(None);
        recents.touch("w1:p5", "");
        let config = config_of(&[("select_current", Value::Bool(true))]);
        let t = bar_with(testutil::snapshot(), config, recents);
        assert_eq!(t.bar.selected, 1);
        assert_eq!(Some(&t.bar.selected_item().key), t.bar.current_key.as_ref());
    }

    #[cfg(unix)]
    #[test]
    fn select_current_keeps_the_top_row_without_a_current_row() {
        let mut snapshot = testutil::snapshot();
        let map = snapshot.as_dict_mut().unwrap();
        map.insert("focused_pane_id", Value::str("w9:p9"));
        map.insert("focused_tab_id", Value::str("w9:t9"));
        let config = config_of(&[("select_current", Value::Bool(true))]);
        let t = bar_with(snapshot, config, Recents::new(None));
        assert!(t.bar.current_key.is_none());
        assert_eq!(t.bar.selected, 0);
    }

    // -- TreeTest ---------------------------------------------------------------

    #[cfg(unix)]
    fn tree_bar() -> T {
        bar_with(testutil::snapshot(), config_of(&[("layout", Value::str("tree"))]), Recents::new(None))
    }

    /// Each row as `(tree, kind, workspace)`.
    #[cfg(unix)]
    fn shape(bar: &Bar) -> Vec<(Tree, &'static str, String)> {
        bar.rows.iter().map(|row| (row.tree, bar.pool[row.item].kind, bar.pool[row.item].workspace_id.clone())).collect()
    }

    /// Every heading is followed by its own workspace's rows, the last one
    /// closing the group; nothing else is nested.
    #[cfg(unix)]
    fn assert_well_formed(bar: &Bar) {
        let rows = shape(bar);
        let mut open: Option<String> = None;
        for (index, (tree, kind, workspace)) in rows.iter().enumerate() {
            match tree {
                Tree::Header | Tree::Collapsed => {
                    assert_eq!(*kind, KIND_SPACE, "row {index}");
                    assert!(open.is_none(), "row {index}: heading inside a group");
                    if *tree == Tree::Header {
                        open = Some(workspace.clone());
                    }
                }
                Tree::Branch | Tree::Last => {
                    assert_eq!(open.as_ref(), Some(workspace), "row {index}");
                    assert_ne!(*kind, KIND_SPACE, "row {index}");
                    if *tree == Tree::Last {
                        open = None;
                    }
                }
                Tree::None => assert!(open.is_none(), "row {index}: flat row inside a group"),
            }
        }
        assert!(open.is_none(), "last group left open");
    }

    #[cfg(unix)]
    #[test]
    fn tree_groups_rows_under_workspaces_in_herdr_order() {
        let t = tree_bar();
        assert_well_formed(&t.bar);
        let headers: Vec<String> =
            shape(&t.bar).into_iter().filter(|(tree, _, _)| *tree == Tree::Header).map(|(_, _, w)| w).collect();
        assert_eq!(headers, vec!["w1", "w2"]);
        // Inside a group, Herdr's tab order.
        let numbers: Vec<i128> = t
            .bar
            .rows
            .iter()
            .map(|row| &t.bar.pool[row.item])
            .filter(|item| item.workspace_id == "w1" && item.kind != KIND_SPACE)
            .filter_map(|item| item.tab_number)
            .collect();
        let mut sorted = numbers.clone();
        sorted.sort();
        assert_eq!(numbers, sorted);
        assert_eq!(t.bar.tree_headers, 0);
    }

    #[cfg(unix)]
    #[test]
    fn tree_opens_on_the_row_the_list_would() {
        let recents = || {
            let mut recents = Recents::new(None);
            recents.touch("w2:p2", "");
            recents
        };
        let list = bar_with(testutil::snapshot(), Config::default(), recents());
        let expected = list.bar.selected_item().key.clone();
        drop(list);
        let t = bar_with(testutil::snapshot(), config_of(&[("layout", Value::str("tree"))]), recents());
        assert_eq!(t.bar.selected_item().key, expected);
        assert_eq!(expected, "w2:p2");
        assert_ne!(t.bar.rows[t.bar.selected].tree, Tree::Header);
    }

    #[cfg(unix)]
    #[test]
    fn tree_search_selects_the_best_match_under_its_heading() {
        let mut t = tree_bar();
        t.bar.set_query("retry".into(), None);
        assert_well_formed(&t.bar);
        assert_eq!(t.bar.selected_item().title, "retry queue backoff");
        let first = &t.bar.rows[0];
        assert_eq!(first.tree, Tree::Header);
        assert_eq!(t.bar.pool[first.item].workspace_id, "w2");
        // The heading was added for context, so it does not count as a match.
        assert_eq!(t.bar.tree_headers, 1);
        assert!(t.bar.footer(80).contains(&format!("/{} of", t.bar.rows.len() - 1)));
    }

    #[cfg(unix)]
    #[test]
    fn tree_left_collapses_only_the_selected_workspace_and_right_expands_it() {
        let mut t = tree_bar();
        let expanded = shape(&t.bar);
        assert!(matches!(t.bar.rows[t.bar.selected].tree, Tree::Branch | Tree::Last));
        let workspace = t.bar.selected_item().workspace_id.clone();
        press(&mut t.bar, &[b"\x1b[D"]);
        assert_eq!(t.bar.rows[t.bar.selected].tree, Tree::Collapsed);
        assert_eq!(t.bar.selected_item().workspace_id, workspace);
        assert_eq!(shape(&t.bar).iter().filter(|(_, _, id)| id == &workspace).count(), 1);
        assert!(joined(&t.bar.compose(100, 30)).contains("▸ "));
        t.bar.apply(&testutil::snapshot(), false);
        assert_eq!(t.bar.rows[t.bar.selected].tree, Tree::Collapsed);
        press(&mut t.bar, &[b"\x1b[C"]);
        assert_eq!(shape(&t.bar), expanded);
        assert_eq!(t.bar.selected_item().workspace_id, workspace);
    }

    #[cfg(unix)]
    #[test]
    fn tree_keeps_headings_when_filtered_to_agents() {
        let mut t = tree_bar();
        t.bar.insert("@", false);
        assert_eq!(t.bar.scope, "agent");
        assert_well_formed(&t.bar);
        let kinds: Vec<&str> = kinds(&t.bar);
        assert_eq!(kinds.iter().filter(|k| **k == KIND_SPACE).count(), 2);
        assert!(kinds.iter().all(|k| *k == KIND_SPACE || *k == KIND_AGENT));
    }

    #[cfg(unix)]
    #[test]
    fn list_layout_has_no_tree() {
        let t = bar();
        assert!(t.bar.rows.iter().all(|row| row.tree == Tree::None));
    }

    #[cfg(unix)]
    #[test]
    fn tree_rows_draw_branches_and_bare_headings() {
        let mut t = tree_bar();
        let layout = compute_layout(100, 30, false);
        let lines: Vec<String> = t.bar.list_rows(&layout).iter().map(|line| crate::textutil::strip_ansi(line)).collect();
        let header = lines.iter().find(|line| line.contains("pacebeats")).unwrap();
        assert!(!header.contains("├─") && !header.contains("space"), "{header}");
        assert!(lines.iter().any(|line| line.contains("├─ ")));
        assert_eq!(lines.iter().filter(|line| line.contains("└─ ")).count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn tree_selection_falls_back_to_the_lists_row_when_its_row_goes() {
        // w2's last tab, its pane and its agent close.
        let mut snapshot = testutil::snapshot();
        for (list, field, id) in [("tabs", "tab_id", "w2:t2"), ("panes", "pane_id", "w2:p2"), ("agents", "pane_id", "w2:p2")] {
            if let Some(Value::List(entries)) = snapshot.as_dict_mut().and_then(|s| s.get_mut(list)) {
                entries.retain(|entry| entry.get(field).as_str() != Some(id));
            }
        }
        let list = bar_with(snapshot.clone(), Config::default(), Recents::new(None));
        let expected = list.bar.selected_item().key.clone();
        drop(list);
        let mut t = tree_bar();
        t.bar.selected = t.bar.rows.iter().position(|row| t.bar.pool[row.item].key == "w2:p2").unwrap();
        t.bar.apply(&snapshot, false);
        assert_eq!(t.bar.selected_item().key, expected);
        assert_ne!(t.bar.rows[t.bar.selected].tree, Tree::Header);
    }

    #[cfg(unix)]
    #[test]
    fn tree_rows_keep_the_list_width() {
        let mut t = tree_bar();
        for width in (40..140).step_by(7) {
            let layout = compute_layout(width, 30, false);
            let widths: Vec<usize> = t.bar.list_rows(&layout).iter().take(t.bar.rows.len()).map(|line| crate::textutil::visible_width(line)).collect();
            assert!(widths.iter().all(|w| *w == widths[0]), "width {width}: {widths:?}");
            assert!(t.bar.rows.iter().any(|row| row.tree == Tree::Last));
        }
    }

    // -- ScopeTest --------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn multi_character_prefixes_commit_when_they_cannot_grow() {
        let mut t = bar();
        t.bar.history = Some(Vec::new());
        t.bar.insert(":", false);
        t.bar.insert("c", false);
        assert_eq!((t.bar.scope, t.bar.query.as_str()), ("all", ":c"));
        t.bar.insert("l", false);
        assert_eq!((t.bar.scope, t.bar.query.as_str()), ("claude", ""));
        t.bar.use_scope("all");
        for key in [":", "c", " "] {
            t.bar.insert(key, false);
        }
        assert_eq!((t.bar.scope, t.bar.query.as_str()), ("copilot", ""));
        assert!(t.bar.rows.iter().all(|row| t.bar.pool[row.item].kind == KIND_HISTORY));
        t.bar.use_scope("all");
        t.bar.insert(":h", false);
        assert_eq!(t.bar.scope, "history");
    }

    #[cfg(unix)]
    #[test]
    fn enter_commits_copilot_prefix_without_confirming_a_row() {
        let mut t = bar();
        t.bar.history = Some(Vec::new());
        assert_eq!(press(&mut t.bar, &[b":c\r"]), None);
        assert_eq!((t.bar.scope, t.bar.query.as_str()), ("copilot", ""));
    }

    #[cfg(unix)]
    #[test]
    fn custom_prefixes_can_extend_sigils_but_disabled_scopes_do_not_delay_them() {
        let mut t = bar();
        t.bar.config.prefixes.extend([("@h".into(), "history"), ("%a".into(), "action")]);
        t.bar.history = Some(Vec::new());
        assert_eq!(press(&mut t.bar, &[b"@h"]), None);
        assert_eq!(t.bar.scope, "history");
        press(&mut t.bar, &[b"%"]);
        assert_eq!((t.bar.scope, t.bar.query.as_str()), ("pane", ""));
    }

    #[cfg(unix)]
    #[test]
    fn sigil_sets_the_scope_without_entering_text() {
        let mut t = bar();
        t.bar.insert("@", false);
        assert_eq!(t.bar.scope, "agent");
        assert_eq!(t.bar.query, "");
        assert!(t.bar.rows.iter().all(|row| t.bar.pool[row.item].kind == KIND_AGENT));
    }

    #[cfg(unix)]
    #[test]
    fn shell_sigil_shows_tabs_without_agents() {
        let mut t = bar();
        t.bar.insert("$", false);
        let mut found = titles(&t.bar);
        found.sort();
        assert_eq!(found, vec!["logs", "server"]);
    }

    #[cfg(unix)]
    #[test]
    fn pane_sigil_shows_only_named_panes() {
        let mut t = bar();
        t.bar.insert("%", false);
        assert_eq!(t.bar.scope, "pane");
        assert!(t.bar.rows.iter().all(|row| t.bar.pool[row.item].kind == KIND_PANE));
        let mut found = titles(&t.bar);
        found.sort();
        assert_eq!(found, vec!["server logs", "web server"]);
    }

    #[cfg(unix)]
    #[test]
    fn needs_you_sigil_shows_blocked_and_done() {
        let mut t = bar();
        t.bar.insert("!", false);
        assert!(t.bar.rows.iter().all(|row| matches!(t.bar.pool[row.item].status.as_str(), "blocked" | "done")));
    }

    #[cfg(unix)]
    #[test]
    fn sigil_is_literal_once_a_query_exists() {
        let mut t = bar();
        t.bar.insert("a", false);
        t.bar.insert("@", false);
        assert_eq!(t.bar.query, "a@");
        assert_eq!(t.bar.scope, "all");
    }

    #[cfg(unix)]
    #[test]
    fn backspace_on_an_empty_query_clears_the_scope() {
        let mut t = bar();
        t.bar.insert("@", false);
        t.bar.backspace();
        assert_eq!(t.bar.scope, "all");
    }

    #[cfg(unix)]
    #[test]
    fn tab_cycles_scopes_both_ways() {
        let mut t = bar();
        t.bar.cycle_scope(1);
        assert_eq!(t.bar.scope, "agent");
        t.bar.cycle_scope(1);
        assert_eq!(t.bar.scope, "pane");
        t.bar.cycle_scope(1);
        assert_eq!(t.bar.scope, "tab");
        t.bar.cycle_scope(-1);
        assert_eq!(t.bar.scope, "pane");
    }

    #[cfg(unix)]
    #[test]
    fn configured_scope_is_the_filter_the_bar_opens_with() {
        let config = config_of(&[("scope", Value::str("agent"))]);
        let t = bar_with(testutil::snapshot(), config, Recents::new(None));
        assert_eq!(t.bar.scope, "agent");
        assert!(!t.bar.rows.is_empty());
        assert!(t.bar.rows.iter().all(|row| t.bar.pool[row.item].kind == KIND_AGENT));
    }

    #[cfg(unix)]
    #[test]
    fn backspace_clears_a_configured_scope_and_ctrl_u_restores_it() {
        let config = config_of(&[("scope", Value::str("agent"))]);
        let mut t = bar_with(testutil::snapshot(), config, Recents::new(None));
        press(&mut t.bar, &[b"\x7f"]);
        assert_eq!(t.bar.scope, "all");
        press(&mut t.bar, &[b"retry"]);
        press(&mut t.bar, &[b"\x15"]);
        assert_eq!(t.bar.query, "");
        assert_eq!(t.bar.scope, "agent");
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_u_clears_a_typed_scope_back_to_all() {
        let mut t = bar();
        press(&mut t.bar, &[b"@retry"]);
        press(&mut t.bar, &[b"\x15"]);
        assert_eq!(t.bar.scope, "all");
    }

    // -- KeyTest ----------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn launcher_folders_start_with_the_cwds_of_open_panes_on_an_empty_query() {
        let dir = testutil::TempDir::new();
        let folder = dir.path().join("Meta Project");
        std::fs::create_dir(&folder).unwrap();
        let folder = folder.to_str().unwrap();
        let snapshot = pyjson::loads(&format!(
            r#"{{"workspaces": [{{"workspace_id": "w1", "label": "Tools"}}],
                "tabs": [{{"tab_id": "t1", "workspace_id": "w1", "label": "Fix"}}],
                "panes": [{{"pane_id": "p1", "tab_id": "t1", "label": "shell", "cwd": "{folder}"}},
                          {{"pane_id": "p2", "tab_id": "t1", "label": "gone", "cwd": "/no/such/dir"}}]}}"#
        )).unwrap();
        for prefix in [&[b"+".as_slice()][..], &[b":".as_slice(), b"d"][..]] {
            let mut t = bar_with(snapshot.clone(), Config::default(), Recents::new(None));
            press(&mut t.bar, prefix);
            let launch = t.bar.launch.as_ref().unwrap();
            assert!(launch.text.is_empty());
            assert_eq!(launch.choices.first().map(String::as_str), Some(folder));
            assert!(!launch.choices.iter().any(|c| c == "/no/such/dir"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn both_default_launcher_prefixes_start_an_agent_in_a_folder() {
        let dir = testutil::TempDir::new();
        let folder = dir.path().join("Arun Project");
        std::fs::create_dir(&folder).unwrap();
        let folder = folder.to_str().unwrap();
        for prefix in [&[b"+".as_slice()][..], &[b":".as_slice(), b"d"][..]] {
            let mut t = bar();
            press(&mut t.bar, prefix);
            assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Folder);
            assert_eq!(escape(&mut t.bar), None);
            assert!(t.bar.launch.is_none() && t.bar.query.is_empty());
            press(&mut t.bar, prefix);
            press(&mut t.bar, &[folder.as_bytes(), b"\r"]);
            // Only agents whose executable is on PATH are offered.
            let launch = t.bar.launch.as_ref().unwrap();
            assert_eq!(launch.stage, launch::Stage::Agent);
            assert_eq!(launch.choices, ["sh"]);
            assert_eq!(press(&mut t.bar, &[b"\r"]), None);
            assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Place);
            assert!(t.fake.calls("create").is_empty());
            assert_eq!(press(&mut t.bar, &[b"\r"]), Some("cancel"));
            assert_eq!(t.fake.calls("create"), [call(&["create", "tab.create", folder])]);
            assert_eq!(t.fake.calls("start"), [call(&["start", "sh", "wP:p9", "launch-wp-p9"])]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn launch_can_skip_either_or_both_choices_and_ctrl_enter_restores_them() {
        let dir = testutil::TempDir::new();
        let folder = dir.path().to_str().unwrap();
        let mut t = bar();
        t.bar.config.launch_agent = "sh".into();
        assert_eq!(press(&mut t.bar, &[b"+", folder.as_bytes(), b"\r"]), None);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Place);
        assert!(t.fake.calls("create").is_empty());
        escape(&mut t.bar);
        escape(&mut t.bar);
        escape(&mut t.bar);

        t.bar.config.launch_agent = "ask".into();
        t.bar.config.launch_place = Some("workspace");
        assert_eq!(press(&mut t.bar, &[b":d", folder.as_bytes(), b"\r"]), None);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Agent);
        assert_eq!(press(&mut t.bar, &[b"\r"]), Some("cancel"));
        assert_eq!(t.fake.calls("create"), [call(&["create", "workspace.create", folder])]);

        let config = config_of(&[("launch_agent", Value::str("sh")), ("launch_place", Value::str("workspace"))]);
        drop(t);
        let mut t = bar_with(testutil::snapshot(), config, Recents::new(None));
        assert_eq!(press(&mut t.bar, &[b"+", folder.as_bytes(), b"\x14"]), None);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Folder);
        assert_eq!(press(&mut t.bar, &[b"\x1b[13;5u", b"\r"]), None);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Place);
        assert!(t.fake.calls("create").is_empty());
        for _ in 0..3 {
            escape(&mut t.bar);
        }
        assert_eq!(press(&mut t.bar, &[b":d", folder.as_bytes(), b"\r"]), Some("cancel"));
        assert_eq!(t.fake.calls("create"), [call(&["create", "workspace.create", folder])]);
        assert_eq!(t.fake.calls("start"), [call(&["start", "sh", "wP:p9", "launch-wp-p9"])]);
    }

    #[cfg(unix)]
    #[test]
    fn launch_last_uses_the_remembered_agent_or_asks_when_missing() {
        let dir = testutil::TempDir::new();
        let folder = dir.path().to_str().unwrap();
        let config = config_of(&[("launch_agent", Value::str("last"))]);
        let mut t = bar_with(testutil::snapshot(), config, Recents::new(Some(dir.path().join("recent.json"))));
        press(&mut t.bar, &[b"+", folder.as_bytes(), b"\r"]);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Agent);
        for _ in 0..2 {
            escape(&mut t.bar);
        }
        std::fs::write(dir.path().join("launch.json"), r#"{"agent":"sh","place":"workspace"}"#).unwrap();
        press(&mut t.bar, &[b"+", folder.as_bytes(), b"\r"]);
        let launch = t.bar.launch.as_ref().unwrap();
        assert_eq!(launch.stage, launch::Stage::Place);
        assert_eq!(launch.choices[launch.selected], "workspace");
        assert_eq!(escape(&mut t.bar), None);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Folder);
        press(&mut t.bar, &[folder.as_bytes(), b"\r"]);
        assert_eq!(press(&mut t.bar, &[b"\r"]), Some("cancel"));
        assert_eq!(t.fake.calls("start"), [call(&["start", "sh", "wP:p9", "launch-wp-p9"])]);
    }

    #[cfg(unix)]
    #[test]
    fn launch_folder_rules_use_the_longest_matching_directory_not_a_string_prefix() {
        let dir = testutil::TempDir::new();
        for folder in ["work/app", "work/application"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let mut t = bar();
        let mut env = testutil::EnvVars::new();
        env.set("HOME", dir.path());
        let rules = pyjson::loads(r#"{"~/work":"not-on-path-agent","~/work/app":"sh"}"#).unwrap();
        t.bar.config = config_of(&[("launch_agent_by_folder", rules), ("launch_agent", Value::str("not-on-path-agent"))]);
        for (folder, stage) in [("~/work/application", launch::Stage::Agent), ("~/work/app", launch::Stage::Place)] {
            assert_eq!(press(&mut t.bar, &[b"+", folder.as_bytes(), b"\r"]), None);
            assert_eq!(t.bar.launch.as_ref().unwrap().stage, stage);
            if stage == launch::Stage::Agent {
                assert!(t.bar.status.as_deref().is_some_and(|s| s.contains("not available")));
                escape(&mut t.bar);
                escape(&mut t.bar);
            }
        }
        assert!(t.fake.calls("create").is_empty());
        assert_eq!(press(&mut t.bar, &[b"\r"]), Some("cancel"));
        assert_eq!(t.fake.calls("start"), [call(&["start", "sh", "wP:p9", "launch-wp-p9"])]);
    }

    #[cfg(unix)]
    #[test]
    fn launcher_prefixes_can_be_remapped_removed_and_selected_from_help() {
        let prefixes = pyjson::loads(r#"{"+":"pane",":d":null,"n":"launch","new":"tab"}"#).unwrap();
        let config = config_of(&[("prefix_defaults", Value::Bool(false)), ("prefixes", prefixes)]);
        let mut t = bar_with(testutil::snapshot(), config, Recents::new(None));
        press(&mut t.bar, &[b"+", b":d"]);
        assert_eq!(t.bar.scope, "pane");
        assert_eq!(t.bar.query, ":d");
        assert!(t.bar.launch.is_none());
        press(&mut t.bar, &[b"\x15", b"n", b"\r"]);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Folder);
        assert!(t.bar.query.is_empty());
        assert_eq!(escape(&mut t.bar), None);
        press(&mut t.bar, &[b"?"]);
        assert!(joined(&t.bar.compose(100, 20)).contains("n    new"));
        press(&mut t.bar, &[b"\x1b[B", b"\r"]);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Folder);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_prefix_asks_herdr_for_the_focused_panes_worktrees() {
        let prefixes = pyjson::loads(r#"{":w":null,"gw":"worktree"}"#).unwrap();
        let mut t = bar_with(testutil::snapshot(), config_of(&[("prefixes", prefixes)]), Recents::new(None));
        press(&mut t.bar, &[b"?"]);
        assert!(joined(&t.bar.compose(100, 30)).contains("gw   worktrees"));
        escape(&mut t.bar);
        // The fake has no worktrees: Herdr's error is shown and the bar stays.
        press(&mut t.bar, &[b"gw"]);
        assert!(t.bar.worktree.is_none() && t.bar.query.is_empty());
        assert!(t.bar.status.as_deref().unwrap_or("").contains("unknown method"));
    }

    #[cfg(unix)]
    #[test]
    fn launch_waits_for_agent_readiness_past_the_normal_socket_timeout() {
        let mut t = bar();
        let dir = testutil::TempDir::new();
        let folder = dir.path().to_str().unwrap();
        press(&mut t.bar, &[b"+", folder.as_bytes(), b"\r", b"\r"]);
        t.bar.client.timeout = 0.3;
        t.fake.set(|s| s.start_delay = std::time::Duration::from_millis(450));
        assert_eq!(press(&mut t.bar, &[b"\r"]), Some("cancel"));
        assert_eq!(t.fake.calls("start").len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn launch_retries_a_busy_shell_and_a_taken_name_then_focuses_the_agent() {
        let mut t = bar();
        let dir = testutil::TempDir::new();
        let folder = dir.path().to_str().unwrap();
        t.fake.set(|s| s.start_errors = vec!["agent target pane wP:p9 is not an available shell".into(), "agent name launch-wp-p9 is already used".into()]);
        assert_eq!(press(&mut t.bar, &[b"+", folder.as_bytes(), b"\r", b"\r", b"\r"]), Some("cancel"));
        let names: Vec<String> = t.fake.calls("start").into_iter().map(|c| c[3].clone()).collect();
        assert_eq!(names, ["launch-wp-p9", "launch-wp-p9", "launch-wp-p9-1"]);
        assert_eq!(t.fake.calls("pane"), [call(&["pane", "wP:p9"])]);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_launch_flashes_stays_open_and_retries_in_the_same_shell() {
        let mut t = bar();
        let dir = testutil::TempDir::new();
        let folder = dir.path().to_str().unwrap();
        t.fake.set(|s| s.start_errors = vec!["boom".into()]);
        assert_eq!(press(&mut t.bar, &[b"+", folder.as_bytes(), b"\r", b"\r", b"\r"]), None);
        assert!(t.bar.status.as_deref().is_some_and(|s| s.contains("sh did not start: boom")));
        assert!(t.fake.calls("pane").is_empty());
        assert_eq!(press(&mut t.bar, &[b"\r"]), Some("cancel"));
        assert_eq!(t.fake.calls("create").len(), 1);
        assert_eq!(t.fake.calls("start").len(), 2);
        assert_eq!(t.fake.calls("pane"), [call(&["pane", "wP:p9"])]);
    }

    #[cfg(unix)]
    #[test]
    fn history_folder_editor_preserves_paths_and_confirms_before_other_keys() {
        let mut t = bar();
        let dir = testutil::TempDir::new();
        let folder = dir.path().join("Arun  Project ");
        std::fs::create_dir(&folder).unwrap();
        let mut chat = item_with(&["Fix login", dir.path().to_str().unwrap()]);
        chat.kind = KIND_HISTORY;
        chat.agent = Some("claude".into());
        chat.key = "history:claude:abc".into();
        t.bar.pool.push(chat);
        t.bar.history = Some(Vec::new());
        t.bar.use_scope("history");
        assert_eq!(press(&mut t.bar, &[b"+", b"\x06"]), None);
        assert!(t.bar.launch.is_some() && !t.bar.folder_mode());
        assert_eq!(escape(&mut t.bar), None);
        assert_eq!(press(&mut t.bar, &[b"\x06", b"\x15", b"\x1b[200~Arun  Project \x1b[201~", b"\r+"]), None);
        assert!(t.bar.launch.as_ref().is_some_and(|l| l.stage == launch::Stage::Place));
        let frame = t.bar.compose(104, 20);
        assert!(joined(&frame).contains("new ❯"));
        assert_eq!(escape(&mut t.bar), None);
        assert!(t.bar.launch.is_none() && t.bar.folder_mode());
        assert_eq!(t.bar.rename_text, "Arun  Project ");
        assert_eq!(escape(&mut t.bar), None);
        assert!(!t.bar.folder_mode());
    }

    #[cfg(unix)]
    #[test]
    fn resume_skips_the_configured_place_unless_the_ask_key_is_pressed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = testutil::TempDir::new();
        let folder = dir.path().to_str().unwrap();
        let bin = dir.path().join("fake-herdr");
        std::fs::write(&bin, r#"#!/bin/sh
case "$1:$2" in
    workspace:create) printf '%s\n' "$4" > "$0.cwd"; echo '{"result":{"root_pane":{"pane_id":"p9"}}}' ;;
    pane:run) test "$3" = p9 && test "$4" = 'claude --resume abc' ;;
    *) exit 1 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut t = bar();
        t.bar.client.bin_path = bin.to_str().unwrap().into();
        let mut chat = item_with(&["Fix login", folder]);
        chat.kind = KIND_HISTORY;
        chat.agent = Some("claude".into());
        chat.key = "history:claude:abc".into();
        t.bar.pool.push(chat);
        t.bar.use_scope("history");
        press(&mut t.bar, &[b"\r"]);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Place);
        escape(&mut t.bar);

        t.bar.config.launch_place = Some("workspace");
        assert_eq!(press(&mut t.bar, &[b"\x1b[27;5;13~"]), None);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Place);
        escape(&mut t.bar);
        t.bar.config.ask_key = config_of(&[("ask_key", Value::str("ctrl+n"))]).ask_key;
        assert_eq!(press(&mut t.bar, &[b"\x0e"]), None);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Place);
        escape(&mut t.bar);
        press(&mut t.bar, &[b"\x06"]);
        assert!(crate::textutil::strip_ansi(&t.bar.footer(80)).contains("ctrl+n ask"));
        assert_eq!(press(&mut t.bar, &[b"\x0e"]), None);
        assert_eq!(t.bar.launch.as_ref().unwrap().stage, launch::Stage::Place);
        escape(&mut t.bar);
        assert!(!dir.path().join("fake-herdr.cwd").exists());
        escape(&mut t.bar);
        assert_eq!(press(&mut t.bar, &[b"\r"]), Some("cancel"));
        assert_eq!(std::fs::read_to_string(dir.path().join("fake-herdr.cwd")).unwrap(), format!("{folder}\n"));
    }
    #[cfg(unix)]
    #[test]
    fn arrows_move_the_selection() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x1b[B"]);
        assert_eq!(t.bar.selected, 1);
        press(&mut t.bar, &[b"\x1b[A"]);
        assert_eq!(t.bar.selected, 0);
    }

    #[cfg(unix)]
    #[test]
    fn focus_badge_cursor_and_selection_follow_search_and_list_keys() {
        let mut t = bar();
        let colors = pyjson::loads(r##"{"accent":"#ff00ff","muted":"#008080"}"##).unwrap();
        t.bar.theme = Theme::new(colors.as_dict(), Some(&Value::str("#123456")), None);
        let accent = "\x1b[38;2;255;0;255m";
        let muted = "\x1b[38;2;0;128;128m";
        let bg = "\x1b[48;2;18;52;86m";
        for (input, mode, role) in [(b"".as_slice(), "[SEARCH]", accent), (b"\x1b[B", "[LIST]", muted), (b"/", "[SEARCH]", accent)] {
            press(&mut t.bar, &[input]);
            let rows = t.bar.compose(100, 20);
            let list = mode == "[LIST]";
            assert!(rows[0].contains(&format!("{role}{}", render::PROMPT)));
            assert_eq!(rows[0].contains("\x1b[7m"), !list);
            assert_eq!(rows[1].contains(accent), !list);
            let marked = &rows[t.bar.list_top as usize + t.bar.selected - t.bar.offset];
            assert!(marked.contains(&format!("{}{}", if list { accent } else { muted }, render::SELECTED_BAR)));
            assert_eq!(marked.contains(bg), list);
            let footer = rows.last().unwrap();
            assert!(footer.contains(&format!("{accent}{mode}")));
            let plain = crate::textutil::strip_ansi(footer);
            assert!(plain.trim_start().starts_with(mode));
            assert!(plain.contains(if list { "/ search" } else { "↓ list" }));
        }
        assert!(t.bar.query.is_empty());
        assert_eq!(t.bar.selected, 1);
    }

    #[cfg(unix)]
    #[test]
    fn selection_wraps() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x1b[A"]);
        assert_eq!(t.bar.selected, t.bar.rows.len() - 1);
    }

    #[cfg(unix)]
    #[test]
    fn emacs_movement_keys() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x0e\x0e"]);
        assert_eq!(t.bar.selected, 2);
        press(&mut t.bar, &[b"\x10"]);
        assert_eq!(t.bar.selected, 1);
    }

    #[cfg(unix)]
    #[test]
    fn vim_movement_keys() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x0a\x0a"]);
        assert_eq!(t.bar.selected, 2);
        press(&mut t.bar, &[b"\x0b"]);
        assert_eq!(t.bar.selected, 1);
    }

    #[cfg(unix)]
    #[test]
    fn typing_and_editing() {
        let mut t = bar();
        press(&mut t.bar, &[b"retry"]);
        assert_eq!(t.bar.query, "retry");
        press(&mut t.bar, &[b"\x7f"]);
        assert_eq!(t.bar.query, "retr");
        press(&mut t.bar, &[b"\x15"]);
        assert_eq!(t.bar.query, "");
    }

    #[cfg(unix)]
    #[test]
    fn delete_word() {
        let mut t = bar();
        press(&mut t.bar, &[b"week gen"]);
        press(&mut t.bar, &[b"\x17"]);
        assert_eq!(t.bar.query, "week ");
    }

    #[cfg(unix)]
    #[test]
    fn cursor_editing_inserts_in_place() {
        let mut t = bar();
        press(&mut t.bar, &[b"week"]);
        press(&mut t.bar, &[b"\x1b[D\x1b[D"]);
        press(&mut t.bar, &[b"X"]);
        assert_eq!(t.bar.query, "weXek");
    }

    #[cfg(unix)]
    #[test]
    fn list_navigation_wraps_jumps_and_pages_without_stealing_query_editing() {
        let mut t = bar();
        t.bar.compose(80, 10);
        let last = t.bar.rows.len() - 1;
        let half_page = t.bar.list_height as usize / 2;
        press(&mut t.bar, &[b"k"]);
        assert_eq!(t.bar.selected, last);
        press(&mut t.bar, &[b"j"]);
        assert_eq!(t.bar.selected, 0);
        for (end, home) in [(b"G".as_slice(), b"g".as_slice()), (b"\x1b[F", b"\x1b[H")] {
            press(&mut t.bar, &[end]);
            assert_eq!(t.bar.selected, last);
            press(&mut t.bar, &[home]);
            assert_eq!(t.bar.selected, 0);
        }
        for (down, up) in [(b"\x1b[6~".as_slice(), b"\x1b[5~".as_slice()), (b"\x04", b"\x15")] {
            press(&mut t.bar, &[down]);
            assert_eq!(t.bar.selected, half_page);
            press(&mut t.bar, &[up]);
            assert_eq!(t.bar.selected, 0);
        }
        press(&mut t.bar, &[b"agjkG", b"\x1b[H"]);
        assert_eq!((&*t.bar.query, t.bar.cursor), ("agjkG", 0));
    }

    #[cfg(unix)]
    #[test]
    fn alt_digit_confirms_only_a_visible_row_from_the_scrolled_viewport() {
        let mut t = bar();
        press(&mut t.bar, &[b"G"]);
        t.bar.compose(80, 10);
        assert!(t.bar.offset > 0 && t.bar.list_height < 9);
        assert_eq!(press(&mut t.bar, &[b"\x1b9"]), None);
        assert_eq!(press(&mut t.bar, &[b"\x1b[50;3u"]), Some("confirm"));
        assert_eq!(t.bar.selected, t.bar.offset + 1);
    }

    #[cfg(unix)]
    #[test]
    fn escape_hides_preview_then_clears_query_and_scope_before_quitting() {
        let mut t = bar();
        assert_eq!(press(&mut t.bar, &[b"\r"]), Some("confirm"));
        press(&mut t.bar, &[b"@retry"]);
        t.bar.compose(120, 22);
        assert!(t.bar.preview_showing);
        assert_eq!(escape(&mut t.bar), None);
        assert!(!t.bar.preview_showing && !t.bar.preview_enabled);
        assert_eq!((&*t.bar.query, t.bar.scope), ("retry", "agent"));
        assert_eq!(escape(&mut t.bar), None);
        assert_eq!((&*t.bar.query, t.bar.scope), ("", "agent"));
        assert_eq!(escape(&mut t.bar), None);
        assert_eq!(t.bar.scope, "all");
        assert_eq!(escape(&mut t.bar), Some("cancel"));
    }

    #[cfg(unix)]
    #[test]
    fn open_shortcut_quits_even_inside_prompts() {
        let mut t = bar();
        press(&mut t.bar, &[b"?"]);
        assert_eq!(escape(&mut t.bar), None);
        assert!(t.bar.prefix_help.is_none());
        press(&mut t.bar, &[b"?"]);
        assert_eq!(press(&mut t.bar, &[b"\x1b[107;7u"]), Some("cancel"));
        assert!(t.bar.prefix_help.is_some());
        escape(&mut t.bar);
        press(&mut t.bar, &[b"+"]);
        assert!(t.bar.launch.is_some());
        assert_eq!(press(&mut t.bar, &[b"\x1b[107;9u"]), Some("cancel"));
    }

    #[cfg(unix)]
    #[test]
    fn paste_becomes_query_text() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x1b[200~retry queue\x1b[201~"]);
        assert_eq!(t.bar.query, "retry queue");
    }

    #[cfg(unix)]
    #[test]
    fn enter_does_nothing_when_the_list_is_empty() {
        let mut t = bar();
        t.bar.set_query("zzzqqq".into(), None);
        assert_eq!(press(&mut t.bar, &[b"\r"]), None);
    }

    #[cfg(unix)]
    #[test]
    fn preview_toggle() {
        let mut t = bar();
        let before = t.bar.preview_enabled;
        press(&mut t.bar, &[b"\x0f"]);
        assert_ne!(before, t.bar.preview_enabled);
    }

    #[cfg(unix)]
    #[test]
    fn preview_false_is_a_starting_point_not_a_lock() {
        let mut t = bar_with(testutil::snapshot(), config_of(&[("preview", Value::Bool(false))]), Recents::new(None));
        assert!(!t.bar.preview_enabled);
        press(&mut t.bar, &[b"\x0f"]);
        assert!(t.bar.preview_enabled);
    }

    // -- MouseTest --------------------------------------------------------------

    #[cfg(unix)]
    fn mouse_bar() -> T {
        let mut t = bar();
        t.bar.list_top = 2;
        t.bar.list_height = 8;
        t
    }

    #[cfg(unix)]
    #[test]
    fn wheel_scrolls_the_selection() {
        let mut t = mouse_bar();
        t.bar.handle_mouse(MouseKind::WheelDown, 5);
        assert_eq!(t.bar.selected, 3);
    }

    #[cfg(unix)]
    #[test]
    fn wheel_scrolls_the_prefix_help_and_stays_in_bounds() {
        let mut t = mouse_bar();
        t.bar.insert("?", false);
        let wheel = |kind| Event::Mouse { kind, x: 5, y: 5 };
        t.bar.consume(&[wheel(MouseKind::WheelDown)]);
        assert_eq!(t.bar.prefix_help, Some(3));
        t.bar.consume(&[wheel(MouseKind::WheelUp), wheel(MouseKind::WheelUp)]);
        assert_eq!(t.bar.prefix_help, Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn click_selects_then_confirms() {
        let mut t = mouse_bar();
        assert_eq!(name(t.bar.handle_mouse(MouseKind::Press, 5)), None);
        assert_eq!(t.bar.selected, 2);
        assert_eq!(name(t.bar.handle_mouse(MouseKind::Press, 5)), Some("confirm"));
    }

    #[cfg(unix)]
    #[test]
    fn clicks_outside_the_list_are_ignored() {
        let mut t = mouse_bar();
        assert_eq!(name(t.bar.handle_mouse(MouseKind::Press, 1)), None);
        assert_eq!(t.bar.selected, 0);
    }

    // -- plugin actions ---------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn actions_stay_out_unless_asked_for() {
        let t = bar();
        assert!(t.bar.action_items().is_empty());
        assert!(!kinds(&t.bar).contains(&KIND_ACTION));
    }

    #[cfg(unix)]
    #[test]
    fn action_rows_skip_disabled_plugins_and_the_bar_itself() {
        let t = action_bar();
        let keys: Vec<&str> = t.bar.action_items().iter().map(|item| item.key.as_str()).collect();
        assert_eq!(keys, vec!["action:herdr-servers.open", "action:herdr-servers.broken", "action:herdr-servers.week"]);
    }

    #[cfg(unix)]
    #[test]
    fn everything_hides_actions_and_history_until_search_by_default() {
        let mut t = action_bar();
        let home = testutil::TempDir::new();
        let mut env = testutil::EnvVars::new();
        env.set("HOME", home.path()).set("CODEX_HOME", home.path());
        let id = "49931668-e61b-4adc-8039-88b6d84db7fa";
        let dir = home.path().join(".copilot/session-state").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace.yaml"), format!("id: {id}\ncwd: /work/arun\nname: Arun history\n")).unwrap();
        std::fs::write(dir.join("events.jsonl"), "{}\n").unwrap();
        t.bar.history = None;
        let sessions = t.bar.rows.len();
        assert!(kinds(&t.bar).iter().all(|kind| !matches!(*kind, KIND_ACTION | KIND_HISTORY)));
        assert!(t.bar.history.is_none());
        t.bar.insert("open servers", false);
        assert_eq!(t.bar.selected_item().kind, KIND_ACTION);
        t.bar.set_query("Arun history".into(), None);
        assert_eq!(kinds(&t.bar), [KIND_HISTORY]);
        t.bar.handle_key("ctrl+u");
        assert_eq!(t.bar.rows.len(), sessions);
        assert!(kinds(&t.bar).iter().all(|kind| !matches!(*kind, KIND_ACTION | KIND_HISTORY)));
        let footer = crate::textutil::strip_ansi(&t.bar.footer(120));
        assert_eq!(footer.split_whitespace().last(), Some(format!("1/{sessions}").as_str()));
        t.bar.insert(":h", false);
        assert_eq!(kinds(&t.bar), [KIND_HISTORY]);
    }

    #[cfg(unix)]
    #[test]
    fn history_loaded_from_cached_startup_picks_up_live_open_context_on_refresh() {
        let mut t = action_bar();
        let home = testutil::TempDir::new();
        let mut env = testutil::EnvVars::new();
        env.set("HOME", home.path()).set("CODEX_HOME", home.path());
        let id = "49931668-e61b-4adc-8039-88b6d84db7fa";
        let dir = home.path().join(".copilot/session-state").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("workspace.yaml"), format!("id: {id}\ncwd: /work/arun\nname: Live chat\n")).unwrap();
        std::fs::write(dir.join("events.jsonl"), "{}\n").unwrap();
        t.bar.history = None;
        t.bar.snapshot_answer.clear();
        t.bar.use_scope("history");
        assert!(t.bar.selected_item().pane_id.is_none());
        let live = pyjson::loads(&format!(
            r#"{{"result":{{"snapshot":{{"focused_pane_id":"w1:p1","focused_workspace_id":"w1",
                "panes":[{{"pane_id":"w1:p1","cwd":"/work/arun"}}],
                "workspaces":[{{"workspace_id":"w1","worktree":{{"checkout_path":"/work"}}}}],
                "tabs":[{{"tab_id":"w1:t2","workspace_id":"w1","label":"chat","tab_number":1}}],
                "agents":[{{"agent_session":{{"agent":"copilot","kind":"id","value":"{id}"}},"pane_id":"w1:p2","tab_id":"w1:t2","workspace_id":"w1","agent_status":"idle"}}]}}}}}}"#
        ))
        .unwrap();
        let answer = pyjson::dumps(&live, false).into_bytes();
        let pool = Pool::build(live.get("result").get("snapshot"), &t.bar.config);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((Ok(pool), answer)).unwrap();
        t.bar.set_initial_refresh(rx);
        t.bar.pump_initial_refresh();
        assert_eq!(t.bar.selected_item().key, format!("history:copilot:{id}"));
        assert_eq!(t.bar.selected_item().pane_id.as_deref(), Some("w1:p2"));
    }

    #[cfg(unix)]
    #[test]
    fn list_keys_sort_chats_and_only_after_moving_into_the_list() {
        let mut t = bar();
        for (title, secs) in [("Beta", 200), ("Alpha", 100)] {
            let mut chat = item_with(&[title]);
            chat.kind = KIND_HISTORY;
            chat.agent = Some("claude".into());
            chat.key = format!("history:claude:{title}");
            chat.last_used = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
            t.bar.pool.push(chat);
        }
        t.bar.history = Some(Vec::new());
        t.bar.use_scope("history");
        assert_eq!(titles(&t.bar), ["Beta", "Alpha"]);
        // Typing searches: an `s` before any arrow key is text, not a sort key.
        press(&mut t.bar, &[b"s"]);
        assert_eq!(t.bar.query, "s");
        press(&mut t.bar, &[b"\x7f", b"\x1b[B", b"n"]);
        assert_eq!(titles(&t.bar), ["Alpha", "Beta"]);
        assert!(t.bar.query.is_empty() && t.bar.history_by_name);
        assert!(joined(&t.bar.compose(104, 20)).contains("name ↑"));
        press(&mut t.bar, &[b"n"]);
        assert_eq!(titles(&t.bar), ["Beta", "Alpha"]);
        assert!(joined(&t.bar.compose(104, 20)).contains("name ↓"));
        press(&mut t.bar, &[b"s"]);
        assert!(!t.bar.history_by_name && !t.bar.history_reversed);
        assert_eq!(titles(&t.bar), ["Beta", "Alpha"]);
        assert!(joined(&t.bar.compose(104, 20)).contains("date ↓"));
        press(&mut t.bar, &[b"d"]);
        assert_eq!(titles(&t.bar), ["Alpha", "Beta"]);
        assert!(joined(&t.bar.compose(104, 20)).contains("date ↑"));
        // On a search, a sort key overrides relevance ("a" matches both; "Alpha" scores higher for "alp").
        press(&mut t.bar, &[b"/", b"a"]);
        press(&mut t.bar, &[b"\x1b[B", b"d"]);
        assert_eq!(titles(&t.bar), ["Beta", "Alpha"]);
        press(&mut t.bar, &[b"d"]);
        assert_eq!(titles(&t.bar), ["Alpha", "Beta"]);
        press(&mut t.bar, &[b"/", b"\x7f", b"g"]);
        assert_eq!(t.bar.query, "g");
        t.bar.set_query("in:nowhere".into(), None);
        assert!(titles(&t.bar).is_empty());
        assert!(joined(&t.bar.compose(104, 20)).contains("since:"));
    }

    #[cfg(unix)]
    #[test]
    fn sort_chord_works_from_search_in_everything_and_leaves_other_rows_put() {
        let mut t = bar();
        for (title, secs) in [("Conn Beta", 100), ("Conn Alpha", 200)] {
            let mut chat = item_with(&[title]);
            chat.kind = KIND_HISTORY;
            chat.agent = Some("claude".into());
            chat.key = format!("history:claude:{title}");
            chat.last_used = Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
            t.bar.pool.push(chat);
        }
        t.bar.history = Some(Vec::new());
        press(&mut t.bar, &[b"C", b"o", b"n", b"n"]);
        let before = titles(&t.bar);
        let slots: Vec<usize> = t.bar.rows.iter().enumerate().filter(|(_, r)| t.bar.pool[r.item].kind == KIND_HISTORY).map(|(i, _)| i).collect();
        assert_eq!(slots.len(), 2, "{before:?}");
        // alt+s from search: query and focus stay, chats go to name order.
        press(&mut t.bar, &[b"\x1bs"]);
        assert_eq!(t.bar.query, "Conn");
        assert!(!t.bar.list_focus);
        let by_name = titles(&t.bar);
        let chat_titles: Vec<&String> = slots.iter().map(|&i| &by_name[i]).collect();
        assert_eq!(chat_titles, ["Conn Alpha", "Conn Beta"]);
        for (i, title) in before.iter().enumerate() {
            if !slots.contains(&i) {
                assert_eq!(&by_name[i], title, "non-chat row moved");
            }
        }
        // alt+d flips direction.
        press(&mut t.bar, &[b"\x1bd"]);
        let flipped = titles(&t.bar);
        assert_eq!(slots.iter().map(|&i| flipped[i].clone()).collect::<Vec<_>>(), ["Conn Beta", "Conn Alpha"]);
        // Plain s in search is text; typing resets the override.
        press(&mut t.bar, &[b"s"]);
        assert_eq!(t.bar.query, "Conns");
    }

    #[cfg(unix)]
    #[test]
    fn empty_hide_list_restores_actions_and_history_in_everything() {
        let mut t = action_bar();
        let config = config_of(&[("hide_by_default", Value::List(Vec::new()))]);
        t.bar.config.hide_by_default = config.hide_by_default;
        let mut chat = item_with(&["Arun history"]);
        chat.kind = KIND_HISTORY;
        t.bar.pool.push(chat);
        t.bar.rebuild(None);
        assert!(kinds(&t.bar).contains(&KIND_ACTION));
        assert!(kinds(&t.bar).contains(&KIND_HISTORY));
    }

    #[cfg(unix)]
    #[test]
    fn custom_hides_leave_workspaces_and_dedicated_filters_available() {
        let config = config_of(&[
            ("hide_by_default", pyjson::loads(r#"["pane", "agent", "tab"]"#).unwrap()),
            ("workspaces", Value::Bool(true)),
        ]);
        let mut t = bar_with(testutil::snapshot(), config, Recents::new(None));
        assert!(!t.bar.rows.is_empty());
        assert!(kinds(&t.bar).iter().all(|kind| *kind == KIND_SPACE));
        t.bar.insert("server logs", false);
        assert_eq!(t.bar.selected_item().kind, KIND_PANE);
        t.bar.handle_key("ctrl+u");
        t.bar.insert("@", false);
        assert!(!t.bar.rows.is_empty());
        assert!(kinds(&t.bar).iter().all(|kind| *kind == KIND_AGENT));
    }

    #[cfg(unix)]
    #[test]
    fn actions_survive_a_refresh() {
        let mut t = action_bar();
        t.fake.set(|s| {
            if let Some(Value::List(agents)) = s.snapshot.as_dict_mut().unwrap().get_mut("agents") {
                agents.truncate(1);
            }
        });
        t.bar.refresh(false);
        assert_eq!(t.bar.action_items().len(), 3);
        assert_eq!(t.bar.pane_items().len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn search_finds_actions_by_title_description_and_id() {
        let mut t = action_bar();
        t.bar.set_query("open servers".into(), None);
        assert_eq!(titles(&t.bar)[0], "Open servers");
        t.bar.set_query("every dev".into(), None);
        assert_eq!(titles(&t.bar)[0], "Open servers");
        t.bar.set_query("servers.broken".into(), None);
        assert_eq!(titles(&t.bar), vec!["Broken servers"]);
    }

    #[cfg(unix)]
    #[test]
    fn on_a_tie_the_place_wins_over_the_action() {
        let mut t = action_bar();
        // A plain tab's status ("none") ranks below an action's, so only the
        // kind can put the tab first.
        let tab = t.bar.items().iter().find(|item| item.kind == KIND_TAB && item.status == "none").expect("plain tab");
        let title = tab.title.clone();
        let json = format!(r#"[{{"plugin_id": "p", "action_id": "a", "title": {}}}]"#, pyjson::dumps(&Value::str(title.clone()), false));
        t.bar.actions = build_action_items(pyjson::loads(&json).unwrap().list_or_empty(), None, PLATFORM);
        t.bar.refresh(true);
        t.bar.set_query(title.clone(), None);
        let same: Vec<&str> =
            t.bar.rows.iter().map(|row| &t.bar.pool[row.item]).filter(|item| item.title == title).map(|item| item.kind).collect();
        assert_eq!(same, vec![KIND_TAB, KIND_ACTION]);
    }

    #[cfg(unix)]
    #[test]
    fn the_action_sigil_filters_to_actions() {
        let mut t = action_bar();
        t.bar.insert(">", false);
        assert_eq!(t.bar.scope, "action");
        assert_eq!(t.bar.query, "");
        assert_eq!(kinds(&t.bar), vec![KIND_ACTION; 3]);
        assert_eq!(titles(&t.bar), ["Open servers", "Broken servers", "Weekly digest"]);
        t.bar.handle_key("backspace");
        assert_eq!(t.bar.scope, "all");
    }

    #[cfg(unix)]
    #[test]
    fn without_actions_the_sigil_is_literal_and_tab_skips_the_filter() {
        let mut t = bar();
        t.bar.insert(">", false);
        assert_eq!((t.bar.scope, t.bar.query.as_str()), ("all", ">"));
        t.bar.set_query(String::new(), None);
        let mut seen = Vec::new();
        // One press per filter there is, which brings it back to "all".
        for _ in 0..SCOPES.len() - 1 {
            t.bar.handle_key("tab");
            seen.push(t.bar.scope);
        }
        assert!(!seen.contains(&"action"), "{:?}", seen);
        assert_eq!(seen.last(), Some(&"all"));
    }

    #[cfg(unix)]
    #[test]
    fn with_actions_tab_reaches_the_action_filter() {
        let mut t = action_bar();
        t.bar.handle_key("shift+tab");
        assert_eq!(t.bar.scope, "action");
        assert_eq!(t.bar.rows.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn running_an_action_invokes_it_then_closes_the_popup() {
        let mut t = action_bar();
        t.fake.clear_calls();
        t.bar.insert(">", false);
        let item = t.bar.selected_item().clone();
        run_action(&mut t.bar.client, &item, true).unwrap();
        assert_eq!(t.fake.all_calls(), vec![call(&["invoke", "herdr-servers", "open"]), call(&["popup"])]);
    }

    #[cfg(unix)]
    #[test]
    fn outside_a_popup_the_action_runs_and_nothing_closes() {
        let mut t = action_bar();
        t.fake.clear_calls();
        t.bar.insert(">", false);
        let item = t.bar.selected_item().clone();
        run_action(&mut t.bar.client, &item, false).unwrap();
        assert_eq!(t.fake.all_calls(), vec![call(&["invoke", "herdr-servers", "open"])]);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_action_reports_and_leaves_the_popup_alone() {
        let mut t = action_bar();
        t.fake.clear_calls();
        t.bar.set_query("servers.broken".into(), None);
        let item = t.bar.selected_item().clone();
        let error = run_action(&mut t.bar.client, &item, true).unwrap_err();
        assert!(error.message.contains("not found"), "{}", error);
        assert_eq!(t.fake.all_calls(), vec![call(&["invoke", "herdr-servers", "broken"])]);
    }

    #[cfg(unix)]
    #[test]
    fn action_rows_cannot_be_closed_or_renamed() {
        let mut t = action_bar();
        t.bar.insert(">", false);
        t.bar.handle_key("delete");
        assert!(t.bar.pending_close.is_none());
        t.bar.handle_key("ctrl+r");
        assert!(t.bar.pending_rename.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_popup_is_the_one_without_a_pane_id() {
        let _env = testutil::env_lock();
        let mut vars = testutil::EnvVars::new();
        vars.set("HERDR_PLUGIN_ENTRYPOINT_ID", "bar").remove("HERDR_PANE_ID");
        assert!(in_popup());
        vars.set("HERDR_PANE_ID", "w1:p3");
        assert!(!in_popup());
        vars.remove("HERDR_PLUGIN_ENTRYPOINT_ID").remove("HERDR_PANE_ID");
        assert!(!in_popup());
    }

    // -- RefreshTest ------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn selection_survives_a_refresh() {
        let mut t = bar();
        let keep = t.bar.selected_item().key.clone();
        let mut pool = Pool::build(&testutil::snapshot(), &t.bar.config);
        for item in &mut pool.items {
            item.focused = item.key == keep;
        }
        t.bar.install(pool, false);
        assert_ne!(t.bar.selected, 0);
        assert_eq!(t.bar.selected_item().key, keep);
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_server_flashes_instead_of_raising() {
        let mut t = bar();
        t.fake.set(|s| s.fail = true);
        t.bar.refresh(false);
        assert!(t.bar.status.is_some());
        assert!(!t.bar.rows.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn closed_rows_disappear() {
        let mut t = bar();
        t.fake.set(|s| {
            if let Some(Value::List(agents)) = s.snapshot.as_dict_mut().unwrap().get_mut("agents") {
                agents.truncate(1);
            }
        });
        t.bar.refresh(false);
        assert_eq!(t.bar.rows.iter().filter(|row| t.bar.pool[row.item].kind == KIND_AGENT).count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn cached_rows_are_replaced_by_the_background_snapshot() {
        let mut t = bar();
        let mut snapshot = testutil::snapshot();
        if let Some(Value::List(agents)) = snapshot.as_dict_mut().unwrap().get_mut("agents") {
            agents.truncate(1);
        }
        let (send, receive) = std::sync::mpsc::channel();
        send.send((Ok(Pool::build(&snapshot, &t.bar.config)), Vec::new())).unwrap();
        t.bar.set_initial_refresh(receive);
        t.bar.pump_initial_refresh();
        assert_eq!(t.bar.rows.iter().filter(|row| t.bar.pool[row.item].kind == KIND_AGENT).count(), 1);
        assert!(t.bar.initial_refresh.is_none());
    }

    // -- JumpTest ---------------------------------------------------------------

    #[cfg(unix)]
    fn jumped(t: &mut T, index: usize) -> Vec<Vec<String>> {
        t.fake.clear_calls();
        let item = t.bar.pool[index].clone();
        jump(&mut t.bar.client, &item).expect("jump");
        t.fake.all_calls()
    }

    #[cfg(unix)]
    fn call(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn agent_rows_focus_the_tab_and_the_pane() {
        let mut t = bar();
        let index = item_index(&t.bar, |i| i.title == "cards meaningless");
        assert_eq!(jumped(&mut t, index), vec![call(&["tab", "w1:t4"]), call(&["agent", "w1:p4"])]);
    }

    #[cfg(unix)]
    #[test]
    fn tab_rows_only_focus_the_tab() {
        let mut t = bar();
        let index = item_index(&t.bar, |i| i.kind == KIND_TAB);
        let tab_id = t.bar.pool[index].tab_id.clone().unwrap();
        assert_eq!(jumped(&mut t, index), vec![call(&["tab", &tab_id])]);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_rows_focus_the_workspace() {
        let mut t = bar();
        let index = item_index(&t.bar, |i| i.kind == KIND_SPACE);
        let workspace_id = t.bar.pool[index].workspace_id.clone();
        assert_eq!(jumped(&mut t, index), vec![call(&["workspace", &workspace_id])]);
    }

    #[cfg(unix)]
    #[test]
    fn pane_rows_focus_the_tab_and_exact_pane() {
        let mut t = bar();
        t.bar.insert("%", false);
        let row = index_of(&t.bar, |i| i.pane_id.as_deref() == Some("w1:p7"));
        let index = t.bar.rows[row].item;
        assert_eq!(jumped(&mut t, index), vec![call(&["tab", "w1:t1"]), call(&["pane", "w1:p7"])]);
    }

    // -- CloseTest --------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn delete_arms_a_confirmation_instead_of_closing() {
        let mut t = bar();
        press(&mut t.bar, &[DELETE]);
        assert!(t.bar.pending_close.is_some());
        assert!(t.fake.calls("close").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn enter_closes_the_tab_behind_the_row() {
        let mut t = bar();
        let tab_id = t.bar.selected_item().tab_id.clone().unwrap();
        press(&mut t.bar, &[DELETE]);
        assert_eq!(press(&mut t.bar, &[b"\r"]), None); // confirming is not jumping
        assert_eq!(t.fake.calls("close"), vec![call(&["close", &tab_id])]);
        assert!(t.bar.pending_close.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn backspace_arms_it_too_once_it_has_nothing_to_erase() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x7f"]);
        assert!(t.bar.pending_close.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn backspace_erases_the_query_before_it_closes_anything() {
        let mut t = bar();
        press(&mut t.bar, &[b"week"]);
        press(&mut t.bar, &[b"\x7f"]);
        assert_eq!(t.bar.query, "wee");
        assert!(t.bar.pending_close.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn backspace_clears_the_filter_before_it_closes_anything() {
        let mut t = bar();
        press(&mut t.bar, &[b"@"]);
        press(&mut t.bar, &[b"\x7f"]);
        assert_eq!(t.bar.scope, "all");
        assert!(t.bar.pending_close.is_none());
        press(&mut t.bar, &[b"\x7f"]);
        assert!(t.bar.pending_close.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_held_delete_key_cannot_confirm_itself() {
        let mut t = bar();
        press(&mut t.bar, &[DELETE, DELETE]);
        assert!(t.bar.pending_close.is_none());
        assert!(t.fake.calls("close").is_empty());
        press(&mut t.bar, &[b"\x7f", b"\x7f"]);
        assert!(t.bar.pending_close.is_none());
        assert!(t.fake.calls("close").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn y_confirms_too() {
        let mut t = bar();
        press(&mut t.bar, &[DELETE, b"y"]);
        assert_eq!(t.fake.calls("close").len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn escape_cancels_the_close_and_leaves_the_bar_open() {
        let mut t = bar();
        press(&mut t.bar, &[DELETE]);
        assert_eq!(escape(&mut t.bar), None);
        assert!(t.bar.pending_close.is_none());
        assert!(t.fake.calls("close").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn any_other_key_cancels_and_is_swallowed() {
        let mut t = bar();
        press(&mut t.bar, &[DELETE, b"n"]);
        assert!(t.bar.pending_close.is_none());
        assert_eq!(t.bar.query, "");
        assert!(t.fake.calls("close").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_still_leaves() {
        let mut t = bar();
        press(&mut t.bar, &[DELETE]);
        assert_eq!(press(&mut t.bar, &[b"\x03"]), Some("cancel"));
        assert!(t.bar.pending_close.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_closed_row_disappears() {
        let mut t = bar();
        let title = t.bar.selected_item().title.clone();
        press(&mut t.bar, &[DELETE, b"\r"]);
        assert!(!titles(&t.bar).contains(&title));
        assert!(t.bar.selected < t.bar.rows.len());
    }

    #[cfg(unix)]
    #[test]
    fn the_confirmation_counts_the_agents_going_with_the_tab() {
        let mut snapshot = testutil::snapshot();
        {
            let map = snapshot.as_dict_mut().unwrap();
            let mut second = map.get("agents").unwrap().list_or_empty()[0].clone();
            let record = second.as_dict_mut().unwrap();
            record.insert("pane_id", Value::str("w1:p7"));
            record.insert("terminal_title_stripped", Value::str("second agent"));
            for key in ["agents", "panes"] {
                if let Some(Value::List(list)) = map.get_mut(key) {
                    list.push(second.clone());
                }
            }
        }
        let mut t = bar_with(snapshot, Config::default(), Recents::new(None));
        t.bar.selected = index_of(&t.bar, |i| i.pane_id.as_deref() == Some("w1:p7"));
        press(&mut t.bar, &[DELETE]);
        let pending = t.bar.pending_close.clone().unwrap();
        assert_eq!(pending.0, "w1:t2");
        assert_eq!(pending.2, 2);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_rows_cannot_be_closed() {
        let mut t = bar();
        t.bar.selected = index_of(&t.bar, |i| i.kind == KIND_SPACE);
        press(&mut t.bar, &[DELETE]);
        assert!(t.bar.pending_close.is_none());
        assert!(t.bar.status.is_some());
        assert!(t.fake.calls("close").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_close_flashes_the_reason() {
        let mut t = bar();
        t.fake.set(|s| s.close_error = Some("tab is busy".into()));
        press(&mut t.bar, &[DELETE, b"\r"]);
        assert!(t.bar.status.as_deref().unwrap_or("").contains("busy"));
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_d_forward_deletes_in_the_query() {
        let mut t = bar();
        press(&mut t.bar, &[b"week"]);
        press(&mut t.bar, &[b"\x1b[D\x1b[D"]);
        press(&mut t.bar, &[b"\x04"]);
        assert_eq!(t.bar.query, "wek");
    }

    // -- RenameTest -------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn ctrl_r_opens_an_editor_for_the_selected_tabs_name() {
        let mut t = bar();
        let selected = t.bar.selected_item().clone();
        press(&mut t.bar, &[b"\x12"]);
        assert_eq!(t.bar.pending_rename, Some((selected.tab_id.unwrap(), selected.title)));
        assert_eq!(t.bar.rename_text, "");
    }

    #[cfg(unix)]
    #[test]
    fn enter_renames_the_tab_behind_an_agent_row() {
        let mut t = bar();
        let tab_id = t.bar.selected_item().tab_id.clone().unwrap();
        press(&mut t.bar, &[b"\x12", b"new panel name", b"\r"]);
        assert_eq!(t.fake.calls("rename"), vec![call(&["rename", &tab_id, "new panel name"])]);
        assert!(t.bar.pending_rename.is_none());
        assert!(titles(&t.bar).contains(&"new panel name".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn escape_keeps_the_old_name_and_the_bar_open() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x12", b"replacement"]);
        assert_eq!(escape(&mut t.bar), None);
        assert!(t.bar.pending_rename.is_none());
        assert!(t.fake.calls("rename").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn empty_enter_keeps_the_old_name() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x12", b"\r"]);
        assert!(t.bar.pending_rename.is_none());
        assert!(t.fake.calls("rename").is_empty());
        assert!(t.bar.status.as_deref().unwrap_or("").contains("unchanged"));
    }

    #[cfg(unix)]
    #[test]
    fn rename_editor_supports_cursor_edits_and_paste() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x12", b"\x1b[200~panel nme\x1b[201~", b"\x1b[D\x1b[D", b"a", b"\r"]);
        assert_eq!(t.fake.calls("rename")[0][2], "panel name");
    }

    #[cfg(unix)]
    #[test]
    fn rename_failure_stays_in_the_editor() {
        let mut t = bar();
        t.fake.set(|s| s.rename_error = Some("name rejected".into()));
        press(&mut t.bar, &[b"\x12", b"bad name", b"\r"]);
        assert!(t.bar.pending_rename.is_some());
        assert_eq!(t.bar.rename_text, "bad name");
        assert!(t.bar.status.as_deref().unwrap_or("").contains("rejected"));
    }

    #[cfg(unix)]
    #[test]
    fn workspace_rows_cannot_be_renamed() {
        let mut t = bar();
        t.bar.selected = index_of(&t.bar, |i| i.kind == KIND_SPACE);
        press(&mut t.bar, &[b"\x12"]);
        assert!(t.bar.pending_rename.is_none());
        assert!(t.bar.status.as_deref().unwrap_or("").contains("tabs and agents"));
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_c_during_rename_still_leaves_the_bar() {
        let mut t = bar();
        press(&mut t.bar, &[b"\x12"]);
        assert_eq!(press(&mut t.bar, &[b"\x03"]), Some("cancel"));
        assert!(t.bar.pending_rename.is_none());
    }

    // -- AgeTest ----------------------------------------------------------------
    //
    // The fake reports this test process for every pane it can date, so a
    // reading is this process's real age rather than the fixture's number.

    #[cfg(unix)]
    fn pane_item(bar: &Bar, pane_id: &str) -> usize {
        item_index(bar, |i| i.pane_id.as_deref() == Some(pane_id))
    }

    #[cfg(unix)]
    #[test]
    fn a_pane_is_read_once_and_then_ticked_locally() {
        let mut t = bar();
        let item = pane_item(&t.bar, "w1:p3");
        assert_eq!(t.bar.age_of(item), None); // queued, not read yet
        t.bar.pump_ages();
        let age = t.bar.age_of(item).expect("dated");
        assert!(age >= 0.0);
        t.bar.pump_ages();
        assert_eq!(t.fake.calls("age"), vec![call(&["age", "w1:p3"])]);
    }

    #[cfg(unix)]
    #[test]
    fn every_queued_pane_is_read_in_one_pass() {
        // Python read one pane per pass. The port dates the whole queue at
        // once, with one `ps` for all of it (commit bc4747f), and never asks
        // about a pane again.
        let mut t = bar();
        for index in 0..t.bar.items().len() {
            t.bar.age_of(index);
        }
        let mut queued = t.bar.age_queue.clone();
        queued.sort();
        queued.dedup();
        assert!(queued.len() > 1);
        t.bar.pump_ages();
        assert_eq!(t.fake.calls("age").len(), queued.len());
        assert!(t.bar.age_queue.is_empty());
        t.bar.pump_ages();
        assert_eq!(t.fake.calls("age").len(), queued.len());
    }

    #[cfg(unix)]
    #[test]
    fn an_undatable_pane_is_not_asked_twice() {
        let mut t = bar();
        t.fake.set(|s| s.ages = Value::Dict(Map::new()));
        let item = pane_item(&t.bar, "w1:p3");
        t.bar.age_of(item);
        t.bar.pump_ages();
        assert_eq!(t.bar.age_of(item), None);
        t.bar.pump_ages();
        assert_eq!(t.fake.calls("age").len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_read_is_not_fatal() {
        let mut t = bar();
        t.fake.set(|s| s.age_error = true);
        let item = pane_item(&t.bar, "w1:p3");
        t.bar.age_of(item);
        t.bar.pump_ages();
        assert_eq!(t.bar.age_of(item), None);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_rows_have_no_running_time() {
        let mut t = bar();
        let item = item_index(&t.bar, |i| i.kind == KIND_SPACE);
        assert_eq!(t.bar.age_of(item), None);
        assert!(t.bar.age_queue.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn running_time_disabled_skips_the_reading() {
        let mut t = bar_with(testutil::snapshot(), config_of(&[("running_time", Value::Bool(false))]), Recents::new(None));
        let item = pane_item(&t.bar, "w1:p3");
        assert_eq!(t.bar.age_of(item), None);
        assert!(t.bar.age_queue.is_empty()); // never queued, so ps is never run
        t.bar.pump_ages();
        assert!(t.fake.calls("age").is_empty());
    }

    // -- PreviewTest ------------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn preview_is_debounced_then_cached() {
        let mut t = bar();
        let item = t.bar.items().iter().position(|i| i.pane_id.is_some()).unwrap();
        let pane_id = t.bar.pool[item].pane_id.clone().unwrap();
        let (lines, loading) = t.bar.preview_lines(Some(item));
        assert!(loading);
        assert!(lines.is_empty());
        t.bar.preview_pending = Some((pane_id, 0.0));
        t.bar.pump_preview(10);
        let (lines, loading) = t.bar.preview_lines(Some(item));
        assert!(!loading);
        assert!(lines.join("\n").contains("Ready"));
        t.bar.pump_preview(10);
        assert_eq!(t.fake.calls("read").len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_rows_have_no_preview() {
        let mut t = bar();
        let item = item_index(&t.bar, |i| i.kind == KIND_SPACE);
        let (lines, loading) = t.bar.preview_lines(Some(item));
        assert!(lines.is_empty());
        assert!(!loading);
    }

    // -- frames (tests/test_render.py's draw() helper) -----------------------

    #[cfg(unix)]
    const SIZES: &[(isize, isize)] =
        &[(40, 6), (56, 8), (72, 10), (80, 24), (96, 12), (110, 20), (140, 30), (200, 40), (30, 5), (24, 4)];

    /// One draw, then the preview and running times the loop would fetch.
    #[cfg(unix)]
    fn settle(bar: &mut Bar, width: isize, height: isize) {
        bar.compose(width, height);
        if let Some((pane, _)) = bar.preview_pending.clone() {
            bar.preview_pending = Some((pane, 0.0)); // skip the debounce
        }
        let height = bar.list_height;
        bar.pump_preview(height);
        while !bar.age_queue.is_empty() {
            bar.pump_ages();
        }
    }

    #[cfg(unix)]
    struct Frame {
        t: T,
        rows: Vec<String>,
    }

    #[cfg(unix)]
    fn frame(width: isize, height: isize, query: &str, scope: &'static str, config: Config, confirm: bool, keys: &[u8]) -> Frame {
        let mut t = bar_with(testutil::snapshot(), config, Recents::new(None));
        let icons = t.bar.theme.agent_icons;
        t.bar.theme = Theme::new(None, Some(&Value::str("237")), None);
        t.bar.theme.agent_icons = icons;
        // FakeClient.pane_age answered from PANE_AGES; the fake socket dates
        // panes by this test process instead, so seed the fixture's readings.
        if let Value::Dict(ages) = testutil::pane_ages() {
            for (pane, seconds) in ages.iter() {
                let seconds = match seconds {
                    Value::Int(n) => *n as f64,
                    Value::Float(f) => *f,
                    _ => continue,
                };
                t.bar.ages.insert(pane.clone(), Some((monotonic(), seconds)));
            }
        }
        t.bar.scope = scope;
        if !query.is_empty() {
            t.bar.set_query(query.to_string(), None);
        }
        t.bar.rebuild(None);
        settle(&mut t.bar, width, height);
        if !keys.is_empty() {
            press(&mut t.bar, &[keys]);
            settle(&mut t.bar, width, height);
        }
        if confirm {
            t.bar.request_close();
        }
        let mut rows = t.bar.compose(width, height);
        rows.resize(height.max(0) as usize, String::new());
        Frame { t, rows }
    }

    #[cfg(unix)]
    fn default_config() -> Config {
        config_of(&[("selection_background", Value::str("237"))])
    }

    #[cfg(unix)]
    fn draw(width: isize, height: isize, query: &str) -> Frame {
        frame(width, height, query, "all", default_config(), false, b"")
    }

    #[cfg(unix)]
    fn joined(rows: &[String]) -> String {
        crate::textutil::strip_ansi(&rows.join("\n"))
    }

    /// Whether `text` has digits, `sep`, then digits (`\d+<sep>\d+`).
    #[cfg(unix)]
    fn has_digits_around(text: &str, sep: char) -> bool {
        let c: Vec<char> = text.chars().collect();
        (1..c.len().saturating_sub(1)).any(|i| c[i] == sep && c[i - 1].is_ascii_digit() && c[i + 1].is_ascii_digit())
    }

    /// `\d+h\d\dm`
    #[cfg(unix)]
    fn has_hours(text: &str) -> bool {
        let c: Vec<char> = text.chars().collect();
        (1..c.len()).any(|i| {
            c[i] == 'h'
                && c[i - 1].is_ascii_digit()
                && c.len() > i + 3
                && c[i + 1].is_ascii_digit()
                && c[i + 2].is_ascii_digit()
                && c[i + 3] == 'm'
        })
    }

    #[cfg(unix)]
    #[test]
    fn rows_never_exceed_the_popup_width() {
        for &(width, height) in SIZES {
            for query in ["", "week", "zzzz"] {
                let f = draw(width, height, query);
                for (index, row) in f.rows.iter().enumerate() {
                    assert!(
                        crate::textutil::visible_width(row) as isize <= width,
                        "row {} overflows at {}x{} query={:?}: {:?}",
                        index, width, height, query, row
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_armed_close_never_overflows_either() {
        for &(width, height) in SIZES {
            let f = frame(width, height, "", "all", default_config(), true, b"");
            for (index, row) in f.rows.iter().enumerate() {
                assert!(crate::textutil::visible_width(row) as isize <= width, "row {} at {}x{}: {:?}", index, width, height, row);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn frame_never_exceeds_the_popup_height() {
        for &(width, height) in SIZES {
            let mut t = bar();
            assert!(t.bar.compose(width, height).len() as isize <= height, "{}x{}", width, height);
            drop(t);
            assert_eq!(draw(width, height, "").rows.len() as isize, height);
        }
    }

    #[cfg(unix)]
    #[test]
    fn query_is_echoed_in_the_input_row() {
        assert!(draw(110, 20, "week").rows[0].contains("week"));
    }

    #[cfg(unix)]
    #[test]
    fn placeholder_appears_only_when_empty() {
        assert!(draw(110, 20, "").rows[0].contains("jump to a tab"));
        assert!(!draw(110, 20, "week").rows[0].contains("jump to a tab"));
    }

    #[cfg(unix)]
    #[test]
    fn top_bar_highlights_the_active_filter() {
        let accent = Theme::new(None, None, None).fg("accent").to_string();
        let all = draw(110, 20, "").rows[0].clone();
        let agent = frame(110, 20, "", "agent", default_config(), false, b"").rows[0].clone();
        assert!(all.contains(&format!("{} everything ", accent)));
        assert!(crate::textutil::strip_ansi(&all).contains("everything"));
        assert!(agent.contains(&format!("{} agents ", accent)));
        for line in [&all, &agent] {
            assert!(!line.contains("@ agents") && !line.contains("% panes"), "{line:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn selected_row_is_marked() {
        let f = draw(110, 20, "");
        let body: Vec<&String> = f.rows.iter().filter(|r| r.contains("▌")).collect();
        assert_eq!(body.len(), 1);
        let title: String = f.t.bar.selected_item().title.chars().take(12).collect();
        assert!(body[0].contains(&title));
    }

    #[cfg(unix)]
    #[test]
    fn preview_shows_pane_output() {
        assert!(draw(140, 20, "").rows.join("\n").contains("Ready"));
    }

    #[cfg(unix)]
    #[test]
    fn preview_false_hides_the_preview_but_ctrl_o_brings_it_back() {
        let hidden = || config_of(&[("preview", Value::Bool(false))]);
        assert!(!frame(140, 20, "", "all", hidden(), false, b"").rows.join("\n").contains("Ready"));
        assert!(frame(140, 20, "", "all", hidden(), false, b"\x0f").rows.join("\n").contains("Ready"));
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_o_opens_the_preview_in_a_popup_auto_thinks_is_too_narrow() {
        assert!(!draw(90, 20, "").rows.join("\n").contains("Ready"));
        assert!(frame(90, 20, "", "all", default_config(), false, b"\x0f").rows.join("\n").contains("Ready"));
    }

    #[cfg(unix)]
    #[test]
    fn automatic_preview_starts_at_100_columns_but_true_can_open_it_earlier() {
        assert!(!draw(99, 20, "").rows.join("\n").contains("Ready"));
        assert!(draw(100, 20, "").rows.join("\n").contains("Ready"));
        let enabled = config_of(&[("preview", Value::Bool(true))]);
        assert!(frame(99, 20, "", "all", enabled, false, b"").rows.join("\n").contains("Ready"));
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_o_hides_a_preview_that_is_showing() {
        assert!(!frame(140, 20, "", "all", default_config(), false, b"\x0f").rows.join("\n").contains("Ready"));
    }

    #[cfg(unix)]
    #[test]
    fn empty_state_when_nothing_matches() {
        assert!(draw(110, 20, "zzzqqq").rows.join("\n").contains("no matches"));
    }

    #[cfg(unix)]
    #[test]
    fn pane_filter_shows_its_name_and_named_panes() {
        let plain = joined(&frame(110, 20, "", "pane", default_config(), false, b"").rows);
        assert!(plain.contains("% panes"));
        assert!(plain.contains("server logs"));
    }

    #[cfg(unix)]
    #[test]
    fn counter_shows_filtered_over_total() {
        let f = draw(110, 20, "week");
        assert!(has_digits_around(f.rows.last().unwrap(), '/'), "{:?}", f.rows.last());
    }

    #[cfg(unix)]
    #[test]
    fn rows_carry_their_running_time() {
        let plain = joined(&draw(140, 20, "").rows);
        assert!(has_hours(&plain), "{}", plain);
    }

    #[cfg(unix)]
    #[test]
    fn empty_query_shows_prefixes_and_typing_shows_key_hints() {
        let empty = crate::textutil::strip_ansi(draw(170, 20, "").rows.last().unwrap());
        let typed = crate::textutil::strip_ansi(draw(110, 20, "week").rows.last().unwrap());
        assert!(empty.contains("@ agents  % panes  $ shells  ! needs you  :h chats  + new  :w worktrees"), "{:?}", empty);
        assert!(empty.contains("? help") && !empty.contains(":p panes") && !empty.contains(":d new"));
        assert!(empty.contains(":c copilot  :cl claude  :cx codex"));
        assert!(!empty.contains("> actions") && !empty.contains("move"));
        assert!(typed.contains("⌦ close"), "{:?}", typed);
        assert!(!typed.contains("@ agents"));
    }

    #[cfg(unix)]
    #[test]
    fn footer_uses_remapped_prefixes_and_omits_disabled_filters() {
        let prefixes = pyjson::loads(r#"{"@": null, "a": "agent", ":ch": "history", "x": "action"}"#).unwrap();
        let f = frame(140, 20, "", "all", config_of(&[("prefixes", prefixes)]), false, b"");
        let footer = crate::textutil::strip_ansi(f.rows.last().unwrap());
        assert!(footer.contains("a agents") && footer.contains(":h chats"));
        assert!(!footer.contains("@ agents") && !footer.contains("x actions") && !footer.contains(":ch chats"));
    }

    #[cfg(unix)]
    #[test]
    fn prefix_help_uses_effective_keys_and_applies_an_ambiguous_prefix() {
        let prefixes = pyjson::loads(r#"{":c": "pane", ":cl": "tab", ">": "action", "@": null}"#).unwrap();
        let config = config_of(&[("prefix_defaults", Value::Bool(false)), ("prefixes", prefixes), ("show_prefix_hints", Value::Bool(false))]);
        let mut t = bar_with(testutil::snapshot(), config, Recents::new(None));
        let footer = crate::textutil::strip_ansi(t.bar.compose(100, 20).last().unwrap());
        assert!(footer.contains("↑↓ move") && !footer.contains("? help"));
        t.bar.insert("?", false);
        let rows = joined(&t.bar.compose(100, 20));
        assert!(rows.contains(":c   panes") && rows.contains(":cl  shells"));
        assert!(rows.contains("g/G/Home/End") && rows.contains("alt+1–9 pick"));
        assert!(!rows.contains(">  actions") && !rows.contains("@  agents"));
        assert!(t.bar.consume(&[Event::Key("enter".into())]).is_none());
        assert_eq!(t.bar.scope, "pane");
        t.bar.insert("?", false);
        assert!(t.bar.consume(&[Event::Key("down".into()), Event::Key("enter".into())]).is_none());
        assert_eq!(t.bar.scope, "tab");
    }

    #[cfg(unix)]
    #[test]
    fn empty_prefix_help_does_not_activate_a_list_row() {
        let mut t = bar_with(testutil::snapshot(), config_of(&[("prefix_defaults", Value::Bool(false))]), Recents::new(None));
        t.bar.insert("?", false);
        assert!(joined(&t.bar.compose(100, 20)).contains("no prefixes configured"));
        assert!(t.bar.consume(&[Event::Key("enter".into())]).is_none());
        assert_eq!(t.bar.prefix_help, Some(0));
        t.bar.consume(&[Event::Key("esc".into())]);
        assert!(t.bar.prefix_help.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn an_armed_close_replaces_the_hints() {
        let f = frame(110, 20, "", "all", default_config(), true, b"");
        let footer = crate::textutil::strip_ansi(f.rows.last().unwrap());
        let title: String = f.t.bar.pending_close.as_ref().expect("armed").1.chars().take(12).collect();
        assert!(footer.contains("close"));
        assert!(footer.contains(&title));
        assert!(!footer.contains("scope"));
    }

    #[cfg(unix)]
    #[test]
    fn an_action_row_reads_as_one_and_enter_says_run() {
        let mut t = action_bar();
        t.bar.theme = Theme::new(None, Some(&Value::str("237")), None);
        t.bar.insert(">", false);
        let rows = t.bar.compose(140, 20);
        let plain = joined(&rows);
        assert!(plain.contains("> actions"), "{}", plain);
        let row = plain.lines().find(|line| line.contains("Open servers")).expect("action row");
        assert!(row.contains("›"), "{}", row);
        assert!(row.contains("herdr-servers"), "{}", row);
        // The preview: the id a keybinding would use, then the description.
        assert!(plain.contains("herdr-servers.open"), "{}", plain);
        assert!(plain.contains("Every dev server running"), "{}", plain);
        let footer = crate::textutil::strip_ansi(rows.last().unwrap());
        assert!(footer.contains("> actions"));
        t.bar.insert("open servers", false);
        let footer = crate::textutil::strip_ansi(t.bar.compose(140, 20).last().unwrap());
        assert!(footer.contains("⏎ run"), "{:?}", footer);
    }

    #[cfg(unix)]
    #[test]
    fn the_placeholder_mentions_actions_only_when_they_are_on() {
        let without = draw(140, 20, "").rows;
        assert!(!without[0].contains("run an action"));
        let mut t = action_bar();
        let with = t.bar.compose(140, 20);
        assert!(with[0].contains("run an action") && !with[0].contains("> actions"));
        assert!(crate::textutil::strip_ansi(with.last().unwrap()).contains("> actions"));
    }
}
