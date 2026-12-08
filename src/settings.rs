//! Herdr settings through Herdr's own commands: `:s`.
//!
//! Herdr has no command that sets a value, so this lists what can be done:
//! open the two config files in an editor tab, validate and reload Herdr's
//! config, and enable or disable plugins (after the usual confirmation, never
//! the bar itself). Results show under the rows; nothing here runs on the way
//! to the first paint.

use crate::client::HerdrClient;
use crate::keys::{Event, MouseKind};
use crate::render::{self, Segment};
use crate::textutil::{display_width, sanitize_terminal, truncate};
use crate::theme::Theme;
use std::path::PathBuf;

pub const PREFIX_TARGET: &str = "settings";
const OWN_PLUGIN: &str = "herdr-bar";
const CALL_TIMEOUT: f64 = 6.0;
const RESULT_LINES: usize = 6;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    /// Herdr's own settings modal: only its key binding can be shown.
    Modal,
    EditHerdr,
    EditBar,
    Validate,
    Reload,
    Plugin { id: String, enabled: bool },
    Info,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub kind: Kind,
    pub label: String,
    pub detail: String,
}

pub enum Next {
    Stay,
    Back,
    /// Close the bar: a tab was opened, or asked to quit.
    Close,
    Flash(String),
}

pub struct Settings {
    bin: String,
    pub rows: Vec<Row>,
    pub selected: usize,
    offset: usize,
    /// An armed plugin toggle: every next key answers it.
    confirming: Option<usize>,
    /// What the last action printed, shown under the rows.
    pub result: Vec<String>,
}

/// Herdr's config file: `HERDR_CONFIG_PATH`, else under `XDG_CONFIG_HOME` or `~/.config`.
pub fn herdr_config_path() -> PathBuf {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(path) = var("HERDR_CONFIG_PATH") {
        return path;
    }
    let base = var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|home| home.join(".config"))).unwrap_or_default();
    base.join("herdr").join("config.toml")
}

fn bar_config_path() -> PathBuf {
    crate::config::Config::path().unwrap_or_else(|| {
        let base = herdr_config_path();
        base.parent().unwrap_or(std::path::Path::new("")).join("plugins/config").join(OWN_PLUGIN).join("config.json")
    })
}

/// How to open Herdr's settings modal, from `[keys]` in config.toml: its first
/// binding for `settings`, else prefix+s.
pub fn modal_hint(config: &str) -> String {
    let mut in_keys = false;
    let (mut binding, mut prefix) = (None, None);
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            in_keys = line == "[keys]";
        } else if in_keys {
            let Some((name, value)) = line.split_once('=') else { continue };
            let first = value.split('"').nth(1).filter(|v| !v.is_empty()).map(String::from);
            match name.trim() {
                "settings" => binding = binding.or(first),
                "prefix" => prefix = prefix.or(first),
                _ => {}
            }
        }
    }
    let binding = binding.unwrap_or_else(|| "prefix+s".into());
    match (binding.strip_prefix("prefix+"), prefix) {
        (Some(rest), Some(prefix)) => format!("press {binding} ({prefix}, then {rest})"),
        _ => format!("press {binding}"),
    }
}

/// `- id (Name) enabled [source]` lines of `herdr plugin list`.
pub fn parse_plugins(text: &str) -> Vec<(String, String, bool)> {
    text.lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("- ")?;
            let (id, rest) = rest.split_once(' ')?;
            let enabled = if rest.contains(") enabled") {
                true
            } else if rest.contains(") disabled") {
                false
            } else {
                return None;
            };
            let name = rest.strip_prefix('(').and_then(|r| r.split_once(')')).map(|(n, _)| n).unwrap_or(id);
            Some((id.to_string(), name.to_string(), enabled))
        })
        .collect()
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

impl Settings {
    pub fn open() -> Settings {
        let mut settings = Settings { bin: crate::opener::herdr_bin(), rows: Vec::new(), selected: 0, offset: 0, confirming: None, result: Vec::new() };
        settings.refresh();
        settings
    }

    fn herdr(&self, args: &[&str]) -> Option<(bool, String)> {
        let mut argv = vec![self.bin.clone()];
        argv.extend(args.iter().map(|a| a.to_string()));
        let output = crate::proc::run_capture(&argv, CALL_TIMEOUT)?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Some((output.success, text))
    }

    /// Rebuild the rows, keeping the selection where it was.
    fn refresh(&mut self) {
        let (plugins, version, channel) = std::thread::scope(|scope| {
            let plugins = scope.spawn(|| self.herdr(&["plugin", "list"]));
            let version = scope.spawn(|| self.herdr(&["--version"]));
            let channel = scope.spawn(|| self.herdr(&["channel", "show"]));
            (plugins.join().ok().flatten(), version.join().ok().flatten(), channel.join().ok().flatten())
        });
        let first = |reply: Option<(bool, String)>| reply.filter(|(ok, _)| *ok).map(|(_, text)| text.trim().to_string()).unwrap_or_default();
        let row = |kind, label: &str, detail: String| Row { kind, label: label.to_string(), detail };
        let hint = modal_hint(&std::fs::read_to_string(herdr_config_path()).unwrap_or_default());
        let mut rows = vec![
            row(Kind::Modal, "herdr settings (theme, sound, toasts…)", hint),
            row(Kind::EditHerdr, "edit herdr config", crate::items::shorten_path(&herdr_config_path().to_string_lossy())),
            row(Kind::EditBar, "edit bar config", crate::items::shorten_path(&bar_config_path().to_string_lossy())),
            row(Kind::Validate, "validate config", "herdr config check".into()),
            row(Kind::Reload, "reload config", "herdr server reload-config".into()),
        ];
        for (id, name, enabled) in plugins.filter(|(ok, _)| *ok).map(|(_, text)| parse_plugins(&text)).unwrap_or_default() {
            let label = if name == id { id.clone() } else { format!("{name} ({id})") };
            let detail = if id == OWN_PLUGIN { "this bar".to_string() } else if enabled { "enabled".into() } else { "disabled".into() };
            rows.push(row(Kind::Plugin { id, enabled }, &label, detail));
        }
        let channel = first(channel);
        let info = [first(version), if channel.is_empty() { channel } else { format!("channel {channel}") }];
        let info: Vec<String> = info.into_iter().filter(|s| !s.is_empty()).collect();
        rows.push(row(Kind::Info, "herdr version", if info.is_empty() { "unavailable".into() } else { info.join(" · ") }));
        self.rows = rows;
        self.selected = self.selected.min(self.rows.len() - 1);
        self.confirming = None;
    }

    pub fn handle(&mut self, event: &Event, client: &mut HerdrClient) -> Next {
        if let Some(index) = self.confirming.take() {
            return match event {
                Event::Key(name) if name == "enter" => self.toggle(index),
                Event::Text(text) if text == "y" || text == "Y" => self.toggle(index),
                Event::Key(name) if name == "ctrl+c" || name == "ctrl+q" => Next::Close,
                _ => Next::Stay,
            };
        }
        match event {
            Event::Key(name) => match name.as_str() {
                "ctrl+c" | "ctrl+q" => return Next::Close,
                "esc" | "ctrl+g" | "backspace" => return Next::Back,
                "enter" => return self.activate(client),
                "up" | "ctrl+p" | "ctrl+k" => self.move_by(-1),
                "down" | "ctrl+n" | "ctrl+j" => self.move_by(1),
                _ => {}
            },
            Event::Text(text) if text == "k" => self.move_by(-1),
            Event::Text(text) if text == "j" => self.move_by(1),
            Event::Mouse { kind: MouseKind::WheelUp, .. } => self.scroll(-3),
            Event::Mouse { kind: MouseKind::WheelDown, .. } => self.scroll(3),
            _ => {}
        }
        Next::Stay
    }

    fn scroll(&mut self, delta: isize) {
        self.selected = (self.selected as isize + delta).clamp(0, self.rows.len() as isize - 1).max(0) as usize;
    }

    fn move_by(&mut self, delta: isize) {
        self.selected = (self.selected as isize + delta).rem_euclid(self.rows.len() as isize) as usize;
    }

    fn activate(&mut self, client: &mut HerdrClient) -> Next {
        self.result.clear();
        let row = self.rows[self.selected].clone();
        match row.kind {
            Kind::Modal => {
                // Herdr cannot open its own modal for us; tell the user which key does.
                let title = "Herdr settings";
                self.herdr(&["notification", "show", title, "--body", &row.detail]);
                Next::Close
            }
            Kind::EditHerdr => Self::edit(client, &herdr_config_path()),
            Kind::EditBar => Self::edit(client, &bar_config_path()),
            Kind::Validate => self.run_shown(&["config", "check"], "config ok", "config has problems"),
            Kind::Reload => self.run_shown(&["server", "reload-config"], "config reloaded", "reload failed"),
            Kind::Plugin { id, .. } if id == OWN_PLUGIN => Next::Flash("the bar manages itself; use herdr's plugin manager for it".into()),
            Kind::Plugin { .. } => {
                self.confirming = Some(self.selected);
                Next::Stay
            }
            Kind::Info => {
                self.result = vec![row.detail];
                Next::Stay
            }
        }
    }

    /// A new tab next to the file, running `$EDITOR` (vi without one).
    fn edit(client: &mut HerdrClient, path: &std::path::Path) -> Next {
        let dir = path.parent().filter(|d| d.is_dir()).map(|d| d.to_string_lossy().into_owned());
        let label = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut args = vec!["tab", "create", "--label", &label, "--focus"];
        if let Some(dir) = &dir {
            args.extend(["--cwd", dir]);
        }
        let opened = client.run_cli(&args).and_then(|tab| {
            let pane = tab.get("root_pane").map(|p| p.get("pane_id")).and_then(|p| p.as_str().map(String::from));
            let pane = pane.ok_or_else(|| crate::client::HerdrError::new("herdr did not report the new pane"))?;
            client.run_pane(&pane, &format!("${{EDITOR:-vi}} {}", shell_quote(&path.to_string_lossy())))
        });
        match opened {
            Ok(()) => Next::Close,
            Err(error) => Next::Flash(error.message.lines().next().unwrap_or("").to_string()),
        }
    }

    /// Run a Herdr command and show what it printed under the rows.
    fn run_shown(&mut self, args: &[&str], good: &str, bad: &str) -> Next {
        let Some((success, text)) = self.herdr(args) else {
            return Next::Flash(format!("herdr {} did not answer", args.join(" ")));
        };
        self.result = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).map(String::from).collect();
        Next::Flash(if success { good } else { bad }.into())
    }

    /// Enable or disable the plugin behind the armed row; never the bar itself.
    fn toggle(&mut self, index: usize) -> Next {
        let Kind::Plugin { id, enabled } = self.rows[index].kind.clone() else { return Next::Stay };
        if id == OWN_PLUGIN {
            return Next::Stay;
        }
        let verb = if enabled { "disable" } else { "enable" };
        let Some((success, text)) = self.herdr(&["plugin", verb, &id]) else {
            return Next::Flash(format!("herdr plugin {verb} did not answer"));
        };
        let message = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string();
        self.refresh();
        Next::Flash(if success { format!("{verb}d {id}") } else if message.is_empty() { format!("could not {verb} {id}") } else { message })
    }

    pub fn confirming(&self) -> bool {
        self.confirming.is_some()
    }

    pub fn prompt(&self) -> (&'static str, String, &'static str) {
        ("pick a setting…", "settings".into(), "settings ❯")
    }

    pub fn footer(&self, theme: &Theme, width: isize) -> String {
        if let Some(index) = self.confirming {
            let row = &self.rows[index];
            let key = if matches!(row.kind, Kind::Plugin { enabled: true, .. }) { "disable" } else { "enable" };
            return render::render_confirm(theme, width, key, &format!("{key} plugin"), &sanitize_terminal(&row.label), "");
        }
        let enter = match self.rows.get(self.selected).map(|r| &r.kind) {
            Some(Kind::Modal) => "show key",
            Some(Kind::EditHerdr | Kind::EditBar) => "edit",
            Some(Kind::Validate) => "validate",
            Some(Kind::Reload) => "reload",
            Some(Kind::Plugin { enabled: true, .. }) => "disable",
            Some(Kind::Plugin { .. }) => "enable",
            _ => "show",
        };
        render::render_footer(theme, width, &[("↑↓", "move"), ("⏎", enter), ("esc", "back")], &self.rows.len().to_string())
    }

    pub fn rows(&mut self, theme: &Theme, width: isize, height: isize) -> Vec<String> {
        let height = height.max(1) as usize;
        let shown = if self.result.is_empty() { height } else { height.saturating_sub(self.result.len().min(RESULT_LINES) + 1).max(1) };
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + shown {
            self.offset = self.selected + 1 - shown;
        }
        let label_width = self.rows.iter().map(|r| display_width(&r.label)).max().unwrap_or(0).min((width / 2).max(8) as usize);
        let mut out: Vec<String> = self
            .rows
            .iter()
            .enumerate()
            .skip(self.offset)
            .take(shown)
            .map(|(index, row)| {
                let label = truncate(&sanitize_terminal(&row.label), label_width as isize);
                let pad = " ".repeat(label_width.saturating_sub(display_width(&label)));
                let role = match &row.kind {
                    Kind::Plugin { enabled: true, .. } => "idle",
                    _ => "unknown",
                };
                let selected = index == self.selected;
                render::picker_row(theme, width, selected, Segment::new("", " "), vec![
                    Segment::bold("text", format!("{label}{pad}"), selected),
                    Segment::new(role, format!("  {}", sanitize_terminal(&row.detail))),
                ])
            })
            .collect();
        if !self.result.is_empty() {
            out.push(String::new());
            out.extend(self.result.iter().take(RESULT_LINES).map(|line| theme.paint("muted", &truncate(&format!("  {}", sanitize_terminal(line)), width))));
        }
        out
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testutil::{self, EnvVars, TempDir};
    use std::os::unix::fs::PermissionsExt;

    const LIST: &str = "3 plugins installed:\n- herdr-bar (Bar) enabled [local:/x]\n  config: /c/herdr-bar\n- a.b (Alpha Tool) enabled [github:a/b@1]\n  config: /c/a\n- zed (Zed) disabled [github:z/z@2]\n  config: /c/z\n";

    /// A herdr that logs its arguments and answers the few read calls.
    struct Fake {
        _dir: TempDir,
        log: PathBuf,
        _env: std::sync::MutexGuard<'static, ()>,
        _vars: EnvVars,
    }

    fn fake(config_check_fails: bool) -> Fake {
        let env = testutil::env_lock();
        let dir = TempDir::new();
        let log = dir.path().join("calls.log");
        let script = dir.path().join("herdr");
        let body = format!(
            "#!/bin/sh\necho \"$@\" >> '{log}'\ncase \"$1 $2\" in\n\"plugin list\") cat <<'EOF'\n{LIST}EOF\n;;\n\"--version \") echo 'herdr 9.9.9';;\n\"channel show\") echo stable;;\n\"notification show\") ;;\n\"config check\") echo 'bad key at line 3'; {fail};;\n\"tab create\") echo '{{\"result\":{{\"root_pane\":{{\"pane_id\":\"w1:p9\"}}}}}}';;\nesac\n",
            log = log.display(),
            fail = if config_check_fails { "exit 1" } else { "echo ok" },
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut vars = EnvVars::new();
        vars.set("HERDR_BIN_PATH", &script).set("HERDR_CONFIG_PATH", dir.path().join("config.toml"));
        Fake { _dir: dir, log, _env: env, _vars: vars }
    }

    impl Fake {
        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log).unwrap_or_default().lines().map(String::from).collect()
        }
    }

    fn key(name: &str) -> Event {
        Event::Key(name.into())
    }

    fn select(settings: &mut Settings, kind: impl Fn(&Kind) -> bool) {
        settings.selected = settings.rows.iter().position(|r| kind(&r.kind)).unwrap();
    }

    #[test]
    fn parses_plugin_list_lines() {
        let plugins = parse_plugins(LIST);
        assert_eq!(plugins.len(), 3);
        assert_eq!(plugins[1], ("a.b".into(), "Alpha Tool".into(), true));
        assert_eq!(plugins[2], ("zed".into(), "Zed".into(), false));
    }

    #[test]
    fn lists_files_actions_plugins_and_version() {
        let _fake = fake(false);
        let settings = Settings::open();
        let kinds: Vec<_> = settings.rows.iter().map(|r| r.kind.clone()).collect();
        assert_eq!(kinds[..5], [Kind::Modal, Kind::EditHerdr, Kind::EditBar, Kind::Validate, Kind::Reload]);
        assert_eq!(kinds.iter().filter(|k| matches!(k, Kind::Plugin { .. })).count(), 3);
        let info = settings.rows.last().unwrap();
        assert_eq!((info.kind.clone(), info.detail.as_str()), (Kind::Info, "herdr 9.9.9 · channel stable"));
    }

    #[test]
    fn validate_shows_diagnostics_and_reload_runs_the_server_command() {
        let fake = fake(true);
        let mut client = HerdrClient::new(None, 1.0, false);
        let mut settings = Settings::open();
        select(&mut settings, |k| *k == Kind::Validate);
        assert!(matches!(settings.handle(&key("enter"), &mut client), Next::Flash(m) if m == "config has problems"));
        assert_eq!(settings.result, ["bad key at line 3"]);
        select(&mut settings, |k| *k == Kind::Reload);
        settings.handle(&key("enter"), &mut client);
        assert!(fake.calls().contains(&"server reload-config".to_string()));
    }

    #[test]
    fn toggling_a_plugin_confirms_first_and_never_touches_the_bar() {
        let fake = fake(false);
        let mut client = HerdrClient::new(None, 1.0, false);
        let mut settings = Settings::open();
        select(&mut settings, |k| matches!(k, Kind::Plugin { id, .. } if id == OWN_PLUGIN));
        assert!(matches!(settings.handle(&key("enter"), &mut client), Next::Flash(_)));
        assert!(!settings.confirming());
        select(&mut settings, |k| matches!(k, Kind::Plugin { id, .. } if id == "a.b"));
        settings.handle(&key("enter"), &mut client);
        assert!(settings.confirming());
        settings.handle(&key("esc"), &mut client);
        assert!(!settings.confirming() && !fake.calls().iter().any(|c| c.starts_with("plugin disable")));
        settings.handle(&key("enter"), &mut client);
        assert!(matches!(settings.handle(&key("enter"), &mut client), Next::Flash(m) if m == "disabled a.b"));
        assert!(fake.calls().contains(&"plugin disable a.b".to_string()));
        assert!(!fake.calls().iter().any(|c| c.contains(OWN_PLUGIN) && c.starts_with("plugin ")  && c != "plugin list"));
    }

    #[test]
    fn editing_opens_a_tab_running_the_editor_on_the_quoted_path() {
        let fake = fake(false);
        let mut client = HerdrClient::new(None, 1.0, false);
        let mut settings = Settings::open();
        select(&mut settings, |k| *k == Kind::EditHerdr);
        assert!(matches!(settings.handle(&key("enter"), &mut client), Next::Close));
        let calls = fake.calls();
        assert!(calls.iter().any(|c| c.starts_with("tab create --label config.toml --focus --cwd ")), "{calls:?}");
        assert!(calls.iter().any(|c| c.starts_with("pane run w1:p9 ${EDITOR:-vi} '") && c.ends_with("config.toml'")), "{calls:?}");
    }

    #[test]
    fn modal_row_closes_the_bar_and_notifies_with_the_configured_binding() {
        let fake = fake(false);
        std::fs::write(herdr_config_path(), "[keys]\nprefix = \"ctrl+a\"\nsettings = [\"prefix+period\", \"prefix+s\"]\n").unwrap();
        let mut client = HerdrClient::new(None, 1.0, false);
        let mut settings = Settings::open();
        assert_eq!(settings.rows[0].detail, "press prefix+period (ctrl+a, then period)");
        assert!(matches!(settings.handle(&key("enter"), &mut client), Next::Close));
        assert!(fake.calls().contains(&"notification show Herdr settings --body press prefix+period (ctrl+a, then period)".to_string()));
        assert_eq!(modal_hint(""), "press prefix+s");
    }

    #[test]
    fn config_path_honours_the_override_then_xdg() {
        let _env = testutil::env_lock();
        let mut vars = EnvVars::new();
        vars.set("HERDR_CONFIG_PATH", "/tmp/x.toml");
        assert_eq!(herdr_config_path(), PathBuf::from("/tmp/x.toml"));
        vars.remove("HERDR_CONFIG_PATH").set("XDG_CONFIG_HOME", "/xdg");
        assert_eq!(herdr_config_path(), PathBuf::from("/xdg/herdr/config.toml"));
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }
}
