//! Optional Herdr Agent Icons Max vendor marks, compatible with herdr-radar.
//!
//! Codepoints: https://github.com/hhdebb/herdr-radar/blob/main/tools/codepoints.toml
//! The popup never installs fonts or changes terminal configuration.

use crate::pyjson::Value;
use crate::pyos;
use crate::pystr;
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread::JoinHandle;

pub const FAMILY: &str = "Herdr Agent Icons Max";
pub const VENDORS: &[&str] = &[
    "claude", "codex", "opencode", "omp", "cline", "mastracode", "kimi", "kilo", "maki", "pi",
    "hermes", "cursor", "copilot", "deepseek", "gemini", "gpt", "qwen", "grok", "agy", "kiro",
    "amp", "devin", "qodercli", "glm",
];

pub fn logo(index: usize) -> char {
    char::from_u32(0xE1A0 + index as u32).unwrap()
}

pub fn is_logo(c: char) -> bool {
    (0xE1A0..0xE1A0 + VENDORS.len() as u32).contains(&(c as u32))
}

thread_local! {
    static FONT: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Forget the cached answer, as `font_available.cache_clear()` did.
pub fn clear_font_cache() {
    FONT.with(|f| f.set(None));
}

fn env_or(name: &str) -> Option<String> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(|v| v.to_string_lossy().into_owned())
}

fn has_font_file(directory: &PathBuf) -> bool {
    let Ok(entries) = std::fs::read_dir(directory) else { return false };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        #[cfg(windows)]
        let name = name.to_lowercase();
        #[cfg(windows)]
        let (prefix, suffix) = ("herdragenticonsmax", ".ttf");
        #[cfg(not(windows))]
        let (prefix, suffix) = ("HerdrAgentIconsMax", ".ttf");
        if name.len() >= prefix.len() + suffix.len() && name.starts_with(prefix) && name.ends_with(suffix) {
            return true;
        }
    }
    false
}

fn detect() -> bool {
    let home = PathBuf::from(pyos::path_home());
    let directories: Vec<PathBuf> = if cfg!(target_os = "macos") {
        vec![home.join("Library/Fonts"), PathBuf::from("/Library/Fonts")]
    } else if cfg!(windows) {
        let local = env_or("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData/Local"));
        let system = env_or("SYSTEMROOT").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:/Windows"));
        vec![local.join("Microsoft/Windows/Fonts"), system.join("Fonts")]
    } else {
        let data = env_or("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
        vec![data.join("fonts"), home.join(".fonts")]
    };
    if directories.iter().any(has_font_file) {
        return true;
    }
    if cfg!(target_os = "linux") {
        if let Some(output) = crate::proc::run_capture(
            &["fc-match".into(), "--format".into(), "%{family}".into(), FAMILY.into()],
            1.0,
        ) {
            let text = String::from_utf8_lossy(&output.stdout);
            let families: Vec<&str> = text.split(',').map(pystr::strip).collect();
            return output.success && families.contains(&FAMILY);
        }
    }
    false
}

/// A detection already running on another thread, for the next caller.
static PREFETCH: Mutex<Option<JoinHandle<bool>>> = Mutex::new(None);

/// Start detecting now, while the caller does other startup work.
///
/// `fc-match` costs several milliseconds and nothing it reads depends on
/// what happens meanwhile, so the popup overlaps it with the snapshot fetch.
/// The answer is the same one `font_available` would have computed.
pub fn prefetch() {
    let handle = std::thread::spawn(detect);
    if let Ok(mut slot) = PREFETCH.lock() {
        *slot = Some(handle);
    }
}

fn prefetched() -> Option<bool> {
    let handle = PREFETCH.lock().ok()?.take()?;
    handle.join().ok()
}

/// Best-effort local detection, once per popup; remote fonts need opt-in.
pub fn font_available() -> bool {
    FONT.with(|f| {
        if let Some(known) = f.get() {
            return known;
        }
        let found = prefetched().unwrap_or_else(detect);
        f.set(Some(found));
        found
    })
}

pub fn enabled(mode: &Value) -> bool {
    match mode.as_str() {
        Some("font") => true,
        Some("auto") => font_available(),
        _ => false,
    }
}

/// The agent kind as the icon and color tables know it.
pub fn agent_kind(agent: &str) -> String {
    let lowered = pystr::lower(pystr::strip(agent));
    let mut kind = lowered.split(':').next().unwrap_or("").to_string();
    if kind.ends_with(" code") {
        kind.truncate(kind.len() - 5);
    }
    kind
}

/// Which leading row-kind icons to draw (`"icons"` in the config).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconSet {
    #[default]
    None,
    Unicode,
    Nerd,
}

impl IconSet {
    /// Unknown values fall back to the default, `unicode`.
    pub fn from_config(mode: &Value) -> IconSet {
        match mode.as_str().map(|m| pystr::lower(pystr::strip(m))).as_deref() {
            Some("none") => IconSet::None,
            Some("nerd") => IconSet::Nerd,
            _ => IconSet::Unicode,
        }
    }
}

/// What a row is, as far as its leading icon cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Workspace,
    Tab,
    Pane,
    Agent,
    Folder,
    Repo,
    Chat,
    Action,
    Worktree,
    New,
    Clock,
    Sort,
    Move,
    Jump,
    Back,
    Search,
    Open,
    Help,
    Shell,
    Attention,
}

pub const ROLES: [Role; 20] = [
    Role::Workspace, Role::Tab, Role::Pane, Role::Agent, Role::Folder,
    Role::Repo, Role::Chat, Role::Action, Role::Worktree, Role::New,
    Role::Clock, Role::Sort, Role::Move, Role::Jump, Role::Back,
    Role::Search, Role::Open, Role::Help, Role::Shell, Role::Attention,
];

/// An item kind's role; unknown kinds get no icon.
pub fn role_for_kind(kind: &str) -> Option<Role> {
    Some(match kind {
        "space" => Role::Workspace,
        "tab" => Role::Tab,
        "pane" => Role::Pane,
        "agent" => Role::Agent,
        "history" => Role::Chat,
        "action" => Role::Action,
        _ => return None,
    })
}

/// The icon for a footer hint, by its key, else by the scope it names.
pub fn hint_role(key: &str, label: &str) -> Option<Role> {
    Some(match key {
        "↑↓" => Role::Move,
        "⏎" => Role::Jump,
        "sort" => Role::Sort,
        "in:" | "^f" => Role::Folder,
        "agent:" => Role::Agent,
        "since:" => Role::Clock,
        "open:" => Role::Open,
        "esc" => Role::Back,
        "/" => Role::Search,
        "?" => Role::Help,
        _ => match label {
            "agents" | "copilot" | "claude" | "codex" | "agy" => Role::Agent,
            "panes" => Role::Pane,
            "tabs" => Role::Tab,
            "workspaces" => Role::Workspace,
            "shells" => Role::Shell,
            "needs you" => Role::Attention,
            "chats" => Role::Chat,
            "actions" => Role::Action,
            "new" => Role::New,
            "worktrees" => Role::Worktree,
            _ => return None,
        },
    })
}

/// Cells an icon column takes: the glyph and one space, so titles align.
pub const CELL_WIDTH: isize = 2;

/// The icon column for an agent: its own mark with a Nerd Font, else the generic agent icon.
pub fn agent_cell(set: IconSet, agent: &str) -> &'static str {
    match (set, agent) {
        (IconSet::Nerd, "copilot") => "\u{ec1e} ",
        (IconSet::Nerd, "claude") => "\u{f51b} ",
        (IconSet::Nerd, "codex") => "\u{f0169} ",
        _ => cell(set, Role::Agent),
    }
}

/// The icon column for a row: one single-cell glyph plus a space, or nothing.
pub fn cell(set: IconSet, role: Role) -> &'static str {
    match set {
        IconSet::None => "",
        IconSet::Unicode => match role {
            Role::Workspace => "▣ ",
            Role::Tab => "▭ ",
            Role::Pane => "▢ ",
            Role::Agent => "✦ ",
            Role::Folder => "⌂ ",
            Role::Repo => "⎇ ",
            Role::Chat => "☰ ",
            Role::Action => "⌘ ",
            Role::Worktree => "⑂ ",
            Role::New => "✚ ",
            Role::Clock => "◷ ",
            Role::Sort => "⇅ ",
            Role::Move => "⇕ ",
            Role::Jump => "➤ ",
            Role::Back => "↶ ",
            Role::Search => "⌕ ",
            Role::Open => "↗ ",
            Role::Help => "? ",
            Role::Shell => "❯ ",
            Role::Attention => "⚑ ",
        },
        IconSet::Nerd => match role {
            Role::Workspace => "\u{f0a1d} ",
            Role::Tab => "\u{f04e9} ",
            Role::Pane => "\u{ebc8} ",
            Role::Agent => "\u{f167a} ",
            Role::Folder => "\u{f0256} ",
            Role::Repo => "\u{f062c} ",
            Role::Chat => "\u{f036a} ",
            Role::Action => "\u{f08bb} ",
            Role::Worktree => "\u{ef81} ",
            Role::New => "\u{f0415} ",
            Role::Clock => "\u{f017} ",
            Role::Sort => "\u{f0dc} ",
            Role::Move => "\u{f07d} ",
            Role::Jump => "\u{f061} ",
            Role::Back => "\u{f112} ",
            Role::Search => "\u{f002} ",
            Role::Open => "\u{f08e} ",
            Role::Help => "\u{f059} ",
            Role::Shell => "\u{f018d} ",
            Role::Attention => "\u{f071} ",
        },
    }
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::Workspace => "workspace",
            Role::Tab => "tab",
            Role::Pane => "pane",
            Role::Agent => "agent",
            Role::Folder => "folder",
            Role::Repo => "repo",
            Role::Chat => "chat",
            Role::Action => "action",
            Role::Worktree => "worktree",
            Role::New => "new",
            Role::Clock => "age / since",
            Role::Sort => "sort",
            Role::Move => "move",
            Role::Jump => "jump / resume",
            Role::Back => "back",
            Role::Search => "search",
            Role::Open => "open filter",
            Role::Help => "help",
            Role::Shell => "shells",
            Role::Attention => "needs you",
        }
    }
}

/// Every glyph a row can show, as (color role, glyph, label), for the help legend.
pub fn legend(set: IconSet, agent_logos: bool, symbols: bool) -> Vec<(&'static str, String, String)> {
    let mut entries: Vec<(&'static str, String, String)> = ROLES
        .iter()
        .map(|r| ("unknown", cell(set, *r).trim_end().to_string(), r.label().to_string()))
        .filter(|(_, glyph, _)| !glyph.is_empty())
        .collect();
    if agent_logos {
        entries.extend(VENDORS.iter().enumerate().map(|(i, v)| ("accent", logo(i).to_string(), v.to_string())));
    }
    for status in ["idle", "working", "blocked", "done", "unknown"] {
        entries.push((crate::render::status_role(status), theme_status_glyph(symbols, status).to_string(), status.to_string()));
    }
    entries
}

/// The legend packed into columns, at most `height` rows of `width` cells.
pub fn legend_rows(theme: &crate::theme::Theme, width: isize, height: usize) -> Vec<String> {
    let entries = legend(theme.icon_set, theme.agent_icons, theme.status_symbols);
    let cell_width = entries.iter().map(|(_, _, l)| crate::textutil::display_width(l)).max().unwrap_or(0) as isize + 5;
    if width < cell_width {
        return Vec::new();
    }
    let per_row = (width / cell_width) as usize;
    entries
        .chunks(per_row)
        .take(height)
        .map(|chunk| {
            let segments: Vec<crate::render::Segment> = chunk
                .iter()
                .flat_map(|(role, glyph, label)| {
                    let pad = " ".repeat((cell_width as usize).saturating_sub(4 + crate::textutil::display_width(label)));
                    [
                        crate::render::Segment::new(role, format!("  {glyph}")),
                        crate::render::Segment::new("muted", format!(" {label}{pad}")),
                    ]
                })
                .collect();
            crate::render::segments_to_text(theme, &segments, "")
        })
        .collect()
}

use crate::theme::status_glyph as theme_status_glyph;

/// `"status_symbols"`: `auto` (default), `dots` or `symbols`; `auto` follows Herdr's `[ui] status_indicators`.
pub fn status_symbols(mode: &Value) -> bool {
    match mode.as_str().map(|m| pystr::lower(pystr::strip(m))).as_deref() {
        Some("symbols") => true,
        Some("dots") => false,
        _ => herdr_uses_symbols(&std::fs::read_to_string(crate::settings::herdr_config_path()).unwrap_or_default()),
    }
}

/// Herdr's default is color dots; anything naming symbols turns them on.
fn herdr_uses_symbols(config: &str) -> bool {
    let mut in_ui = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_ui = line == "[ui]";
        } else if in_ui && !line.starts_with('#') {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim() == "status_indicators" {
                    let value = value.trim().trim_matches('"').to_lowercase();
                    return value.contains("symbol") || value.contains("distinct");
                }
            }
        }
    }
    false
}

pub fn logo_for(agent: Option<&str>) -> Option<char> {
    let kind = agent_kind(agent.unwrap_or(""));
    let kind = match kind.as_str() {
        "cursor-agent" => "cursor",
        "open-code" => "opencode",
        other => other,
    };
    VENDORS.iter().position(|v| *v == kind).map(logo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::items::{Item, ItemInit, KIND_AGENT};
    use crate::render::{render_row, Row};
    use crate::textutil::{strip_ansi, visible_width};
    use crate::theme::Theme;
    use std::collections::BTreeMap;

    fn s(text: &str) -> Value {
        Value::Str(text.into())
    }

    fn agent_item(agent: &str, agent_name: Option<&str>) -> Item {
        Item::new(ItemInit {
            kind: KIND_AGENT,
            key: "agent:1".into(),
            title: "Fix search".into(),
            detail: String::new(),
            subtitle: String::new(),
            workspace_id: String::new(),
            workspace_label: String::new(),
            tab_id: None,
            pane_id: None,
            agent: Some(agent.into()),
            agent_name: agent_name.map(Into::into),
            status: "none".into(),
            tab_number: None,
            focused: false,
            extra_terms: Vec::new(),
        })
    }

    fn row(field_positions: BTreeMap<usize, Vec<usize>>) -> Row {
        Row { item: 0, positions: Vec::new(), field_positions, tree: crate::render::Tree::None }
    }

    #[test]
    fn icon_cells_are_one_glyph_plus_a_space() {
        use crate::textutil::display_width;
        for set in [IconSet::Unicode, IconSet::Nerd] {
            for role in ROLES {
                let cell = cell(set, role);
                assert_eq!(display_width(cell) as isize, CELL_WIDTH, "{set:?} {role:?}");
                assert_eq!(cell.chars().count(), 2);
                assert!(cell.ends_with(' ') && !is_logo(cell.chars().next().unwrap()));
            }
        }
        assert!(ROLES.iter().all(|r| cell(IconSet::None, *r).is_empty()));
    }

    #[test]
    fn icons_config_values() {
        assert_eq!(IconSet::from_config(&s("none")), IconSet::None);
        assert_eq!(IconSet::from_config(&s("Nerd")), IconSet::Nerd);
        assert_eq!(IconSet::from_config(&s("unicode")), IconSet::Unicode);
        assert_eq!(IconSet::from_config(&s("bogus")), IconSet::Unicode);
    }

    #[test]
    fn leading_icons_keep_rows_at_width_and_align_titles() {
        let item = agent_item("codex", Some("helper"));
        let mut theme = Theme::new(None, Some(&s("237")), None);
        theme.agent_icons = true;
        for set in [IconSet::None, IconSet::Unicode, IconSet::Nerd] {
            theme.icon_set = set;
            for width in 1..=120 {
                for selected in [true, false] {
                    let rendered = render_row(&theme, &item, &row(BTreeMap::new()), width, selected, true, Some(30.0));
                    assert_eq!(visible_width(&rendered) as isize, width, "{set:?} {width}");
                }
            }
        }
        let title_column = |set| {
            let mut theme = theme.clone();
            theme.icon_set = set;
            let plain = strip_ansi(&render_row(&theme, &item, &row(BTreeMap::new()), 80, false, true, None));
            plain.chars().take_while(|c| *c != 'F').count()
        };
        assert_eq!(title_column(IconSet::Unicode), title_column(IconSet::None) + CELL_WIDTH as usize);
        assert_eq!(title_column(IconSet::Nerd), title_column(IconSet::Unicode));
        theme.icon_set = IconSet::Unicode;
        let narrow = strip_ansi(&render_row(&theme, &item, &row(BTreeMap::new()), 10, false, true, None));
        assert!(!narrow.contains('✦'), "{narrow:?}");
    }

    #[test]
    fn heading_rows_and_long_titles_keep_width_with_icons() {
        let mut item = agent_item("codex", Some("helper"));
        item.title = "a very long title \u{4e2d}\u{6587} that must be cut with an ellipsis".into();
        let mut theme = Theme::new(None, Some(&s("237")), None);
        theme.icon_set = IconSet::Unicode;
        for tree in [crate::render::Tree::Header, crate::render::Tree::Branch, crate::render::Tree::Last] {
            let r = Row { item: 0, positions: vec![0, 2, 40], field_positions: BTreeMap::new(), tree };
            for width in 4..100 {
                let rendered = render_row(&theme, &item, &r, width, width % 2 == 0, true, Some(5.0));
                assert_eq!(visible_width(&rendered) as isize, width, "{tree:?} {width}");
            }
        }
    }

    #[test]
    fn legend_lists_every_glyph_of_the_active_set_within_width() {
        for set in [IconSet::None, IconSet::Unicode, IconSet::Nerd] {
            let entries = legend(set, false, true);
            let labels: Vec<&str> = entries.iter().map(|(_, _, l)| l.as_str()).collect();
            for status in ["idle", "working", "blocked", "done"] {
                assert!(labels.contains(&status));
            }
            for role in ROLES {
                assert_eq!(labels.contains(&role.label()), set != IconSet::None, "{set:?} {role:?}");
                if set != IconSet::None {
                    let glyph = &entries.iter().find(|(_, _, l)| l == role.label()).unwrap().1;
                    assert_eq!(glyph.as_str(), cell(set, role).trim_end());
                }
            }
            let mut theme = Theme::new(None, None, None);
            theme.icon_set = set;
            theme.agent_icons = true;
            for width in [10, 30, 60, 100] {
                let rows = legend_rows(&theme, width, 100);
                assert!(rows.iter().all(|r| visible_width(r) as isize <= width), "{set:?} {width}");
                if width >= 30 {
                    assert!(strip_ansi(&rows.join("\n")).contains("blocked"));
                }
            }
        }
    }

    #[test]
    fn column_and_footer_icons_respect_set_and_width() {
        use crate::render::render_footer;
        let mut item = agent_item("codex", None);
        item.subtitle = "/home/me/project".into();
        let mut theme = Theme::new(None, None, None);
        let hints = [("↑↓", "move"), ("⏎", "jump"), ("sort", "date"), ("in:", "folder"), ("since:", "2h"), ("esc", "back")];
        theme.icon_set = IconSet::Unicode;
        let wide = strip_ansi(&render_row(&theme, &item, &row(BTreeMap::new()), 90, false, true, Some(30.0)));
        assert!(wide.contains(" ⌂ project") && wide.contains(" ✦ Codex") && wide.contains('◷'), "{wide:?}");
        theme.icon_set = IconSet::None;
        let plain = strip_ansi(&render_row(&theme, &item, &row(BTreeMap::new()), 90, false, true, Some(30.0)));
        assert!(plain.contains("  project") && !plain.contains('◷'));
        for set in [IconSet::None, IconSet::Unicode, IconSet::Nerd] {
            theme.icon_set = set;
            for width in 1..120 {
                let row_text = render_row(&theme, &item, &row(BTreeMap::new()), width, false, true, Some(30.0));
                assert_eq!(visible_width(&row_text) as isize, width, "{set:?} {width}");
                let footer = render_footer(&theme, width, &hints, "3/42");
                assert!(visible_width(&footer) as isize <= width.max(4), "{set:?} {width}");
            }
        }
        theme.icon_set = IconSet::Unicode;
        let footer = strip_ansi(&render_footer(&theme, 100, &hints, "3/42"));
        assert!(footer.contains("⇕ ↑↓ move") && footer.contains("◷ since: 2h"), "{footer:?}");
    }

    #[test]
    fn status_style_follows_herdr_unless_forced() {
        assert!(!herdr_uses_symbols(""));
        assert!(!herdr_uses_symbols("[ui]\n# status_indicators = \"symbols\"\n"));
        assert!(!herdr_uses_symbols("[ui]\nstatus_indicators = \"dots\"\n"));
        assert!(herdr_uses_symbols("[keys]\nx = 1\n[ui]\nstatus_indicators = \"symbols\"\n"));
        assert!(!herdr_uses_symbols("[sidebar]\nstatus_indicators = \"symbols\"\n"));
        assert!(status_symbols(&s("symbols")) && !status_symbols(&s("dots")));
        assert_eq!(crate::theme::status_glyph(false, "idle"), "○");
        assert_eq!(crate::theme::status_glyph(false, "working"), "●");
        assert_eq!(crate::theme::status_glyph(true, "blocked"), "×");
    }

    #[test]
    fn status_sits_in_the_left_gutter_and_rows_keep_width() {
        let mut item = agent_item("codex", None);
        let mut theme = Theme::new(None, None, None);
        theme.icon_set = IconSet::Unicode;
        for status in ["blocked", "working", "done", "idle", "none"] {
            item.status = status.into();
            for width in 1..120 {
                let plain = strip_ansi(&render_row(&theme, &item, &row(BTreeMap::new()), width, false, true, None));
                assert_eq!(visible_width(&plain) as isize, width, "{status} {width}");
                if width >= 40 {
                    assert!(plain.starts_with(&format!(" {}", theme.status_glyph(status))), "{plain:?}");
                    assert!(!plain.contains(" - ● ") && !plain.contains(" - ○ "), "{plain:?}");
                }
            }
        }
    }

    #[test]
    fn auto_falls_back_without_font() {
        // The detection result is cached per thread; seed it instead of
        // probing this machine's fonts.
        FONT.with(|f| f.set(Some(false)));
        assert!(!enabled(&s("auto")));
        assert!(enabled(&s("font")));
        FONT.with(|f| f.set(Some(true)));
        assert!(enabled(&s("auto")));
        assert!(!enabled(&s("none")));
        assert!(!enabled(&s("invalid")));
        clear_font_cache();
    }

    #[test]
    fn aliases_and_unknown_agents() {
        assert_eq!(logo_for(Some("Codex")), Some('\u{e1a1}'));
        assert_eq!(logo_for(Some("Claude Code")), Some('\u{e1a0}'));
        assert_eq!(logo_for(Some("cursor-agent")), logo_for(Some("cursor")));
        assert_eq!(logo_for(Some("open-code")), logo_for(Some("opencode")));
        assert_eq!(logo_for(Some("codex:model")), logo_for(Some("codex")));
        assert_eq!(logo_for(Some("unrecognised")), None);
        assert_eq!(logo_for(None), None);
    }

    #[test]
    fn logos_preserve_width_and_name_highlights() {
        let item = agent_item("codex", Some("helper"));
        let helper = item.fields.iter().position(|f| f == "helper").unwrap();
        let row = row(BTreeMap::from([(helper, vec![0, 1])]));
        let mut theme = Theme::new(None, Some(&s("237")), None);
        theme.agent_icons = true;
        for width in [24, 46, 80, 120] {
            for selected in [true, false] {
                let rendered = render_row(&theme, &item, &row, width, selected, true, None);
                assert_eq!(visible_width(&rendered) as isize, width);
            }
        }
        let rendered = render_row(&theme, &item, &row, 80, true, true, None);
        assert!(strip_ansi(&rendered).contains("  \u{e1a1} @helper"));
        assert!(strip_ansi(&rendered).contains("@helper"));
        assert!(rendered.contains("\x1b[4m"));
        theme.agent_icons = false;
        let plain = strip_ansi(&render_row(&theme, &item, &row, 80, false, true, None));
        assert!(!plain.contains('\u{e1a1}'));
        assert!(plain.contains("@helper"));
    }

    #[test]
    fn logo_replaces_vendor_label_in_the_agent_column() {
        let mut theme = Theme::new(None, None, None);
        theme.agent_icons = true;
        for agent in ["codex", "claude", "pi", "grok", "kimi", "unrecognised"] {
            let item = agent_item(agent, None);
            for width in [24, 80] {
                let plain = strip_ansi(&render_row(&theme, &item, &row(BTreeMap::new()), width, false, true, None));
                assert_eq!(visible_width(&plain) as isize, width);
                if width == 24 {
                    assert!(!plain.chars().any(is_logo));
                } else if let Some(logo) = logo_for(Some(agent)) {
                    assert!(plain.contains(&format!("  {logo}")), "{:?}", plain);
                    assert!(!plain.contains(agent), "{:?}", plain);
                } else {
                    assert!(plain.contains(&crate::render::capitalize(agent)));
                }
            }
        }
        theme.agent_icons = false;
        let item = agent_item("codex", None);
        assert!(strip_ansi(&render_row(&theme, &item, &row(BTreeMap::new()), 80, false, true, None)).contains("Codex"));
    }
}
