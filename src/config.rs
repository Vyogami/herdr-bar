//! User configuration.
//!
//! Read from `$HERDR_PLUGIN_CONFIG_DIR/config.json`. Unknown keys are ignored,
//! and a broken file falls back to defaults instead of taking the bar down.
//! Values keep their JSON type where the Python release tested identity
//! (`preview is True`), so a config means exactly what it used to.

use crate::app::{known_scope, SCOPES};
use crate::launch::PREFIX_TARGET;
use crate::pyjson::{self, Map, Value};
use crate::pystr;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub preview: Value,
    pub mouse: bool,
    pub agent_icons: Value,
    pub icons: Value,
    pub status_symbols: Value,
    pub refresh_ms: i128,
    pub workspaces: Value,
    pub colors: Map,
    pub selection_background: Value,
    pub claude_config_dirs: Vec<String>,
    pub tab_renaming_plugins: Vec<String>,
    pub auto_titles: bool,
    pub lowercase_titles: bool,
    pub tab_status: bool,
    pub running_time: bool,
    /// The filter the bar opens with: one of `SCOPES`, "all" unless set.
    pub scope: &'static str,
    /// Open with the row you are in selected, not the one you came from.
    pub select_current: bool,
    /// Let the next session in a pane take over the task title written for
    /// the one before it.
    pub follow_new_sessions: bool,
    /// List plugin actions as rows the bar can run.
    pub actions: bool,
    /// Kinds omitted from Everything until a query is entered.
    pub hide_by_default: Vec<&'static str>,
    /// `"list"`, the flat alt-tab order, or `"tree"`: rows grouped under
    /// their workspace.
    pub layout: &'static str,
    /// Typed prefix -> filter or launcher.
    pub prefixes: Vec<(String, &'static str)>,
    pub show_prefix_hints: bool,
    /// None means ask; otherwise this is one of the two supported destinations.
    pub launch_place: Option<&'static str>,
    pub launch_agent: String,
    pub launch_agent_by_folder: Vec<(PathBuf, String)>,
    pub launch_roots: Vec<String>,
    pub launch_depth: usize,
    pub launch_ignore: Vec<String>,
    pub ask_key: String,
}

const DEFAULT_PREFIXES: &[(&str, &str)] = &[
    ("@", "agent"),
    ("%", "pane"),
    (":p", "pane"),
    ("$", "tab"),
    ("!", "blocked"),
    (">", "action"),
    (":h", "history"),
    ("+", PREFIX_TARGET),
    (":d", PREFIX_TARGET),
    (":w", crate::worktree::PREFIX_TARGET),
    (":s", crate::settings::PREFIX_TARGET),
    (":c", "copilot"),
    (":cl", "claude"),
    (":cx", "codex"),
    (":ag", "agy"),
];

const HIDEABLE_KINDS: &[&str] = &["action", "pane", "history", "agent", "tab"];

/// The `prefixes` map overrides defaults, and null removes a key. `?` is reserved for help.
fn prefixes(value: Option<&Value>, defaults: bool) -> Vec<(String, &'static str)> {
    let mut out: Vec<(String, &'static str)> = if defaults {
        DEFAULT_PREFIXES.iter().map(|&(key, target)| (key.to_string(), target)).collect()
    } else {
        Vec::new()
    };
    let Some(Value::Dict(map)) = value else { return out };
    for (key, value) in map.iter() {
        if key.is_empty() || key.starts_with(crate::app::PREFIX_HELP_SIGIL)
            || key.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            continue;
        }
        if matches!(value, Value::Null) {
            out.retain(|(k, _)| k != key);
        } else if let Some(scope) = value.as_str().and_then(|name| {
            match name {
                PREFIX_TARGET => Some(PREFIX_TARGET),
                crate::worktree::PREFIX_TARGET => Some(crate::worktree::PREFIX_TARGET),
                crate::settings::PREFIX_TARGET => Some(crate::settings::PREFIX_TARGET),
                _ => known_scope(name),
            }
        }) {
            out.retain(|(k, _)| k != key);
            out.push((key.clone(), scope));
        }
    }
    out
}

/// Python's `int(value)` for whatever JSON put there; None where it raises.
fn py_int(value: &Value) -> Option<i128> {
    match value {
        Value::Int(i) => Some(*i),
        Value::Bool(b) => Some(*b as i128),
        Value::BigInt(text) => Some(if text.starts_with('-') { i128::MIN } else { i128::MAX }),
        Value::Float(f) => {
            if f.is_finite() {
                Some(f.trunc() as i128)
            } else {
                None
            }
        }
        Value::Str(s) => pystr::parse_int(s),
        _ => None,
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::List(items)) => items
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|s| !pystr::strip(s).is_empty())
            .map(|s| s.to_string())
            .collect(),
        _ => Vec::new(),
    }
}

impl Default for Config {
    fn default() -> Self {
        Config::from_values(&Map::new())
    }
}

impl Config {
    pub fn bar_theme(&self, appearance: Option<&str>) -> crate::theme::Theme {
        let configured = &self.selection_background;
        let automatic = crate::theme::default_selection_background(appearance).map(Value::str);
        let background = if configured.as_str() == Some("auto") { automatic.as_ref() } else { Some(configured) };
        let mut theme = crate::theme::Theme::new(Some(&self.colors), background, appearance);
        theme.icon_set = crate::icons::IconSet::from_config(&self.icons);
        theme.status_symbols = crate::icons::status_symbols(&self.status_symbols);
        theme
    }

    pub fn from_values(values: &Map) -> Config {
        let get = |key: &str| values.get(key);
        let text = |key: &str| get(key).and_then(Value::as_str);
        let or = |key: &str, default: Value| get(key).cloned().unwrap_or(default);
        let refresh_ms = match get("refresh_ms") {
            None => 900,
            Some(value) => py_int(value).map(|v| v.max(200)).unwrap_or(900),
        };
        let actions = get("actions").map(|v| v.is_true()).unwrap_or(false);
        Config {
            preview: or("preview", Value::str("auto")),
            mouse: get("mouse").map(|v| v.truthy()).unwrap_or(true),
            agent_icons: or("agent_icons", Value::str("auto")),
            icons: or("icons", Value::str("unicode")),
            status_symbols: or("status_symbols", Value::str("auto")),
            refresh_ms,
            workspaces: or("workspaces", Value::str("auto")),
            colors: match get("colors") {
                Some(Value::Dict(m)) => m.clone(),
                _ => Map::new(),
            },
            selection_background: or("selection_background", Value::str("auto")),
            claude_config_dirs: strings(get("claude_config_dirs")),
            tab_renaming_plugins: strings(get("tab_renaming_plugins")),
            auto_titles: get("auto_titles").map(|v| v.is_true()).unwrap_or(true),
            lowercase_titles: get("lowercase_titles").map(|v| v.is_true()).unwrap_or(false),
            tab_status: get("tab_status").map(|v| v.is_true()).unwrap_or(false),
            running_time: get("running_time").map(|v| !v.is_false()).unwrap_or(true),
            scope: get("scope")
                .and_then(|v| v.as_str())
                .and_then(|name| SCOPES.iter().copied().find(|scope| *scope == name))
                // The action filter is empty without the action rows.
                .filter(|scope| *scope != "action" || actions)
                .unwrap_or("all"),
            select_current: get("select_current").map(|v| v.is_true()).unwrap_or(false),
            follow_new_sessions: get("follow_new_sessions").map(|v| v.is_true()).unwrap_or(false),
            actions,
            hide_by_default: match get("hide_by_default") {
                Some(Value::List(kinds)) => kinds.iter()
                    .filter_map(|kind| HIDEABLE_KINDS.iter().copied().find(|&name| kind.as_str() == Some(name)))
                    .collect(),
                _ => vec!["action", "history"],
            },
            prefixes: prefixes(get("prefixes"), !get("prefix_defaults").is_some_and(Value::is_false)),
            show_prefix_hints: !get("show_prefix_hints").is_some_and(Value::is_false),
            launch_place: match text("launch_place") {
                Some("tab") => Some("tab"),
                Some("workspace") => Some("workspace"),
                _ => None,
            },
            launch_agent: text("launch_agent").unwrap_or("ask").to_string(),
            launch_agent_by_folder: get("launch_agent_by_folder").and_then(Value::as_dict).into_iter()
                .flat_map(|map| map.iter())
                .filter_map(|(folder, kind)| {
                    let folder = PathBuf::from(crate::pyos::expanduser(folder));
                    folder.is_absolute().then_some((folder, kind.as_str()?.to_string()))
                }).collect(),
            ask_key: text("ask_key")
                .filter(|key| !key.is_empty() && *key != "enter" && !key.chars().any(|c| c.is_control() || c.is_whitespace()))
                .unwrap_or("ctrl+enter").to_string(),
            launch_roots: if get("launch_roots").is_some() { strings(get("launch_roots")) } else { vec!["~".into()] },
            launch_depth: get("launch_depth").and_then(py_int).map(|d| d.clamp(1, 12) as usize).unwrap_or(4),
            launch_ignore: if get("launch_ignore").is_some() {
                strings(get("launch_ignore"))
            } else {
                ["node_modules", "target", "Library", ".cache", ".Trash", ".cargo", ".npm", ".rustup", "Applications", "Movies", "Music", "Pictures"]
                    .iter().map(|s| s.to_string()).collect()
            },
            layout: if get("layout").and_then(|v| v.as_str()) == Some("tree") { "tree" } else { "list" },
        }
    }

    pub fn path() -> Option<PathBuf> {
        let directory = std::env::var_os("HERDR_PLUGIN_CONFIG_DIR")?;
        if directory.is_empty() {
            return None;
        }
        Some(PathBuf::from(directory).join("config.json"))
    }

    pub fn load() -> Config {
        match Config::path().and_then(|path| pyjson::read_file(&path)) {
            Some(Value::Dict(map)) => Config::from_values(&map),
            _ => Config::default(),
        }
    }

    /// Whether the preview is showing before anyone presses ^o.
    pub fn preview_starts_on(&self) -> bool {
        !self.preview.is_false()
    }

    /// Whether the popup is wide enough to split a preview column off it.
    pub fn fits_preview(&self, available_width: isize, chosen: bool) -> bool {
        if chosen || self.preview.is_true() || self.preview.is_false() {
            return available_width >= 60;
        }
        available_width >= 98
    }

    pub fn wants_workspaces(&self, workspace_count: usize) -> bool {
        // The tree is headed by its workspaces.
        if self.layout == "tree" {
            return workspace_count > 1;
        }
        if self.workspaces.is_true() {
            return true;
        }
        if self.workspaces.is_false() {
            return false;
        }
        workspace_count > 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(key: &str, value: &str) -> Config {
        Config::from_values(pyjson::loads(&format!(r#"{{"{}": {}}}"#, key, value)).unwrap().as_dict().unwrap())
    }

    #[test]
    fn defaults_and_bad_values() {
        assert!(!Config::default().tab_status);
        assert!(Config::default().auto_titles);
        let pick = |config: &Config, key: &str| if key == "tab_status" { config.tab_status } else { config.auto_titles };
        for key in ["tab_status", "auto_titles"] {
            assert!(pick(&with(key, "true"), key), "{}", key);
            for value in ["false", "\"true\"", "1", "null"] {
                assert!(!pick(&with(key, value), key), "{} = {}", key, value);
            }
        }
    }

    #[test]
    fn scope_takes_the_filter_names_and_falls_back_to_all() {
        assert_eq!(Config::default().scope, "all");
        for name in SCOPES.iter().filter(|name| **name != "action") {
            assert_eq!(with("scope", &format!("\"{}\"", name)).scope, *name);
        }
        for value in ["\"agents\"", "\"Agent\"", "\"@\"", "\"\"", "1", "true", "null", "[\"agent\"]"] {
            assert_eq!(with("scope", value).scope, "all", "scope = {}", value);
        }
    }

    #[test]
    fn layout_is_list_unless_tree() {
        assert_eq!(Config::default().layout, "list");
        assert_eq!(with("layout", "\"tree\"").layout, "tree");
        for value in ["\"list\"", "\"Tree\"", "true", "1", "null"] {
            assert_eq!(with("layout", value).layout, "list", "layout = {}", value);
        }
        let tree = with("layout", "\"tree\"");
        assert!(tree.wants_workspaces(2));
        assert!(!tree.wants_workspaces(1));
        let tree_without = Config::from_values(
            pyjson::loads(r#"{"layout": "tree", "workspaces": false}"#).unwrap().as_dict().unwrap(),
        );
        assert!(tree_without.wants_workspaces(2));
    }

    #[test]
    fn prefixes_extend_the_defaults() {
        let find = |c: &Config, key: &str| c.prefixes.iter().find(|(k, _)| k == key).map(|(_, v)| *v);
        assert_eq!(find(&Config::default(), "@"), Some("agent"));
        assert_eq!(find(&Config::default(), ":p"), Some("pane"));
        assert_eq!(find(&Config::default(), ":d"), Some(PREFIX_TARGET));
        assert_eq!(find(&with("prefixes", r#"{":d":null}"#), ":d"), None);
        assert_eq!(find(&Config::default(), ":w"), Some(crate::worktree::PREFIX_TARGET));
        let moved = with("prefixes", r#"{":w":null,"gw":"worktree"}"#);
        assert_eq!((find(&moved, ":w"), find(&moved, "gw")), (None, Some(crate::worktree::PREFIX_TARGET)));
        assert_eq!(find(&Config::default(), ":cl"), Some("claude"));
        let c = with("prefixes", r#"{"@": null, "~": "history", ":cl": "nope", "a b": "tab", "\u001b": "tab", ">": "pane", "+": "history", "+h": "history"}"#);
        assert_eq!(find(&c, "@"), None);
        assert_eq!(find(&c, "~"), Some("history"));
        assert_eq!(find(&c, ":cl"), Some("claude"));
        assert_eq!(find(&c, "a b"), None);
        assert_eq!(find(&c, "\x1b"), None);
        assert_eq!(find(&c, ">"), Some("pane"));
        assert_eq!(find(&c, "+"), Some("history"));
        assert_eq!(find(&c, "+h"), Some("history"));
        assert_eq!(find(&with("prefixes", "5"), "$"), Some("tab"));
    }

    #[test]
    fn prefix_defaults_can_be_replaced_without_overriding_help() {
        let config = Config::from_values(pyjson::loads(
            r#"{"prefix_defaults":false,"prefixes":{"g":"agent","?":"tab","?x":"tab"},"show_prefix_hints":false}"#,
        ).unwrap().as_dict().unwrap());
        assert_eq!(config.prefixes, vec![("g".to_string(), "agent")]);
        assert!(!config.show_prefix_hints);
        assert!(Config::default().show_prefix_hints);
    }

    #[test]
    fn select_current_takes_only_true() {
        assert!(!Config::default().select_current);
        assert!(with("select_current", "true").select_current);
        for value in ["false", "\"true\"", "1", "null"] {
            assert!(!with("select_current", value).select_current, "select_current = {}", value);
        }
    }

    #[test]
    fn follow_new_sessions_takes_only_true() {
        assert!(!Config::default().follow_new_sessions);
        assert!(with("follow_new_sessions", "true").follow_new_sessions);
        for value in ["false", "\"true\"", "1", "null"] {
            assert!(!with("follow_new_sessions", value).follow_new_sessions, "follow_new_sessions = {}", value);
        }
    }

    #[test]
    fn the_action_scope_needs_the_action_rows() {
        let config = |text: &str| Config::from_values(pyjson::loads(text).unwrap().as_dict().unwrap());
        assert_eq!(config(r#"{"scope": "action"}"#).scope, "all");
        assert_eq!(config(r#"{"scope": "action", "actions": false}"#).scope, "all");
        assert_eq!(config(r#"{"scope": "action", "actions": true}"#).scope, "action");
    }

    #[test]
    fn actions_takes_only_true() {
        assert!(!Config::default().actions);
        assert!(with("actions", "true").actions);
        for value in ["false", "\"true\"", "1", "null"] {
            assert!(!with("actions", value).actions, "actions = {}", value);
        }
    }
}
