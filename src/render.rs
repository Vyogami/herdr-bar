//! Compose the bar's rows.
//!
//! Everything is drawn as full rows into the popup's inner area: Herdr already
//! draws the popup border, so the bar stays borderless and full-bleed. Rows
//! are composed as (role, text) segments, measured in display columns, and
//! only then turned into escape sequences -- which keeps truncation honest for
//! CJK and emoji.

use crate::age::format_age;
use crate::icons;
use crate::items::{Item, KIND_ACTION, KIND_SPACE};
use crate::pyos;
use crate::pystr;
use crate::textutil::{display_width, pad, truncate, truncate_middle, window_positions};
use crate::theme::{Theme, BOLD, RESET, UNDERLINE};
use std::collections::BTreeMap;

pub const PROMPT: &str = "❯";
pub const SELECTED_BAR: &str = "▌";
pub const SCROLL_TRACK: &str = "│";
pub const SCROLL_THUMB: &str = "┃";
pub const SEPARATOR: &str = " │ ";

/// Cells between row columns.
const COLUMN_GAP: isize = 2;
/// The age text, right-aligned: `2h04m`, `3d`.
const AGE_WIDTH: isize = 5;

pub const DETAIL_SEP: &str = " — ";
pub const MIN_DETAIL: isize = 6;
pub const MIN_LIST: isize = 46;
pub const PREVIEW_MIN: isize = 28;
pub const PREVIEW_MAX: isize = 56;

/// Where a row sits in the `"layout": "tree"` list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tree {
    /// The flat list, or a row outside any workspace.
    #[default]
    None,
    /// A workspace heading its group.
    Header,
    Collapsed,
    /// A row inside a workspace, with more after it.
    Branch,
    /// The last row inside a workspace.
    Last,
}

impl Tree {
    pub fn is_header(self) -> bool {
        matches!(self, Self::Header | Self::Collapsed)
    }
}

pub const TREE_BRANCH: &str = "├─ ";
pub const TREE_LAST: &str = "└─ ";

/// An item plus where the query landed in it.
#[derive(Clone, Debug)]
pub struct Row {
    pub item: usize,
    pub positions: Vec<usize>,
    pub field_positions: BTreeMap<usize, Vec<usize>>,
    pub tree: Tree,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub list_top: isize,
    pub list_height: isize,
    pub rules: bool,
    pub footer: bool,
    pub inner_width: isize,
    pub list_width: isize,
    pub preview_width: isize,
}

pub fn compute_layout(width: isize, height: isize, preview: bool) -> Layout {
    let rules = height >= 8;
    let footer = height >= 6;
    let list_top = if rules { 2 } else { 1 };
    let chrome = list_top + if rules && footer { 2 } else if footer { 1 } else { 0 };
    let list_height = (height - chrome).max(1);
    let inner = (width - 2).max(1);
    let mut preview_width = 0;
    let mut list_width = inner;
    let separator = pystr::len(SEPARATOR) as isize;
    if preview && inner >= PREVIEW_MIN + MIN_LIST + separator {
        preview_width = PREVIEW_MAX.min(PREVIEW_MIN.max(inner / 3));
        list_width = inner - preview_width - separator;
    }
    Layout { list_top, list_height, rules, footer, inner_width: inner, list_width, preview_width }
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub role: &'static str,
    pub text: String,
    pub bold: bool,
    pub underline: bool,
}

impl Segment {
    pub fn new(role: &'static str, text: impl Into<String>) -> Segment {
        Segment { role, text: text.into(), bold: false, underline: false }
    }

    pub fn bold(role: &'static str, text: impl Into<String>, bold: bool) -> Segment {
        Segment { role, text: text.into(), bold, underline: false }
    }
}

pub fn segments_to_text(theme: &Theme, segments: &[Segment], background: &str) -> String {
    let mut out = String::new();
    for segment in segments {
        if segment.text.is_empty() {
            continue;
        }
        let color = if segment.role.is_empty() { "" } else { theme.fg(segment.role) };
        if color.is_empty() && !segment.bold && !segment.underline {
            out.push_str(&segment.text);
            continue;
        }
        if segment.bold {
            out.push_str(BOLD);
        }
        if segment.underline {
            out.push_str(UNDERLINE);
        }
        out.push_str(color);
        out.push_str(&segment.text);
        out.push_str(RESET);
        out.push_str(background);
    }
    out
}

fn highlighted_label(theme: &Theme, text: &str) -> String {
    segments_to_text(theme, &[Segment::bold("accent", text, true)], "")
}

fn plain_width(segments: &[Segment]) -> isize {
    segments.iter().map(|s| display_width(&s.text) as isize).sum()
}

fn highlight(text: &str, positions: &[usize], base_role: &'static str, bold: bool) -> Vec<Segment> {
    if positions.is_empty() {
        return vec![Segment::bold(base_role, text, bold)];
    }
    let mut segments = Vec::new();
    let mut run = String::new();
    let mut run_marked = false;
    let flush = |segments: &mut Vec<Segment>, run: &str, marked: bool| {
        if run.is_empty() {
            return;
        }
        segments.push(Segment {
            role: if marked { "match" } else { base_role },
            text: run.to_string(),
            bold: bold || marked,
            underline: marked,
        });
    };
    for (index, c) in text.chars().enumerate() {
        let marked = positions.contains(&index);
        if marked != run_marked && !run.is_empty() {
            flush(&mut segments, &run, run_marked);
            run.clear();
        }
        run_marked = marked;
        run.push(c);
    }
    flush(&mut segments, &run, run_marked);
    segments
}

/// The row's place: a workspace name, or the last segment of its path, with
/// its offset inside item.subtitle.
fn context_label(item: &Item) -> (String, isize) {
    if item.kind == KIND_SPACE {
        return (item.subtitle.clone(), 0);
    }
    if !item.subtitle.is_empty() {
        let stripped = item.subtitle.trim_end_matches(std::path::is_separator);
        if stripped.is_empty() {
            return (item.subtitle[..1].to_string(), 0);
        }
        let base = pyos::basename(stripped);
        if !base.is_empty() {
            return (base.to_string(), pystr::len(stripped) as isize - pystr::len(base) as isize);
        }
    }
    (String::new(), 0)
}

fn field_marks(item: &Item, row: &Row, text: &str, offset: isize) -> Vec<isize> {
    if text.is_empty() || row.field_positions.is_empty() {
        return Vec::new();
    }
    let Some(index) = item.fields.iter().position(|f| f == text) else { return Vec::new() };
    let Some(marks) = row.field_positions.get(&index) else { return Vec::new() };
    if marks.is_empty() {
        return Vec::new();
    }
    marks.iter().map(|&m| m as isize + offset).filter(|&m| offset == 0 || m >= 0).collect()
}

pub fn agent_role(agent: Option<&str>) -> &'static str {
    let Some(agent) = agent.filter(|a| !a.is_empty()) else { return "muted" };
    match icons::agent_kind(agent).as_str() {
        "claude" => "agent_claude",
        "codex" => "agent_codex",
        "kimi" => "agent_kimi",
        "pi" => "agent_pi",
        "grok" => "agent_grok",
        "gemini" => "agent_gemini",
        "cursor" | "cursor-agent" => "agent_cursor",
        "opencode" | "open-code" => "agent_opencode",
        "agy" => "agent_agy",
        _ => "muted",
    }
}

pub fn status_role(status: &str) -> &'static str {
    match status {
        "blocked" => "blocked",
        "working" => "working",
        "done" => "done",
        "idle" => "idle",
        _ => "unknown",
    }
}

pub fn render_row(
    theme: &Theme,
    item: &Item,
    row: &Row,
    width: isize,
    selected: bool,
    list_focus: bool,
    age: Option<f64>,
) -> String {
    if width <= 0 {
        return String::new();
    }
    if width <= 3 {
        return pad(&theme.paint(status_role(&item.status), theme.status_glyph(&item.status)), width);
    }
    let active = selected && list_focus;
    let background = if active { theme.selection_bg.as_str() } else { "" };
    let bar = if selected { Segment::new(if active { "accent" } else { "muted" }, SELECTED_BAR) } else { Segment::new("", " ") };
    let mut segments = vec![bar, Segment::new(status_role(&item.status), theme.status_glyph(&item.status)), Segment::new("", " ")];
    // Columns are fixed from the right edge, so they line up whatever a row holds.
    let icon_width = if theme.icon_set == icons::IconSet::None { 0 } else { icons::CELL_WIDTH };
    let age_width = if width >= 32 { icon_width + AGE_WIDTH } else { 0 };
    let room = width - age_width - COLUMN_GAP - 3 - 19;
    let folder_width = if room >= 10 { (room / 3).clamp(4, 20) } else { 0 };
    let agent_width = if room >= 18 { (room / 3).clamp(4, 16) } else { 0 };
    let mut edge = width;
    let mut column = |text_width: isize| -> isize {
        if text_width == 0 {
            return edge;
        }
        edge -= text_width;
        let start = edge;
        edge -= COLUMN_GAP;
        start
    };
    let age_start = column(age_width);
    // Agent logos take the icon cell, even with icons off.
    let agent_icon_width = if theme.agent_icons { icons::CELL_WIDTH } else { icon_width };
    let agent_start = column(if agent_width > 0 { agent_icon_width + agent_width } else { 0 });
    let folder_start = column(if folder_width > 0 { icon_width + folder_width } else { 0 });
    let title_end = edge;
    let branch = match row.tree {
        Tree::Branch => TREE_BRANCH,
        Tree::Last => TREE_LAST,
        Tree::Collapsed => "▸ ",
        _ => "",
    };
    if title_end >= 6 {
        segments.push(Segment::new("unknown", branch));
    }
    let role = if row.tree.is_header() { Some(icons::Role::Workspace) } else { icons::role_for_kind(item.kind) };
    if let Some(cell) = role.map(|r| icons::cell(theme.icon_set, r)).filter(|c| !c.is_empty()) {
        if title_end - plain_width(&segments) >= icons::CELL_WIDTH + 6 {
            segments.push(Segment::new("unknown", cell));
        }
    }
    let title = item.title.strip_suffix(" - GitHub Copilot")
        .or_else(|| item.title.strip_suffix(" - GitHub"))
        .filter(|title| !title.is_empty()).unwrap_or(&item.title);
    let marks: Vec<usize> = row.positions.iter().copied().filter(|&p| p < pystr::len(title)).collect();
    let (title, marks, _) = window_positions(title, title_end - plain_width(&segments), &marks);
    let title_role = if active { "accent" } else if row.tree.is_header() { "muted" } else { "text" };
    segments.extend(highlight(&title, &marks, title_role, active || row.tree.is_header()));

    if folder_width > 0 {
        let (folder, start) = context_label(item);
        if !folder.is_empty() {
            start_column(&mut segments, folder_start, icons::cell(theme.icon_set, icons::Role::Folder));
            let marks = field_marks(item, row, &item.subtitle, -start);
            segments.extend(column_text("muted", &folder, folder_width, &marks));
        }
    }
    if let Some(agent) = item.agent.as_deref().filter(|a| agent_width > 0 && !a.is_empty()) {
        let role = agent_role(Some(agent));
        let logo = if theme.agent_icons { icons::logo_for(Some(agent)) } else { None };
        let icon = logo.map(|logo| format!("{logo} ")).unwrap_or_else(|| icons::agent_cell(theme.icon_set, agent).into());
        start_column(&mut segments, agent_start, "");
        segments.push(Segment::new(if logo.is_some() { role } else { "unknown" }, icon));
        let text_start = agent_start + agent_icon_width;
        segments.push(Segment::new("", " ".repeat((text_start - plain_width(&segments)).max(0) as usize)));
        let room = text_start + agent_width - plain_width(&segments);
        match item.agent_name.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => segments.extend(column_text(role, &format!("@{name}"), room, &field_marks(item, row, name, 1))),
            None if logo.is_none() => segments.extend(column_text(role, &capitalize(agent), room, &field_marks(item, row, agent, 0))),
            None => {}
        }
    }
    let label = match (item.last_used, age) {
        (Some(used), _) => crate::history::ago(used, std::time::SystemTime::now()),
        (None, Some(age)) => format_age(age),
        _ => String::new(),
    };
    if age_width > 0 && !label.is_empty() {
        start_column(&mut segments, age_start, icons::cell(theme.icon_set, icons::Role::Clock));
        let label = truncate(&label, AGE_WIDTH);
        segments.push(Segment::new("muted", format!("{label:>w$}", w = AGE_WIDTH as usize)));
    }

    finish_row(theme, &segments, width, background)
}

/// Pad to a column's start, then draw its icon cell.
fn start_column(segments: &mut Vec<Segment>, start: isize, icon: &str) {
    let gap = start - plain_width(segments);
    segments.push(Segment::new("", " ".repeat(gap.max(0) as usize)));
    segments.push(Segment::new("unknown", icon));
}

fn column_text(role: &'static str, text: &str, width: isize, marks: &[isize]) -> Vec<Segment> {
    let marks: Vec<usize> = marks.iter().filter(|&&m| 0 <= m && m < pystr::len(text) as isize).map(|&m| m as usize).collect();
    let (text, marks, _) = window_positions(text, width, &marks);
    highlight(&text, &marks, role, false)
}

fn slice(text: &str, start: usize, stop: usize) -> String {
    text.chars().skip(start).take(stop.saturating_sub(start)).collect()
}

pub fn render_input(
    theme: &Theme,
    query: &str,
    cursor: usize,
    width: isize,
    placeholder: &str,
    chip: &str,
    prompt_text: &str,
) -> String {
    render_prompt(theme, query, cursor, width, placeholder, chip, (prompt_text, true))
}

pub fn render_search_input(
    theme: &Theme,
    query: &str,
    cursor: usize,
    width: isize,
    placeholder: &str,
    chip: &str,
    focused: bool,
) -> String {
    render_prompt(theme, query, cursor, width, placeholder, chip, (PROMPT, focused))
}

fn render_prompt(
    theme: &Theme,
    query: &str,
    cursor: usize,
    width: isize,
    placeholder: &str,
    chip: &str,
    (prompt_text, focused): (&str, bool),
) -> String {
    let mut chip_text = String::new();
    let mut chip_width = 0;
    let prompt_width = display_width(prompt_text) as isize + 1;
    let field_needed = if query.is_empty() { display_width(placeholder) + 2 } else { display_width(query) + 1 };
    if !chip.is_empty() && width >= (display_width(chip) + field_needed) as isize + prompt_width + 2 {
        chip_text = format!(" {} ", chip);
        chip_width = display_width(&chip_text) as isize;
    }
    let field_width = (width - prompt_width - chip_width).max(1);
    let role = if focused { "accent" } else { "muted" };
    let prompt = theme.paint_bold(role, &format!("{prompt_text} "), focused);

    let mut rendered;
    let used;
    if !focused {
        let text = if query.is_empty() {
            format!(" {}", truncate(placeholder, (field_width - 2).max(0)))
        } else {
            truncate(query, field_width)
        };
        used = prompt_width + display_width(&text) as isize;
        rendered = format!("{prompt}{}", theme.paint(if query.is_empty() { "muted" } else { "text" }, &text));
    } else if !query.is_empty() {
        let visible = truncate(query, field_width);
        let length = pystr::len(&visible);
        let cursor_index = cursor.min(length);
        let before = slice(&visible, 0, cursor_index);
        let under = if cursor_index < length { slice(&visible, cursor_index, cursor_index + 1) } else { " ".into() };
        let after = if cursor_index < length { slice(&visible, cursor_index + 1, length) } else { String::new() };
        rendered = format!(
            "{}{}\x1b[7m{}\x1b[27m{}",
            prompt,
            segments_to_text(theme, &[Segment::new("text", before.clone())], ""),
            under,
            segments_to_text(theme, &[Segment::new("text", after.clone())], "")
        );
        used = prompt_width
            + display_width(&before) as isize
            + display_width(&under) as isize
            + display_width(&after) as isize;
    } else {
        let hint = truncate(placeholder, (field_width - 2).max(0));
        rendered =
            format!("{}\x1b[7m \x1b[27m{}", prompt, segments_to_text(theme, &[Segment::new("unknown", hint.clone())], ""));
        used = prompt_width + 1 + display_width(&hint) as isize;
    }
    if !chip_text.is_empty() {
        let padding = (width - used - display_width(&chip_text) as isize).max(1);
        rendered.push_str(&" ".repeat(padding as usize));
        rendered.push_str(&theme.paint_bold(role, &chip_text, focused));
    }
    rendered
}

pub fn render_rule(theme: &Theme, width: isize, role: &str) -> String {
    theme.paint(role, &"─".repeat(width.max(0) as usize))
}

pub fn render_footer(theme: &Theme, width: isize, hints: &[(&str, &str)], counter: &str) -> String {
    footer(theme, width, hints, counter, None)
}

pub fn render_mode_footer(theme: &Theme, width: isize, hints: &[(&str, &str)], counter: &str, list_focus: bool) -> String {
    let mode = if list_focus { ("[LIST]", ("/", "search")) } else { ("[SEARCH]", ("↓", "list")) };
    footer(theme, width, hints, counter, Some(mode))
}

fn footer(theme: &Theme, width: isize, hints: &[(&str, &str)], counter: &str, mode: Option<(&str, (&str, &str))>) -> String {
    let badge = truncate(mode.map_or("", |(badge, _)| badge), width);
    let mut used = display_width(&badge) as isize;
    let counter = truncate(counter, (width - used - if used == 0 { 0 } else { 2 }).max(0));
    let counter_width = display_width(&counter) as isize;
    let mut segments: Vec<Segment> = Vec::new();
    if !badge.is_empty() {
        segments.push(Segment::bold("accent", badge, true));
    }
    for (key, label) in mode.iter().map(|(_, hint)| hint).chain(hints) {
        let gap = if segments.is_empty() { 0 } else { 2 };
        let label_width = if label.is_empty() { 0 } else { 1 + display_width(label) as isize };
        // An icon that only repeats the key (`?`) adds nothing.
        let icon = icons::hint_role(key, label).map(|r| icons::cell(theme.icon_set, r)).filter(|i| i.trim_end() != *key).unwrap_or("");
        let mut needed = gap + display_width(key) as isize + label_width;
        let icon = if used + needed + icons::CELL_WIDTH + counter_width + 2 <= width { icon } else { "" };
        needed += display_width(icon) as isize;
        if used + needed + counter_width + 2 > width {
            continue;
        }
        if gap != 0 {
            segments.push(Segment::new("unknown", "  "));
        }
        if !icon.is_empty() {
            segments.push(Segment::new("unknown", icon));
        }
        segments.push(Segment::new("muted", *key));
        if !label.is_empty() {
            segments.push(Segment::new("unknown", format!(" {}", label)));
        }
        used += needed;
    }
    let padding = (width - used - counter_width).max(0);
    segments.push(Segment::new("", " ".repeat(padding as usize)));
    segments.push(Segment::new("unknown", counter));
    segments_to_text(theme, &segments, "")
}

/// The armed confirmation: what is about to go, and the keys that answer.
pub fn render_confirm(theme: &Theme, width: isize, key: &str, action: &str, name: &str, detail: &str) -> String {
    let full_keys = format!("⏎ {key} · esc keep");
    let mut keys = full_keys.as_str();
    let room = 6.max(width - display_width(keys) as isize - display_width(detail) as isize - display_width(action) as isize - 7);
    let mut segments = vec![
        Segment::bold("blocked", format!("{action} "), true),
        Segment::bold("text", format!("“{}”", truncate(name, room)), true),
        Segment::new("blocked", format!("{detail}?")),
    ];
    let mut used = plain_width(&segments);
    if used + display_width(keys) as isize + 1 > width {
        keys = "⏎/esc";
    }
    if used + display_width(keys) as isize + 1 > width {
        let text = truncate(&format!("{action} “{name}”?"), (width - display_width(keys) as isize - 1).max(0));
        segments = vec![Segment::bold("blocked", text, true)];
        used = plain_width(&segments);
    }
    let padding = (width - used - display_width(keys) as isize).max(1);
    if used + padding + display_width(keys) as isize > width {
        return segments_to_text(theme, &[Segment::bold("blocked", truncate(&format!("{key}?"), width), true)], "");
    }
    segments.push(Segment::new("", " ".repeat(padding as usize)));
    segments.push(Segment::new("muted", keys));
    segments_to_text(theme, &segments, "")
}

/// Cut the segments' plain text to `width` columns, before any color goes on.
pub fn fit(segments: &mut Vec<Segment>, width: isize) {
    let mut left = width.max(0);
    let mut keep = 0;
    for segment in segments.iter_mut() {
        if left <= 0 {
            break;
        }
        let used = display_width(&segment.text) as isize;
        if used > left {
            segment.text = truncate(&segment.text, left);
        }
        left -= used.min(left);
        keep += 1;
    }
    segments.truncate(keep);
}

/// A picker row laid out like a bar row: selection bar, `dot` in the status
/// column, a space, then `body`, cut and padded to `width`.
pub fn picker_row(theme: &Theme, width: isize, selected: bool, dot: Segment, body: Vec<Segment>) -> String {
    let mut segments = vec![Segment::new("accent", if selected { SELECTED_BAR } else { " " }), dot, Segment::new("", " ")];
    segments.extend(body);
    fit(&mut segments, width);
    finish_row(theme, &segments, width, if selected { theme.selection_bg.as_str() } else { "" })
}

/// Paint a row and pad it to `width`, on `background` when there is one.
fn finish_row(theme: &Theme, segments: &[Segment], width: isize, background: &str) -> String {
    let body = segments_to_text(theme, segments, background);
    let trailing = " ".repeat((width - plain_width(segments)).max(0) as usize);
    if background.is_empty() { format!("{body}{trailing}") } else { format!("{background}{body}{trailing}{RESET}") }
}

pub fn render_empty_state(theme: &Theme, width: isize, query: &str, has_items: bool, filter_name: &str) -> Vec<String> {
    let mut highlighted_filter = "";
    let headline: String;
    let detail: String;
    let hint: String;
    if !has_items {
        headline = "nothing to jump to".into();
        detail = "open a tab or start an agent".into();
        hint = String::new();
    } else if !query.is_empty() {
        headline = "no matches".into();
        detail = format!("for “{}”", truncate(query, 6.max(width - 12)));
        hint = "Esc clears".into();
    } else if !filter_name.is_empty() {
        headline = format!("nothing in {} filter", filter_name);
        highlighted_filter = filter_name;
        detail = String::new();
        hint = "⇥ next filter · ⌫ back to everything".into();
    } else {
        headline = "no matches".into();
        detail = String::new();
        hint = "Esc clears".into();
    }
    let mut lines = Vec::new();
    let rows: [(&str, &'static str, bool, &str); 3] =
        [(&headline, "text", true, highlighted_filter), (&detail, "muted", false, ""), (&hint, "unknown", false, "")];
    for (text, role, bold, selected_label) in rows {
        if text.is_empty() {
            continue;
        }
        let mut text = text.to_string();
        let rendered = if !selected_label.is_empty() && display_width(&text) as isize <= width {
            format!(
                "{}{}{}",
                segments_to_text(theme, &[Segment::bold(role, "nothing in ", bold)], ""),
                highlighted_label(theme, selected_label),
                segments_to_text(theme, &[Segment::bold(role, " filter", bold)], "")
            )
        } else {
            text = truncate(&text, width);
            segments_to_text(theme, &[Segment::bold(role, text.clone(), bold)], "")
        };
        let left = ((width - display_width(&text) as isize) / 2).max(0);
        // Python's floor division, for the negative case max() then discards.
        let left = if width - (display_width(&text) as isize) < 0 { 0 } else { left };
        lines.push(pad(&format!("{}{}", " ".repeat(left as usize), rendered), width));
    }
    lines
}

pub fn render_preview(
    theme: &Theme,
    item: Option<&Item>,
    lines: &[String],
    width: isize,
    height: isize,
    loading: bool,
) -> Vec<String> {
    if height <= 0 || width <= 0 {
        return Vec::new();
    }
    let Some(item) = item else { return vec![String::new(); height as usize] };
    if item.kind == KIND_ACTION {
        return render_action_preview(theme, item, width, height);
    }
    let mut out: Vec<String> = Vec::new();
    let mut header = vec![Segment::bold("text", truncate(&item.title, width), true)];
    let room = width - plain_width(&header) - display_width(DETAIL_SEP) as isize;
    if !item.detail.is_empty() && room >= MIN_DETAIL {
        header.push(Segment::new("unknown", DETAIL_SEP));
        header.push(Segment::new("muted", truncate(&item.detail, room)));
    }
    out.push(segments_to_text(theme, &header, ""));
    let subtitle = if !item.subtitle.is_empty() { &item.subtitle } else { &item.workspace_label };
    out.push(if !subtitle.is_empty() {
        segments_to_text(theme, &[Segment::new("muted", truncate_middle(subtitle, width))], "")
    } else {
        String::new()
    });
    out.push(segments_to_text(theme, &[Segment::new("unknown", "─".repeat(width as usize))], ""));

    let body_height = height - out.len() as isize;
    if body_height <= 0 {
        out.truncate(height as usize);
        return out;
    }
    let body: Vec<String> = if loading && lines.is_empty() {
        vec!["…".into()]
    } else if lines.is_empty() {
        vec!["no output yet".into()]
    } else {
        let skip = lines.len().saturating_sub(body_height as usize);
        lines[skip..].to_vec()
    };
    for _ in 0..(body_height - body.len() as isize).max(0) {
        out.push(String::new());
    }
    let skip = body.len().saturating_sub(body_height as usize);
    for line in &body[skip..] {
        out.push(segments_to_text(theme, &[Segment::new("muted", truncate(line, width))], ""));
    }
    out.truncate(height as usize);
    out
}

/// An action has nothing to tail: its name, the id a keybinding would use,
/// and what it says it does, from the top.
fn render_action_preview(theme: &Theme, item: &Item, width: isize, height: isize) -> Vec<String> {
    let qualified = item.plugin_action.as_ref().map(|(plugin, action)| format!("{}.{}", plugin, action)).unwrap_or_default();
    let mut out = vec![
        segments_to_text(theme, &[Segment::bold("text", truncate(&item.title, width), true)], ""),
        segments_to_text(theme, &[Segment::new("muted", truncate_middle(&qualified, width))], ""),
        segments_to_text(theme, &[Segment::new("unknown", "─".repeat(width as usize))], ""),
    ];
    let body = if item.detail.is_empty() { vec!["no description".to_string()] } else { wrap(&item.detail, width) };
    for line in body {
        out.push(segments_to_text(theme, &[Segment::new("muted", truncate(&line, width))], ""));
    }
    out.resize(height as usize, String::new());
    out
}

/// `text` in lines of at most `width` columns, broken between words where
/// it can be.
fn wrap(text: &str, width: isize) -> Vec<String> {
    let width = width.max(1) as usize;
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && display_width(&line) + 1 + display_width(word) > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
        // A word wider than the line goes on its own and gets truncated.
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// Row index -> scrollbar glyph for the visible window.
pub fn scrollbar_column(total: isize, visible: isize, offset: isize, height: isize) -> BTreeMap<isize, &'static str> {
    let mut marks = BTreeMap::new();
    if total <= visible || height <= 0 {
        return marks;
    }
    let thumb = 1.max(((height * visible) as f64 / total as f64).round_ties_even() as isize);
    let span = 1.max(total - visible);
    let start = ((height - thumb) as f64 * (offset as f64 / span as f64)).round_ties_even() as isize;
    for row in 0..height {
        marks.insert(row, if start <= row && row < start + thumb { SCROLL_THUMB } else { SCROLL_TRACK });
    }
    marks
}

pub(crate) fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{score_item, Memo, PLACEHOLDER};
    use crate::fuzzy::{split_query, Term};
    use crate::items::build_items;
    use crate::textutil::{strip_ansi, visible_width};

    #[test]
    fn agy_has_its_own_color_role() {
        assert_eq!(agent_role(Some("agy")), "agent_agy");
        assert_eq!(agent_role(Some("AGY")), "agent_agy");
        assert!(crate::theme::DEFAULTS.iter().any(|(role, _)| *role == "agent_agy"));
    }

    fn theme() -> Theme {
        Theme::new(None, None, None)
    }

    fn items() -> Vec<Item> {
        build_items(&crate::testutil::snapshot())
    }

    fn row(positions: &[usize]) -> Row {
        Row { item: 0, positions: positions.to_vec(), field_positions: BTreeMap::new(), tree: Tree::None }
    }

    fn draw(theme: &Theme, item: &Item, row: &Row, width: isize, selected: bool, age: Option<f64>) -> String {
        render_row(theme, item, row, width, selected, true, age)
    }

    /// `Row(item, found[1].get(0, ()), found[1])` for a query.
    fn matched_row(item: &Item, query: &str) -> Row {
        let terms: Vec<Term> = split_query(query).iter().map(|t| Term::new(t)).collect();
        let mut memo = Memo::default();
        let (_, found) = score_item(&terms, item, &mut memo).expect("query matches");
        Row { item: 0, positions: found.get(&0).cloned().unwrap_or_default(), field_positions: found, tree: Tree::None }
    }

    fn has_age(text: &str) -> bool {
        // r"\d+[hms]\b"
        let chars: Vec<char> = text.chars().collect();
        (1..chars.len()).any(|i| {
            chars[i - 1].is_ascii_digit()
                && matches!(chars[i], 'h' | 'm' | 's')
                && chars.get(i + 1).map(|c| !(c.is_alphanumeric() || *c == '_')).unwrap_or(true)
        })
    }

    // -- LayoutTest ---------------------------------------------------------

    #[test]
    fn preview_only_appears_when_there_is_room() {
        let narrow = compute_layout(70, 20, true);
        let wide = compute_layout(140, 20, true);
        assert_eq!(narrow.preview_width, 0);
        assert!(wide.preview_width > 0);
        assert_eq!(wide.list_width + wide.preview_width + 3, wide.inner_width);
    }

    #[test]
    fn disabled_preview_gives_the_list_everything() {
        let layout = compute_layout(140, 20, false);
        assert_eq!(layout.preview_width, 0);
        assert_eq!(layout.list_width, layout.inner_width);
    }

    #[test]
    fn tiny_popups_still_render_a_list() {
        let layout = compute_layout(20, 3, true);
        assert!(layout.list_height >= 1);
        assert!(!layout.rules);
    }

    // -- ContentTest (render-level parts; the full-frame checks need Bar) ---

    #[test]
    fn query_is_echoed_in_the_input_row() {
        let row = render_input(&theme(), "week", 4, 108, PLACEHOLDER, "everything", PROMPT);
        assert!(row.contains("week"));
    }

    #[test]
    fn placeholder_appears_only_when_empty() {
        let empty = render_input(&theme(), "", 0, 108, PLACEHOLDER, "everything", PROMPT);
        let typed = render_input(&theme(), "week", 4, 108, PLACEHOLDER, "everything", PROMPT);
        assert!(empty.contains("jump to a tab"));
        assert!(!typed.contains("jump to a tab"));
    }

    #[test]
    fn top_bar_highlights_the_active_filter() {
        let accent = theme().fg("accent").to_string();
        let all = render_input(&theme(), "", 0, 108, PLACEHOLDER, "everything", PROMPT);
        let agents = render_input(&theme(), "", 0, 108, PLACEHOLDER, "agents", PROMPT);
        assert!(all.contains(&format!("{} everything ", accent)));
        assert!(agents.contains(&format!("{} agents ", accent)));
    }

    #[test]
    fn filter_name_only_uses_space_left_by_the_placeholder() {
        let narrow = strip_ansi(&render_input(&theme(), "", 0, 34, PLACEHOLDER, "everything", PROMPT));
        assert!(narrow.contains(PLACEHOLDER) && !narrow.contains("everything"));
        let wide = strip_ansi(&render_input(&theme(), "", 0, 46, PLACEHOLDER, "everything", PROMPT));
        assert!(wide.contains(PLACEHOLDER) && wide.ends_with("everything "));
    }

    #[test]
    fn scoped_empty_state_names_the_active_filter() {
        for filter_name in ["@ agents", "$ shells", "! needs you"] {
            let theme = theme();
            let rendered = render_empty_state(&theme, 60, "", true, filter_name).join("\n");
            let message = strip_ansi(&rendered);
            assert!(message.contains(&format!("nothing in {} filter", filter_name)));
            assert!(!message.contains("this filter"));
            assert!(!rendered.contains("\x1b[7m"));
            let start = rendered.find(theme.fg("accent")).unwrap();
            let end = start + rendered[start..].find("\x1b[0m").unwrap();
            assert!(rendered[start..end].contains(filter_name));
            assert!(rendered[end..].contains(" filter"));
        }
    }

    #[test]
    fn empty_state_when_nothing_matches() {
        let lines = render_empty_state(&theme(), 106, "zzzqqq", true, "");
        assert!(lines.join("\n").contains("no matches"));
    }

    // -- RowTest ------------------------------------------------------------

    #[test]
    fn row_is_padded_to_exactly_the_width() {
        let theme = theme();
        for width in (20..120).step_by(7) {
            for item in &items() {
                let r = draw(&theme, item, &row(&[]), width, false, None);
                assert_eq!(visible_width(&r) as isize, width, "width {}, {:?}", width, item.title);
            }
        }
    }

    #[test]
    fn selected_row_is_padded_too() {
        let (theme, items) = (theme(), items());
        for width in [30, 60, 100] {
            assert_eq!(visible_width(&draw(&theme, &items[0], &row(&[]), width, true, None)) as isize, width);
        }
    }

    #[test]
    fn wide_characters_do_not_overflow() {
        let theme = theme();
        let mut item = items().remove(0);
        item.title = "日本語のタブ名前がとても長い場合のテスト".repeat(3);
        for width in [24, 40, 80] {
            assert_eq!(visible_width(&draw(&theme, &item, &row(&[]), width, false, None)) as isize, width);
        }
    }

    #[test]
    fn highlights_stay_inside_the_visible_title() {
        let item = items().remove(0);
        assert_eq!(visible_width(&draw(&theme(), &item, &row(&[0, 1, 2]), 60, false, None)), 60);
    }

    #[test]
    fn a_meta_match_is_highlighted_and_the_row_keeps_its_width() {
        let theme = theme();
        let item = items().into_iter().find(|i| i.agent_name.as_deref().is_some_and(|n| !n.is_empty())).unwrap();
        let name = item.agent_name.clone().unwrap();
        let r = matched_row(&item, &name);
        let rendered = draw(&theme, &item, &r, 120, false, None);
        assert!(rendered.contains(&format!("\x1b[4m{}{}", theme.fg("match"), name)));
        for width in (20..130).step_by(3) {
            assert_eq!(visible_width(&draw(&theme, &item, &r, width, false, Some(90.0))) as isize, width, "width {}", width);
        }
    }

    #[test]
    fn matched_characters_are_underlined_and_the_rest_is_not() {
        let theme = theme();
        let mut item = items().remove(0);
        item.title = "week loading".into();
        let r = draw(&theme, &item, &row(&[0, 1, 2, 3]), 60, false, None);
        assert!(r.contains(&format!("\x1b[4m{}week", theme.fg("match"))));
        assert!(!r.contains(&format!("\x1b[4m{} loading", theme.fg("match"))));
        assert_eq!(visible_width(&r), 60);
    }

    #[test]
    fn running_time_joins_the_meta_without_overflowing() {
        let theme = theme();
        let item = items().remove(0);
        for width in (20..120).step_by(7) {
            assert_eq!(visible_width(&draw(&theme, &item, &row(&[]), width, false, Some(7440.0))) as isize, width);
        }
        assert!(draw(&theme, &item, &row(&[]), 90, false, Some(7440.0)).contains("2h04m"));
    }

    #[test]
    fn rows_show_the_folder_and_trim_branding_without_changing_the_preview() {
        let mut item = items().remove(0);
        item.title = "Retry - part 2 - GitHub".into();
        item.detail = "Long task summary".into();
        item.subtitle = "/Users/dev/workspace/pacebeats".into();
        let plain = strip_ansi(&draw(&theme(), &item, &row(&[17]), 100, false, None));
        assert!(plain.contains("Retry - part 2 ") && plain.contains("  pacebeats"));
        for hidden in ["GitHub", "/Users", &item.detail] {
            assert!(!plain.contains(hidden));
        }
        let preview = strip_ansi(&render_preview(&theme(), Some(&item), &[], 80, 5, false).join("\n"));
        assert!(preview.contains(&item.title) && preview.contains(&item.subtitle) && preview.contains(&item.detail));
    }

    #[test]
    fn columns_align_even_when_a_row_lacks_an_agent() {
        let mut item = items().into_iter().find(|i| i.agent.as_deref() == Some("codex")).unwrap();
        item.title = "日本語".into();
        item.subtitle = "/Users/dev/workspace/erestor".into();
        item.status = "working".into();
        let agent = strip_ansi(&draw(&theme(), &item, &row(&[]), 80, false, Some(30.0)));
        item.title = "A much longer title".into();
        item.agent = None;
        let tab = strip_ansi(&draw(&theme(), &item, &row(&[]), 80, false, Some(30.0)));
        for column in ["erestor", "30s"] {
            assert_eq!(display_width(agent.split_once(column).unwrap().0), display_width(tab.split_once(column).unwrap().0));
        }
    }

    #[test]
    fn agent_labels_have_distinct_colors() {
        let theme = theme();
        let expected =
            [("claude", "agent_claude"), ("codex", "agent_codex"), ("gemini", "agent_gemini"), ("kimi", "agent_kimi")];
        let mut item = items()
            .into_iter()
            .find(|i| i.agent.as_deref() == Some("claude") && i.agent_name.as_deref().unwrap_or("").is_empty())
            .unwrap();
        for (agent, role) in expected {
            item.agent = Some(agent.into());
            let rendered = draw(&theme, &item, &row(&[]), 120, false, None);
            assert!(rendered.contains(&format!("{}{}", theme.fg(role), capitalize(agent))), "{}", agent);
        }
        let colors: std::collections::HashSet<&str> = expected.iter().map(|(_, role)| theme.fg(role)).collect();
        assert_eq!(colors.len(), expected.len());
    }

    #[test]
    fn named_agents_use_their_underlying_agent_color() {
        let theme = theme();
        let item = items().into_iter().find(|i| i.agent_name.as_deref().is_some_and(|n| !n.is_empty())).unwrap();
        let rendered = draw(&theme, &item, &row(&[]), 120, false, None);
        assert!(rendered.contains(&format!("{}@battery", theme.fg("agent_claude"))));
    }

    #[test]
    fn a_pane_with_no_reading_shows_no_time() {
        let item = items().remove(0);
        let plain = strip_ansi(&draw(&theme(), &item, &row(&[]), 90, false, None));
        assert!(!has_age(&plain), "{:?}", plain);
    }

    #[test]
    fn only_status_glyphs_take_the_status_color() {
        let theme = theme();
        let mut item = items().remove(0);
        for (status, glyph) in [("working", "●"), ("blocked", "●"), ("done", "●"), ("idle", "○")] {
            item.status = status.into();
            let rendered = draw(&theme, &item, &row(&[]), 80, false, None);
            assert!(rendered.contains(&format!("{}{glyph}{RESET}", theme.fg(status))));
            assert_eq!(rendered.matches(theme.fg(status)).count(), 1);
            let plain = strip_ansi(&rendered);
            assert!(plain.trim_start_matches(['▌', ' ']).starts_with(glyph), "{plain:?}");
            assert!(!plain.contains("working") && !plain.contains("needs you"), "{plain:?}");
        }
    }

    // -- WidgetTest ---------------------------------------------------------

    #[test]
    fn input_row_fits() {
        for width in [20, 40, 80, 120] {
            let r = render_input(&theme(), "hello", 5, width, "placeholder text", "@ agents", PROMPT);
            assert!(visible_width(&r) as isize <= width);
        }
    }

    #[test]
    fn rename_prompt_and_hint_fit() {
        for width in [20, 40, 80, 120] {
            let r = render_input(&theme(), "new name", 8, width, "old name", "⏎ save · esc keep", "rename ❯");
            assert!(visible_width(&r) as isize <= width);
            assert!(strip_ansi(&r).contains("rename"));
        }
    }

    #[test]
    fn footer_drops_hints_before_overflowing() {
        let hints = [("↑↓", "move"), ("⏎", "jump"), ("⇥", "scope"), ("esc", "close")];
        for width in [16, 24, 40, 80] {
            assert!(visible_width(&render_footer(&theme(), width, &hints, "12/34")) as isize <= width);
        }
    }

    #[test]
    fn narrow_footer_fits_short_prefixes_without_stranding_a_key() {
        let hints = [(":", "a long filter"), ("+", "new")];
        let footer = strip_ansi(&render_footer(&theme(), 10, &hints, "12"));
        assert_eq!(footer, "+ new   12");
    }

    #[test]
    fn confirmation_fits_every_width() {
        let widths: Vec<isize> = (1..20).chain([24, 40, 60, 80, 120]).collect();
        for width in widths {
            for detail in ["", " and 3 agents"] {
                let r = render_confirm(&theme(), width, "close", "close", "library depth battery", detail);
                assert!(visible_width(&r) as isize <= width, "width {}", width);
            }
        }
    }

    #[test]
    fn scrollbar_only_when_the_list_overflows() {
        assert!(scrollbar_column(5, 10, 0, 10).is_empty());
        let marks = scrollbar_column(50, 10, 0, 10);
        assert_eq!(marks.len(), 10);
        assert_eq!(marks[&0], "┃");
        assert_eq!(marks[&9], "│");
    }

    #[test]
    fn scrollbar_thumb_tracks_the_offset() {
        assert_eq!(scrollbar_column(50, 10, 40, 10)[&9], "┃");
    }
}
