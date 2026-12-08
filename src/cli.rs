//! Command line entry point.

use crate::app::{in_popup, jump, load_actions, run_action, Bar, Pool};
use crate::client::HerdrClient;
use crate::config::Config;
use crate::host;
use crate::icons;
use crate::items::{build_items, Item, KIND_ACTION, KIND_AGENT, KIND_PANE, KIND_SPACE};
use crate::mru::Recents;
use crate::opener::open_bar;
use crate::pyjson::{self, Map, Value};
use crate::term::{isatty, Terminal};
use crate::title_watcher;
use std::io::Write;
use std::path::PathBuf;

pub const VERSION: &str = "1.0.0";

pub const USAGE: &str = "herdr-bar - jump to any Herdr tab, pane, or agent

usage: run.py [options]

options:
  --open      open the bar popup
  --list      print the rows the bar would show, as JSON
  --bench     time snapshot fetch, item build, and first-frame drawing
  --doctor    print environment diagnostics
  --version   print the plugin version
  --help      show this message

Normally Herdr launches this itself:
  herdr plugin action invoke herdr-bar.open
";

fn out(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

pub fn state_path() -> Option<PathBuf> {
    let state_dir = std::env::var_os("HERDR_PLUGIN_STATE_DIR").filter(|v| !v.is_empty())?;
    // os.path.join, which keeps the directory exactly as given.
    let mut text = state_dir.to_string_lossy().into_owned();
    let separator = if cfg!(windows) { ['\\', '/'] } else { ['/', '/'] };
    if !text.ends_with(separator[0]) && !text.ends_with(separator[1]) {
        text.push(if cfg!(windows) { '\\' } else { '/' });
    }
    text.push_str("recent.json");
    Some(PathBuf::from(text))
}

fn fail(message: &str) -> i32 {
    eprintln!("herdr-bar: {}", message);
    2
}

fn platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "freebsd") {
        "freebsd"
    } else {
        std::env::consts::OS
    }
}

fn count(value: &Value) -> usize {
    match value {
        Value::List(list) => list.len(),
        Value::Dict(map) => map.len(),
        Value::Str(text) => crate::pystr::len(text),
        _ => 0,
    }
}

fn doctor(client: &mut HerdrClient, config: &Config) -> i32 {
    let mut lines = vec![
        format!("herdr-bar {}", VERSION),
        format!(
            "binary           {}",
            std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "?".into())
        ),
        format!("platform         {}", platform()),
        format!("herdr bin        {}", client.bin_path),
        format!("socket           {}", client.socket_path.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| "(unset)".into())),
    ];
    if host::WINDOWS {
        if let Some(path) = client.socket_path.clone().filter(|s| !s.is_empty()) {
            lines.push(format!("named pipe       {}", host::pipe_name(&path)));
        }
    }
    lines.push(format!("socket usable    {}", if client.socket_ok() { "yes" } else { "no, using the CLI" }));
    lines.push(format!(
        "config           {}",
        Config::path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "(no HERDR_PLUGIN_CONFIG_DIR)".into())
    ));
    lines.push(format!(
        "state            {}",
        state_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "(no HERDR_PLUGIN_STATE_DIR)".into())
    ));
    lines.push(format!("preview          {}", pyjson::py_str(&config.preview)));
    lines.push(format!("refresh          {}ms", config.refresh_ms));
    lines.push(format!("stdin is a tty   {}", if isatty(0) { "yes" } else { "no" }));
    let snapshot = match client.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            lines.push(format!("herdr            unreachable: {}", error));
            out(&(lines.join("\n") + "\n"));
            return 1;
        }
    };
    let items = build_items(&snapshot);
    let version = match snapshot.as_dict().and_then(|s| s.get("version")) {
        Some(value) => pyjson::py_str(value),
        None => "?".into(),
    };
    lines.push(format!("herdr            {}", version));
    lines.push(format!(
        "rows             {} ({} workspaces, {} tabs, {} agents)",
        items.len(),
        count(snapshot.get("workspaces")),
        count(snapshot.get("tabs")),
        count(snapshot.get("agents")),
    ));
    if config.actions {
        lines.push(format!("action rows      {}", load_actions(client).len()));
    }
    out(&(lines.join("\n") + "\n"));
    0
}

fn optional(value: &Option<String>) -> Value {
    value.clone().map(Value::str).unwrap_or(Value::Null)
}

fn list(client: &mut HerdrClient) -> crate::client::Result<i32> {
    let snapshot = client.snapshot()?;
    let payload: Vec<Value> = build_items(&snapshot)
        .iter()
        .map(|item| {
            let mut map = Map::new();
            map.insert("kind", Value::str(item.kind));
            map.insert("key", Value::str(item.key.clone()));
            map.insert("title", Value::str(item.title.clone()));
            map.insert("subtitle", Value::str(item.subtitle.clone()));
            map.insert("workspace", Value::str(item.workspace_label.clone()));
            map.insert("tab_id", optional(&item.tab_id));
            map.insert("pane_id", optional(&item.pane_id));
            map.insert("agent", optional(&item.agent));
            map.insert("status", Value::str(item.status.clone()));
            map.insert("tab", item.tab_number_value.clone().unwrap_or(Value::Null));
            map.insert("focused", Value::Bool(item.focused));
            Value::Dict(map)
        })
        .collect();
    out(&(pyjson::dumps_indent(&Value::List(payload), 2) + "\n"));
    Ok(0)
}

fn milliseconds(started: std::time::Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn bench(client: &mut HerdrClient, config: Config) -> crate::client::Result<i32> {
    let started = std::time::Instant::now();
    let snapshot = client.snapshot()?;
    let fetch_ms = milliseconds(started);
    let started = std::time::Instant::now();
    let pool = Pool::build(&snapshot, &config);
    let build_ms = milliseconds(started);
    let theme = config.bar_theme(None);
    let mut bar = Bar::new(client.clone(), config, Recents::new(None), theme);
    bar.bootstrap(Ok(pool), Vec::new())?;
    let width = std::env::var("COLUMNS").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
    let height = std::env::var("LINES").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
    let started = std::time::Instant::now();
    bar.benchmark_first_frame(width, height);
    let draw_ms = milliseconds(started);
    out(&format!("snapshot fetch  {:.3} ms\nitem build      {:.3} ms\nfirst frame     {:.3} ms\n", fetch_ms, build_ms, draw_ms));
    Ok(0)
}

fn target_exists(snapshot: &Value, item: &Item) -> bool {
    let has = |list: &str, key: &str, expected: &str| {
        snapshot.get(list).list_or_empty().iter().any(|entry| entry.get(key).as_str() == Some(expected))
    };
    if item.kind == KIND_SPACE {
        return has("workspaces", "workspace_id", &item.workspace_id);
    }
    if item.kind == KIND_AGENT {
        return item.pane_id.as_deref().is_some_and(|id| has("agents", "pane_id", id));
    }
    if item.kind == KIND_PANE {
        return item.pane_id.as_deref().is_some_and(|id| has("panes", "pane_id", id));
    }
    item.tab_id.as_deref().is_none_or(|id| has("tabs", "tab_id", id))
}

pub fn main(args: Vec<String>) -> i32 {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    if has("--help") || has("-h") {
        out(USAGE);
        return 0;
    }
    if has("--version") {
        out(&format!("herdr-bar {}\n", VERSION));
        return 0;
    }
    if has("--open") {
        return open_bar();
    }

    if has("--start-titles") || has("--watch-titles") || has("--stop-titles") {
        if args[0] == "--watch-titles" {
            let Some(token) = args.get(1) else {
                eprintln!("herdr-bar: --watch-titles needs a descriptor or -");
                return 1;
            };
            if token == title_watcher::LOCK_BY_NAME {
                return title_watcher::watch(None);
            }
            return match crate::pystr::parse_int(token) {
                Some(fd) => title_watcher::watch(Some(fd as i64)),
                None => {
                    eprintln!("herdr-bar: invalid literal for int() with base 10: {}", crate::pyjson::str_repr(token));
                    1
                }
            };
        }
        if args[0] == "--stop-titles" {
            if let Err(message) = title_watcher::stop() {
                eprintln!("herdr-bar: {}", message);
                return 1;
            }
        } else {
            title_watcher::start(has("--resume"));
        }
        return 0;
    }

    let config = Config::load();
    let mut client = HerdrClient::from_env();

    if has("--doctor") {
        return doctor(&mut client, &config);
    }
    if has("--list") {
        return match list(&mut client) {
            Ok(code) => code,
            Err(error) => fail(&error.message),
        };
    }
    if has("--bench") {
        return match bench(&mut client, config) {
            Ok(code) => code,
            Err(error) => fail(&error.message),
        };
    }

    if !isatty(0) || !isatty(1) {
        return fail("needs a terminal; run it from Herdr with `plugin pane open`");
    }

    // Overlap the snapshot with the optional font and action lookups.
    if config.agent_icons.as_str() == Some("auto") {
        icons::prefetch();
    }
    let fetch_config = config.clone();
    // The plugin actions, when asked for, are a third read of their own.
    let actions = config.actions.then(|| {
        let mut client = client.clone();
        std::thread::spawn(move || load_actions(&mut client))
    });
    // The answer comes back over a channel so the thread can go on to free
    // the parsed snapshot while the bar draws.
    let (fetched, fetch) = std::sync::mpsc::channel();
    let mut fetch_client = client.clone();
    std::thread::spawn(move || {
        let mut answer = Vec::new();
        // Nothing to compare against yet, so this always reads a snapshot.
        let snapshot = fetch_client.snapshot_since(&mut answer).map(|snapshot| snapshot.unwrap_or(Value::Null));
        let pool = snapshot.as_ref().map(|snapshot| Pool::build(snapshot, &fetch_config)).map_err(|error| error.clone());
        let _ = fetched.send((pool, answer));
        if let Ok(snapshot) = &snapshot {
            crate::snapshot_cache::save(snapshot);
        }
        drop(snapshot);
    });

    let recents = Recents::new(state_path());
    let appearance_pending = config.selection_background.as_str() == Some("auto") || !config.colors.contains_key("muted");
    let theme = config.bar_theme(None);

    let mouse = config.mouse;
    let cached = crate::snapshot_cache::load().map(|snapshot| Pool::build(&snapshot, &config));
    let (pool, answer, initial_refresh) = match cached {
        Some(pool) => (Ok(pool), Vec::new(), Some(fetch)),
        None => {
            let (pool, answer) = fetch.recv().expect("the snapshot thread panicked");
            (pool, answer, None)
        }
    };
    // Never dropped: the process ends right after, and freeing thousands of
    // rows one by one would only delay the exit (Bar owns nothing to flush).
    let mut bar = std::mem::ManuallyDrop::new(Bar::new(client, config, recents, theme));
    if let Some(refresh) = initial_refresh {
        bar.set_initial_refresh(refresh);
    }
    if let Err(error) = bar.bootstrap(pool, answer) {
        title_watcher::start(false);
        return fail(&error.message);
    }

    let chosen = {
        let mut terminal = match Terminal::enter(mouse) {
            Ok(terminal) => terminal,
            Err(error) => return fail(&host::os_error_str(&error)),
        };
        // Paint without waiting for optional lookups or a terminal reply.
        bar.draw(&mut terminal);
        if appearance_pending {
            terminal.write(crate::sequences::APPEARANCE_QUERY);
            terminal.flush();
        }
        bar.theme.agent_icons = icons::enabled(&bar.config.agent_icons);
        if let Some(actions) = actions {
            bar.install_actions(actions.join().unwrap_or_default());
        }
        title_watcher::start(false);
        bar.run(&mut terminal, appearance_pending)
    };

    let Some(chosen) = chosen else { return 0 };
    let item = bar.pool[chosen].clone();
    if item.kind == KIND_ACTION {
        // Recents stay as they were: an action is not a place to come back to.
        return match run_action(&mut bar.client, &item, in_popup()) {
            Ok(()) => 0,
            Err(error) => fail(&error.message),
        };
    }
    let snapshot = match bar.client.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => return fail(&error.message),
    };
    crate::snapshot_cache::save(&snapshot);
    if !target_exists(&snapshot, &item) {
        return fail("selected row is no longer available");
    }
    if let Err(error) = jump(&mut bar.client, &item) {
        return fail(&error.message);
    }
    let current_key = bar.current_key.clone();
    let current_title = bar.current_title.clone();
    if let Some(current) = current_key.filter(|k| !k.is_empty()) {
        if current != item.key {
            bar.recents.touch(&current, &current_title);
        }
    }
    bar.recents.touch(&item.key, &item.title);
    bar.recents.save();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_cached_agent_is_not_a_live_target() {
        let snapshot = crate::testutil::snapshot();
        let item = build_items(&snapshot).into_iter().find(|item| item.kind == KIND_AGENT).unwrap();
        assert!(target_exists(&snapshot, &item));
        let mut closed = snapshot.clone();
        if let Some(Value::List(agents)) = closed.as_dict_mut().and_then(|map| map.get_mut("agents")) {
            agents.retain(|agent| agent.get("pane_id").as_str() != item.pane_id.as_deref());
        }
        assert!(!target_exists(&closed, &item));
    }
}
