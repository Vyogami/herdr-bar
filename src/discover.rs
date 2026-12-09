//! Git repositories under the launch roots, for the launcher's folder stage.
//!
//! A directory holding a `.git` entry (a directory, or a file for worktrees)
//! is a repo and is not searched further. The scan runs on a background
//! thread; the last result is cached in the plugin state directory so the
//! next launcher paints it at once.

use crate::config::Config;
use crate::fuzzy::{match_prepared, split_query, Prepared, Term};
use crate::pyjson::{self, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const CACHE_FILE: &str = "discover.json";
const TTL_SECS: u64 = 600;
const MAX_REPOS: usize = 5000;
const RECENT_BOOST: i64 = 10_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Repo {
    pub path: String,
    /// Seconds since the epoch of the repo's `.git` entry.
    pub mtime: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub roots: Vec<PathBuf>,
    pub depth: usize,
    pub ignore: Vec<String>,
}

impl Settings {
    pub fn from_config(config: &Config) -> Settings {
        Settings {
            roots: config.launch_roots.iter().map(|r| PathBuf::from(crate::pyos::expanduser(r))).collect(),
            depth: config.launch_depth,
            ignore: config.launch_ignore.clone(),
        }
    }

    fn key(&self) -> String {
        format!("{:?}|{}|{:?}", self.roots, self.depth, self.ignore)
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Walk the roots breadth-limited by `depth`, collecting repos.
pub fn scan(settings: &Settings) -> Vec<Repo> {
    let mut repos = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = settings.roots.iter().filter(|r| r.is_absolute()).map(|r| (r.clone(), 0)).collect();
    while let Some((dir, level)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut children = Vec::new();
        let mut git = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == ".git" {
                git = Some(entry.path());
                break;
            }
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir && level < settings.depth && !name.starts_with('.') && !settings.ignore.iter().any(|i| *i == *name) {
                children.push(entry.path());
            }
        }
        if let Some(git) = git {
            let mtime = std::fs::metadata(&git)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Ok(path) = dir.into_os_string().into_string() {
                repos.push(Repo { path, mtime });
            }
            if repos.len() >= MAX_REPOS {
                break;
            }
        } else {
            stack.extend(children.into_iter().map(|c| (c, level + 1)));
        }
    }
    repos.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.path.cmp(&b.path)));
    repos
}

fn load_cache(path: &Path, key: &str) -> Option<(u64, Vec<Repo>)> {
    let value = pyjson::read_file(path)?;
    let map = value.as_dict()?;
    if map.get("key")?.as_str()? != key {
        return None;
    }
    let at = map.get("at")?.as_int()?.max(0) as u64;
    let repos = map
        .get("repos")?
        .list_or_empty()
        .iter()
        .filter_map(|r| {
            let r = r.list_or_empty();
            Some(Repo { path: r.first()?.as_str()?.to_string(), mtime: r.get(1)?.as_int()?.max(0) as u64 })
        })
        .collect();
    Some((at, repos))
}

fn save_cache(path: &Path, key: &str, repos: &[Repo]) {
    let mut map = Map::new();
    map.insert("key", Value::str(key));
    map.insert("at", Value::Int(now_secs() as i128));
    let rows = repos.iter().map(|r| Value::List(vec![Value::str(r.path.clone()), Value::Int(r.mtime as i128)])).collect();
    map.insert("repos", Value::List(rows));
    let _ = crate::mru::write_atomic(path, ".discover-", ".json", pyjson::dumps(&Value::Dict(map), false).as_bytes());
}

/// Cached repos now, a fresh scan in the background when the cache is stale.
pub struct Discovery {
    repos: Arc<Mutex<Arc<Vec<Repo>>>>,
    generation: Arc<AtomicUsize>,
    seen: usize,
}

impl Discovery {
    pub fn start(state_dir: Option<PathBuf>, settings: Settings) -> Discovery {
        let cache = state_dir.map(|d| d.join(CACHE_FILE));
        let key = settings.key();
        let cached = cache.as_deref().and_then(|p| load_cache(p, &key));
        let fresh = cached.as_ref().is_some_and(|(at, _)| now_secs().saturating_sub(*at) < TTL_SECS);
        let repos = Arc::new(Mutex::new(Arc::new(cached.map(|(_, r)| r).unwrap_or_default())));
        let generation = Arc::new(AtomicUsize::new(0));
        if !fresh && !settings.roots.is_empty() {
            let (repos, generation) = (repos.clone(), generation.clone());
            std::thread::spawn(move || {
                let found = scan(&settings);
                if let Some(path) = &cache {
                    save_cache(path, &key, &found);
                }
                if let Ok(mut slot) = repos.lock() {
                    *slot = Arc::new(found);
                }
                generation.fetch_add(1, Ordering::Release);
            });
        }
        Discovery { repos, generation, seen: 0 }
    }

    pub fn repos(&self) -> Arc<Vec<Repo>> {
        self.repos.lock().map(|r| r.clone()).unwrap_or_default()
    }

    /// True once when a scan finished since the last call.
    pub fn changed(&mut self) -> bool {
        let now = self.generation.load(Ordering::Acquire);
        let changed = now != self.seen;
        self.seen = now;
        changed
    }
}

/// Typed absolute or `~` paths keep the plain folder completion.
pub fn is_path_text(text: &str) -> bool {
    text.starts_with('~') || Path::new(text).is_absolute()
}

fn relative(path: &str, home: &str) -> String {
    match Path::new(path).strip_prefix(home) {
        Ok(rest) if !rest.as_os_str().is_empty() => rest.to_string_lossy().into_owned(),
        _ => path.to_string(),
    }
}

/// Recents and discovered repos for `text`, best first. Empty text: recents,
/// then repos by newest `.git`. Otherwise a fuzzy match over the path
/// relative to home, with recents boosted. Only existing folders are kept.
pub fn candidates(text: &str, recents: &[String], repos: &[Repo], home: &str, limit: usize) -> Vec<String> {
    let terms: Vec<Term> = split_query(text).iter().map(|t| Term::new(t)).collect();
    let score = |path: &str| -> Option<i64> {
        let field = Prepared::new(&relative(path, home));
        terms.iter().try_fold(0i64, |sum, term| match_prepared(term, &field).map(|m| sum + m.score))
    };
    let mut scored: Vec<(i64, String)> = Vec::new();
    for recent in recents {
        let shown = crate::items::shorten_path(recent).to_lowercase();
        let loose = recent.to_lowercase().contains(&text.to_lowercase()) || shown.contains(&text.to_lowercase());
        if let Some(points) = score(recent).or(loose.then_some(0)) {
            scored.push((points + RECENT_BOOST, recent.clone()));
        }
    }
    // Repos arrive newest first; the stable sort keeps that among equal scores.
    for repo in repos {
        if let Some(points) = score(&repo.path) {
            scored.push((points, repo.path.clone()));
        }
    }
    if !text.trim().is_empty() {
        scored.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    }
    let mut seen = std::collections::HashSet::new();
    scored
        .into_iter()
        .map(|(_, path)| path)
        .filter(|path| Path::new(path).is_absolute() && seen.insert(path.clone()) && Path::new(path).is_dir())
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::time::Duration;

    fn tree() -> (TempDir, String) {
        let dir = TempDir::new();
        let root = dir.path().to_str().unwrap().to_string();
        for repo in ["work/alpha", "work/deep/beta", "node_modules/gamma", "a/b/c/d/e/toodeep"] {
            std::fs::create_dir_all(dir.path().join(repo).join(".git")).unwrap();
        }
        // A worktree has a .git file, and a repo is not searched further.
        std::fs::create_dir_all(dir.path().join("wt")).unwrap();
        std::fs::write(dir.path().join("wt/.git"), "gitdir: x").unwrap();
        std::fs::create_dir_all(dir.path().join("work/alpha/nested/.git")).unwrap();
        std::fs::create_dir_all(dir.path().join(".hidden/repo/.git")).unwrap();
        (dir, root)
    }

    fn settings(root: &str, depth: usize) -> Settings {
        Settings { roots: vec![PathBuf::from(root)], depth, ignore: vec!["node_modules".into()] }
    }

    #[cfg(unix)]
    #[test]
    fn scan_finds_repos_and_worktrees_without_descending_or_ignored_dirs() {
        let (_dir, root) = tree();
        let mut found: Vec<String> = scan(&settings(&root, 4)).into_iter().map(|r| r.path.replace(&root, "")).collect();
        found.sort();
        assert_eq!(found, ["/work/alpha", "/work/deep/beta", "/wt"]);
        let shallow: Vec<String> = scan(&settings(&root, 1)).into_iter().map(|r| r.path.replace(&root, "")).collect();
        assert_eq!(shallow, ["/wt"]);
    }

    #[test]
    fn cache_round_trips_and_is_keyed_by_settings() {
        let dir = TempDir::new();
        let path = dir.path().join(CACHE_FILE);
        let repos = vec![Repo { path: "/x/y".into(), mtime: 7 }];
        save_cache(&path, "k", &repos);
        assert_eq!(load_cache(&path, "k").unwrap().1, repos);
        assert!(load_cache(&path, "other").is_none());
    }

    #[test]
    fn discovery_serves_the_cache_then_publishes_a_fresh_scan() {
        let (_dir, root) = tree();
        let state = TempDir::new();
        let s = settings(&root, 4);
        save_cache(&state.path().join(CACHE_FILE), &s.key(), &[Repo { path: "/old".into(), mtime: 1 }]);
        // Fresh cache: no rescan, so it is served as is.
        let mut cached = Discovery::start(Some(state.path().into()), s.clone());
        assert_eq!(cached.repos()[0].path, "/old");
        assert!(!cached.changed());
        // No cache: scans in the background.
        let empty = TempDir::new();
        let mut live = Discovery::start(Some(empty.path().into()), s);
        for _ in 0..200 {
            if live.changed() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(live.repos().len(), 3);
        assert!(empty.path().join(CACHE_FILE).exists());
    }

    #[test]
    fn empty_query_lists_recents_then_newest_repos_and_a_query_matches_relative_paths() {
        let (_dir, root) = tree();
        let repos = vec![
            Repo { path: format!("{root}/work/alpha"), mtime: 9 },
            Repo { path: format!("{root}/work/deep/beta"), mtime: 5 },
            Repo { path: format!("{root}/wt"), mtime: 1 },
        ];
        let recent = vec![format!("{root}/wt")];
        let all = candidates("", &recent, &repos, &root, 50);
        assert_eq!(all, [format!("{root}/wt"), format!("{root}/work/alpha"), format!("{root}/work/deep/beta")]);
        let found = candidates("beta", &recent, &repos, &root, 50);
        assert_eq!(found, [format!("{root}/work/deep/beta")]);
        assert_eq!(candidates("w", &recent, &repos, &root, 50)[0], format!("{root}/wt"));
        assert!(candidates("zzz", &[], &repos, &root, 50).is_empty());
    }
}
