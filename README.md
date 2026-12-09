# herdr-bar

[![ci](https://github.com/Vyogami/herdr-bar/actions/workflows/ci.yml/badge.svg)](https://github.com/Vyogami/herdr-bar/actions/workflows/ci.yml)

A Cmd+K command bar for [Herdr](https://herdr.dev). Jump to any agent, tab,
pane or workspace, resume a past chat in its original folder, or start an agent
in any folder, from one popup.

![Herdr command bar listing tabs, panes and agents with fuzzy search, a tree layout, a folder launcher and chat history resume](assets/demo.gif)

Fork of [jeffarese/herdr-bar](https://github.com/jeffarese/herdr-bar) (MIT),
now maintained on its own.

## What it does

- **Fuzzy search** over agents, tabs, panes and workspaces. It matches title,
  folder, agent, branch and tab number.
- **Live status** using Herdr's own glyphs and colors, refreshed while open.
- **Chat history** for Copilot, Claude, Codex and Antigravity. Resume a chat in
  the folder it started in, or pick another folder.
- **Folder launcher.** Pick a folder, an agent and a place, and the agent starts
  there. The last choice is remembered.
- **Worktrees.** List, open, create and remove git worktrees of the focused repo.
- **Settings.** Edit or validate configs, reload, and toggle plugins.
- **Auto tab titles** from agent task titles, and optional status in the tab bar.
- **Fast.** One Rust binary. Warm opens paint a cached snapshot while the live
  one loads. About 24 ms to first frame on a session with 2,000 rows.

## Install

```bash
herdr plugin install Vyogami/herdr-bar
```

Bind a key in Herdr's `config.toml`:

```toml
[[keys.command]]
key = "prefix+k"
type = "plugin_action"
command = "herdr-bar.open"
description = "command bar"
```

Run `herdr server reload-config`, then press `prefix+k`.

Needs Herdr 0.9.0 or newer on macOS, Linux or Windows. Install downloads a
release binary and verifies its checksum. If that fails it builds from source
with Rust 1.88+. Set `HERDR_BAR_BUILD=source` to always build.

### Physical Cmd+K

Terminals do not pass Cmd to programs, so map it to `ctrl+alt+k` and bind that:

```toml
key = ["prefix+k", "ctrl+alt+k"]
```

| Terminal | Setting |
| --- | --- |
| Ghostty | `keybind = cmd+k=text:\x1b[107;7u` |
| kitty | `map cmd+k send_text all \x1b[107;7u` |
| WezTerm | `{ key = "k", mods = "CMD", action = wezterm.action.SendString("\x1b[107;7u") }` |
| iTerm2 | Settings, Keys, `⌘K`, Send Escape Sequence, `[107;7u` |
| Terminal.app | Not possible, use `prefix+k` |

This replaces the terminal's own Cmd+K (usually clear scrollback).

## Using it

Type to search. Space separates terms and all must match.

| Key | Does |
| --- | --- |
| `↑` `↓`, `ctrl+p` `ctrl+n` | move |
| `k` `j` | move, when the query is empty or the list is focused |
| `g` `G`, `Home` `End` | first, last |
| `PgUp` `PgDn`, `ctrl+u` `ctrl+d` | half a page |
| `←` `→` | fold or unfold a workspace in tree layout |
| `alt+1` to `alt+9` | run Enter on the nth visible row |
| `enter` | jump, run, or resume the selected row |
| `tab` `shift+tab` | cycle the filter |
| `esc` | back one step, then close |
| `ctrl+r` | rename the selected tab |
| `ctrl+f` | pick another folder for the selected chat |
| `ctrl+enter` | ask for skipped launch or resume choices |
| `backspace` on an empty query | clear the filter, then arm closing the tab |
| `delete` | arm closing the selected tab |
| `?` on an empty query | list keys, prefixes and the icon legend |
| wheel, click | move, select. Click again to jump |

Focus moves between the search field and the results with `↓` and `/`. The
footer shows `[SEARCH]` or `[LIST]`.

### Prefixes

Type a prefix on an empty query to filter. All are remappable.

| Prefix | Shows |
| --- | --- |
| `@` | agents |
| `%`, `:p` | panes |
| `$` | plain tabs |
| `!` | rows that need you |
| `>`, `:h` | all chats |
| `:c`, `:cl`, `:cx`, `:ag` | Copilot, Claude, Codex, Antigravity chats |
| `+`, `:d` | folder launcher |
| `:w` | worktrees |
| `:s` | settings |
| `:e` | plugin actions, with `"actions": true` |

Finish `:c` with Space or Enter, since `:cl` and `:cx` share its start.

### Chats

Each row has the title, folder and time since last activity. Search accepts
tokens anywhere in the query:

| Token | Keeps |
| --- | --- |
| `in:<text>` | chats whose folder contains the text |
| `agent:<name>` | `copilot`, `claude`, `codex` or `agy` (a prefix is enough) |
| `since:<n>m\|h\|d\|w` | chats active within that time |
| `open:` | chats already open in a running agent |

Example: `in:api agent:claude since:1w login`.

After moving into the list, `s` cycles the sort between date and name, and `n`
or `d` picks one. Pressing the active key flips direction. `alt+s` and `alt+d`
do the same from the search field. `/` returns to typing.

Antigravity chats are read with the `sqlite3` command from
`~/.gemini/antigravity-cli/conversation_summaries.db`. Set `ANTIGRAVITY_CLI_DIR`
to move it. Without `sqlite3` there are none.

### Launcher

`+` or `:d` opens a folder prompt. Type a path (`~` works, `tab` completes),
press Enter, pick an agent, then pick a new tab or workspace. Git repos under
`launch_roots` are listed even with an empty query.

To skip pickers, set `launch_agent`, `launch_place`, or per-folder rules:

```json
{ "launch_agent_by_folder": { "~/work": "claude", "~/work/api": "codex" } }
```

The most specific folder wins. If your terminal sends Ctrl+Enter as plain
Enter, set `"ask_key": "ctrl+y"`.

### Worktrees

`:w` lists worktrees of the focused pane's repo with markers: `●` open in Herdr,
`here`, `main`, `merged`, `dirty`, `missing`. Enter jumps or opens. `+ new
worktree` asks for a branch and a base. `ctrl+x` removes one after
confirmation. It never forces, and refuses dirty worktrees and the main
checkout.

### Settings

`:s` lists config files, validate and reload, the Herdr version, and one row
per plugin to enable or disable. Herdr has no command that sets a value, so
theme and sound settings are changed in Herdr itself.

### Layout

`"layout": "tree"` groups rows under their workspace, like Herdr's Go to
picker:

```
 ● ▣ pacebeats                  ⌂ Check weekly e…
 · ├─ ▭ server                  ⌂ pacebeats
 ● └─ ✦ Redesign week loading…  ⌂ pacebeats        ✦ claude
```

### Ordering

With no query: recent rows first, then rows needing attention (blocked, done,
working), then the rest. The tab you are in is never first. With a query: best
fuzzy score, ties by recency, then status.

## Auto tab titles

Unnamed Claude, Codex, Pi, OmO, OpenCode, Copilot and Antigravity tabs take
their agent's task title. The watcher checks every two seconds, even while the
bar is closed.

- Your names win. Custom tab, pane and agent names are never overwritten, and
  renaming a tab opts it out.
- If another enabled renaming plugin is detected, all automatic changes stop.
  List private ones in `tab_renaming_plugins`.
- By default a title stays with its session. Set `"follow_new_sessions": true`
  to let the next session in a pane take over.
- Antigravity needs `herdr integration install antigravity-cli`.
- Several Claude config dirs need the Claude hook installed in each, and listing
  in `claude_config_dirs`.
- Stop or resume with `herdr plugin action invoke herdr-bar.stop-titles` and
  `herdr-bar.start-titles`. Opt out with `"auto_titles": false`.

### Status in tab names

With `"tab_status": true`, tabs with an agent lead with its logo and status:

```
  ◐ Repair OAuth callbacks     ◉ Review spec.md     ✓ 3
```

Labels are rewritten only when a status changes. Herdr draws tab labels as
plain text, so glyphs take the tab's color. Turning it off restores names the
watcher still owns.

## Icons

`"icons"` sets the small icons before rows and in columns: `"unicode"`
(default), `"nerd"` (needs a Nerd Font) or `"none"`. `?` shows the legend.

Agent logos in the agent column use the Herdr Agent Icons Max font from
[herdr-radar](https://github.com/hhdebb/herdr-radar) (MIT):

```bash
# macOS. On Linux use ~/.local/share/fonts and run fc-cache -f
curl -fsSL -o ~/Library/Fonts/HerdrAgentIconsMax-Regular.ttf \
  https://raw.githubusercontent.com/hhdebb/herdr-radar/main/dist/HerdrAgentIconsMax-Regular.ttf
```

Map it in your terminal. Ghostty: `font-codepoint-map = U+E1A0-U+E1B7=Herdr Agent Icons Max`.
kitty: `symbol_map U+E1A0-U+E1B7 Herdr Agent Icons Max`. Without the font the bar
falls back to text labels. Force with `"agent_icons": "font"` or `"none"`.

## Configuring

Write `config.json` in `herdr plugin config-dir herdr-bar`. Everything is
optional.

| Key | Default | Meaning |
| --- | --- | --- |
| `mouse` | `true` | click and wheel |
| `layout` | `"list"` | `"list"` or `"tree"` |
| `icons` | `"unicode"` | `"unicode"`, `"nerd"` or `"none"` |
| `agent_icons` | `"auto"` | `"auto"`, `"font"` or `"none"` |
| `status_symbols` | `"auto"` | `"dots"`, `"symbols"`, or `"auto"` to follow Herdr's `[ui] status_indicators` |
| `refresh_ms` | `900` | how often the open bar re-reads the session |
| `workspaces` | `"auto"` | show workspace rows: `true`, `false`, or on with more than one workspace |
| `running_time` | `true` | per-row running time. `false` also opens faster |
| `scope` | `"all"` | opening filter: `"agent"`, `"pane"`, `"tab"`, `"blocked"`, `"action"` or `"all"` |
| `select_current` | `false` | open with the current row selected |
| `actions` | `false` | list plugin actions as rows |
| `hide_by_default` | `["action", "history"]` | kinds hidden in Everything while the query is empty |
| `prefixes` | see above | map a prefix to a scope, or `null` to remove it |
| `prefix_defaults` | `true` | `false` uses only your `prefixes` |
| `show_prefix_hints` | `true` | `false` shows key hints on an empty query |
| `launch_place` | `"ask"` | `"tab"` or `"workspace"` skips the destination picker |
| `launch_agent` | `"ask"` | `"last"` or an agent kind skips the agent picker |
| `launch_agent_by_folder` | `{}` | folder to agent kind, longest match wins |
| `launch_roots` | `["~"]` | folders searched for git repos |
| `launch_depth` | `4` | levels to search below each root (1 to 12) |
| `launch_ignore` | common cache and media dirs | folder names the search skips |
| `ask_key` | `"ctrl+enter"` | key that shows skipped choices |
| `selection_background` | `"auto"` | `"auto"`, `"none"`, hex, or 0-255 |
| `auto_titles` | `true` | automatic task titles |
| `lowercase_titles` | `false` | lowercase generated titles |
| `follow_new_sessions` | `false` | let a new session take over a title |
| `tab_status` | `false` | status in tab names |
| `tab_renaming_plugins` | `[]` | extra plugin IDs that suppress automatic renames |
| `claude_config_dirs` | `[]` | extra Claude config directories |
| `colors` | `{}` | role to `#rrggbb`, ANSI name or 0-255 |

`prefixes` accepts `all`, `agent`, `pane`, `tab`, `blocked`, `action`,
`history`, `copilot`, `claude`, `codex`, `agy`, `launch`, `worktree` and
`settings`. `?` is reserved. Example:

```json
{ "icons": "nerd", "prefixes": { ">": "history", ":e": "action", ":h": null } }
```

Color roles: `accent`, `match`, `text`, `muted`, `blocked`, `working`, `done`,
`idle`, `unknown`, and `agent_<name>`. Colors default to plain ANSI so the bar
follows your terminal theme.

Popup size is set by Herdr. Override per invocation with
`herdr plugin pane open --plugin herdr-bar --entrypoint bar --placement popup --width 60% --height 50%`.

## Development

```bash
git clone https://github.com/Vyogami/herdr-bar
cd herdr-bar
HERDR_BAR_BUILD=source sh scripts/install.sh   # Rust 1.88+
herdr plugin link .                            # link does not build

cargo test --release
HERDR_BAR_PARITY_ONLY=bar-rename cargo test --test parity   # one scenario
HERDR_BAR_PARITY_BLESS=1 cargo test --test parity           # accept an intended UI change
bin/herdr-bar --doctor                         # diagnostics
bin/herdr-bar --list                           # rows as JSON
bin/herdr-bar --bench                          # timings
```

`tests/parity.rs` drives the binary on a pseudo-terminal against a fake Herdr
and compares every screen, repaint and request with `tests/parity/golden.json`.
Nothing needs a Herdr server. When a UI change is intended, bless the golden and
review its diff.

`herdr plugin log list --plugin herdr-bar` shows what Herdr logged on launch.

## License

MIT. See [LICENSE](LICENSE).
