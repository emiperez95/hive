//! File persistence for favorites, todos, and session restore.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Escape newlines for single-line file storage
pub(crate) fn escape_newlines(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

/// Unescape newlines from file storage
pub(crate) fn unescape_newlines(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => result.push('\n'),
                Some('\\') => result.push('\\'),
                Some(other) => {
                    result.push('\\');
                    result.push(other);
                }
                None => result.push('\\'),
            }
        } else {
            result.push(c);
        }
    }
    result
}

/// Get the hive home directory: ~/.hive/
///
/// In unit tests it is a folder that is not there, so they neither read nor write the files of
/// whoever runs them: a log line of a test once went into the real log on every `cargo test`.
pub(crate) fn hive_home() -> Option<PathBuf> {
    if cfg!(test) {
        return Some("/nonexistent/hive-unit-tests".into());
    }
    dirs::home_dir().map(|p| p.join(".hive"))
}

/// Get the cache directory for hive: ~/.hive/cache/
pub(crate) fn cache_dir() -> Option<PathBuf> {
    hive_home().map(|p| p.join("cache"))
}

/// An exclusive `flock` on `<cache>/<name>` (created if missing), held until the returned
/// file is dropped; the kernel frees it with its holder. Waits at most `max`, then
/// `None`. Most callers go on unlocked then, rather than hang on a stuck holder;
/// `greeting::lock` must not.
pub(crate) fn lock_cache_file(name: &str, max: std::time::Duration) -> Option<std::fs::File> {
    let dir = cache_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    lock_file(&dir.join(name), max)
}

/// One line with the time in `<cache>/<name>`. Best effort: a log is there to be read by a person.
pub(crate) fn append_log(name: &str, line: &str) {
    let file = cache_dir().and_then(|d| {
        let mut o = fs::OpenOptions::new();
        o.append(true).create(true).open(d.join(name)).ok()
    });
    if let Some(mut f) = file {
        let now = chrono::Local::now().format("%F %T");
        let _ = f.write_all(format!("{now} {line}\n").as_bytes());
    }
}

/// The lock of a state file, held across a load-modify-save of it (`conversations.lock`,
/// `frozen.lock`, `worktrees.lock`, `projects.lock`). Never across a tmux call or a hook:
/// others wait for it. `None` after 2s, and the caller writes all the same: what it just
/// loaded is fresh, and a change made without the lock is better than one not made.
#[must_use]
pub(crate) fn write_lock(name: &str) -> Option<std::fs::File> {
    let lock = lock_cache_file(name, std::time::Duration::from_secs(2));
    if lock.is_none() {
        crate::common::debug::debug_log(&format!("{name} not taken: writing without it"));
    }
    lock
}

/// Set while the TUI owns the screen: a line printed there lands on what it drew, and stays.
pub(crate) static SCREEN_TAKEN: AtomicBool = AtomicBool::new(false);

/// Said by a `load` that goes on with an empty state. The TUI says it in its footer.
pub(crate) fn warn_unparsed(path: &Path, e: &dyn std::fmt::Display) {
    if !SCREEN_TAKEN.load(Ordering::Relaxed) {
        eprintln!("Warning: failed to parse {}: {e}", path.display());
    }
}

/// The state file at `path`, read in order to change it and save it again. No file yet is an
/// empty state. One that is there and can't be read or parsed is an error: the forgiving
/// `load`s answer empty for it, and saving that would replace everything the file holds.
pub(crate) fn read_to_change<T: Default>(
    path: &Path,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> anyhow::Result<T> {
    let why = match fs::read_to_string(path) {
        Ok(text) => match parse(&text) {
            Ok(state) => return Ok(state),
            Err(why) => why,
        },
        // A link to a file that is not there now (another disk) is not "no file yet".
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
            return Ok(T::default())
        }
        Err(e) => e.to_string(),
    };
    anyhow::bail!(
        "{} can't be read: {why}. Left as it is: fix it, or move it away to start empty",
        crate::common::projects::abbrev_home(&path.to_string_lossy())
    )
}

/// [`read_to_change`] of a JSON file in the cache directory. serde's reason names the line.
pub(crate) fn read_json_to_change<T: Default + serde::de::DeserializeOwned>(
    path: Option<PathBuf>,
) -> anyhow::Result<T> {
    let path = path.ok_or_else(|| anyhow::anyhow!("Cannot determine cache directory"))?;
    read_to_change(&path, |text| {
        serde_json::from_str(text).map_err(|e| e.to_string())
    })
}

pub(crate) fn lock_file(path: &std::path::Path, max: std::time::Duration) -> Option<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .ok()?;
    let start = std::time::Instant::now();
    loop {
        // SAFETY: `file` is an open descriptor we own for the whole call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(file);
        }
        if start.elapsed() >= max {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Get the path to the favorites file
pub fn get_favorites_file_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("favorites.txt"))
}

/// Load favorite session names from disk
pub fn load_favorite_sessions() -> HashSet<String> {
    let Some(path) = get_favorites_file_path() else {
        return HashSet::new();
    };
    let Ok(file) = fs::File::open(&path) else {
        return HashSet::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// Save favorite session names to disk
pub fn save_favorite_sessions(sessions: &HashSet<String>) {
    let Some(path) = get_favorites_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::File::create(&path) {
        for name in sessions {
            let _ = writeln!(file, "{}", name);
        }
    }
}

/// Session name -> its todos.
pub type Todos = HashMap<String, Vec<String>>;

/// Get the path to the session todos file
pub fn get_todos_file_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("todos.txt"))
}

/// The session todos, to show: what can't be read is left out. To change them: [`edit_todos`].
pub fn load_session_todos() -> Todos {
    get_todos_file_path().map_or_else(Todos::new, |p| load_todos_from(&p))
}

fn load_todos_from(path: &Path) -> Todos {
    let text = fs::read(path).unwrap_or_default();
    parse_todos(&String::from_utf8_lossy(&text)).0
}

/// `session\ttodo` lines, and the number of the first that is none.
fn parse_todos(text: &str) -> (Todos, Option<usize>) {
    let (mut todos, mut bad) = (Todos::new(), None);
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match line.split_once('\t') {
            Some((name, todo)) => todos
                .entry(name.to_string())
                .or_default()
                .push(unescape_newlines(todo)),
            None => bad = bad.or(Some(i + 1)),
        }
    }
    (todos, bad)
}

/// A todo file to change and save, or its error ([`read_to_change`]): also for a line that is
/// no todo, which the save would drop.
fn todos_to_change(path: Option<PathBuf>) -> anyhow::Result<(PathBuf, Todos)> {
    let path = path.ok_or_else(|| anyhow::anyhow!("Cannot determine cache directory"))?;
    let todos = read_to_change(&path, |text| match parse_todos(text) {
        (todos, None) => Ok(todos),
        (_, Some(line)) => Err(format!(
            "line {line} has no tab between the session and the todo"
        )),
    })?;
    Ok((path, todos))
}

/// Why one of the todo files can't be read, if one can't.
pub fn unreadable_todos() -> Option<anyhow::Error> {
    [get_todos_file_path(), get_completed_todos_file_path()]
        .into_iter()
        .find_map(|p| todos_to_change(p).err())
}

/// Load the active todos, apply `f` and save, under a lock. An error from `f`, or a file that
/// can't be read, saves nothing.
pub fn edit_active_todos<R>(f: impl FnOnce(&mut Todos) -> anyhow::Result<R>) -> anyhow::Result<R> {
    edit_todo_file(get_todos_file_path(), f)
}

fn edit_todo_file<R>(
    path: Option<PathBuf>,
    f: impl FnOnce(&mut Todos) -> anyhow::Result<R>,
) -> anyhow::Result<R> {
    let _lock = write_lock("todos.lock");
    let (path, mut todos) = todos_to_change(path)?;
    let out = f(&mut todos)?;
    save_todos_to(&path, &todos)?;
    Ok(out)
}

/// [`edit_active_todos`], for a change of both lists: `f` gets the active and the done ones.
/// Neither is saved when one of them can't be read.
pub fn edit_todos<R>(
    f: impl FnOnce(&mut Todos, &mut Todos) -> anyhow::Result<R>,
) -> anyhow::Result<R> {
    let _lock = write_lock("todos.lock");
    let (active_path, mut active) = todos_to_change(get_todos_file_path())?;
    let (done_path, mut done) = todos_to_change(get_completed_todos_file_path())?;
    let count = |t: &Todos| t.values().map(Vec::len).sum::<usize>();
    let before = count(&done);
    let out = f(&mut active, &mut done)?;
    // The list that a todo moves to first: stopped in between, it is in both, not in none.
    if count(&done) > before {
        save_todos_to(&done_path, &done)?;
        save_todos_to(&active_path, &active)?;
    } else {
        save_todos_to(&active_path, &active)?;
        save_todos_to(&done_path, &done)?;
    }
    Ok(out)
}

/// `name\ttodo`, one per line. Written to a temporary file and renamed: one cut short would be
/// a file that can't be read.
fn save_todos_to(path: &Path, todos: &Todos) -> anyhow::Result<()> {
    let mut lines = String::new();
    for (name, items) in todos {
        if name.contains(['\t', '\n', '\r']) {
            anyhow::bail!("a session name can't have a tab or a line break: {name:?}");
        }
        for item in items {
            lines += &format!("{name}\t{}\n", escape_newlines(item));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("txt.{}.tmp", std::process::id()));
    fs::write(&tmp, lines)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Get the path to the restore file for session persistence across restarts
pub fn get_restore_file_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("restore.txt"))
}

/// Get the path to the auto-approve sessions file
pub fn get_auto_approve_file_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("auto-approve.txt"))
}

/// Load auto-approve session names from disk
pub fn load_auto_approve_sessions() -> HashSet<String> {
    let Some(path) = get_auto_approve_file_path() else {
        return HashSet::new();
    };
    let Ok(file) = fs::File::open(&path) else {
        return HashSet::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// Save auto-approve session names to disk
pub fn save_auto_approve_sessions(sessions: &HashSet<String>) {
    let Some(path) = get_auto_approve_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::File::create(&path) {
        for name in sessions {
            let _ = writeln!(file, "{}", name);
        }
    }
}

/// Get the path to the muted sessions file
pub fn get_muted_file_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("muted.txt"))
}

/// Load muted session names from disk
pub fn load_muted_sessions() -> HashSet<String> {
    let Some(path) = get_muted_file_path() else {
        return HashSet::new();
    };
    let Ok(file) = fs::File::open(&path) else {
        return HashSet::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// Save muted session names to disk
pub fn save_muted_sessions(sessions: &HashSet<String>) {
    let Some(path) = get_muted_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::File::create(&path) {
        for name in sessions {
            let _ = writeln!(file, "{}", name);
        }
    }
}

/// Path to the muted-projects file (project keys whose notifications are silenced).
/// Unlike per-session mute, this is a remembered per-project preference: every
/// session of the project — including ones created later — is silenced.
pub fn get_muted_projects_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("muted-projects.txt"))
}

/// Load the set of muted project keys.
pub fn load_muted_projects() -> HashSet<String> {
    let Some(path) = get_muted_projects_path() else {
        return HashSet::new();
    };
    let Ok(file) = fs::File::open(&path) else {
        return HashSet::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// Persist the set of muted project keys.
pub fn save_muted_projects(projects: &HashSet<String>) {
    let Some(path) = get_muted_projects_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::File::create(&path) {
        for key in projects {
            let _ = writeln!(file, "{}", key);
        }
    }
}

/// Get the path to the skipped sessions file
pub fn get_skipped_file_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("skipped.txt"))
}

/// Load skipped session names from disk
pub fn load_skipped_sessions() -> HashSet<String> {
    let Some(path) = get_skipped_file_path() else {
        return HashSet::new();
    };
    let Ok(file) = fs::File::open(&path) else {
        return HashSet::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// Save skipped session names to disk
pub fn save_skipped_sessions(sessions: &HashSet<String>) {
    let Some(path) = get_skipped_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::File::create(&path) {
        for name in sessions {
            let _ = writeln!(file, "{}", name);
        }
    }
}

/// Un-skip a session if it is skipped, logging the toggle. Switching to a session
/// means you're using it, so it should re-enter cycling. Returns true if it changed.
pub fn unskip_session(name: &str) -> bool {
    let mut skipped = load_skipped_sessions();
    if skipped.remove(name) {
        save_skipped_sessions(&skipped);
        crate::common::activity::log_skip(name, false);
        true
    } else {
        false
    }
}

/// Get the path to the global mute flag file
pub fn get_global_mute_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("muted-global"))
}

/// Check if global mute is enabled (file existence)
pub fn is_globally_muted() -> bool {
    get_global_mute_path().map(|p| p.exists()).unwrap_or(false)
}

/// Get the path to the completed todos file
pub fn get_completed_todos_file_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("todos-done.txt"))
}

/// The completed todos, to show, as [`load_session_todos`].
pub fn load_completed_todos() -> Todos {
    get_completed_todos_file_path().map_or_else(Todos::new, |p| load_todos_from(&p))
}

/// Rename session names across all persistence files (favorites, skipped, muted, auto-approve,
/// restore, todos, completed todos). Takes a map of old_name → new_name.
pub fn migrate_session_names(renames: &HashMap<String, String>) {
    if renames.is_empty() {
        return;
    }

    // Helper: rename entries in a HashSet-based file
    let migrate_set = |load: fn() -> HashSet<String>, save: fn(&HashSet<String>)| {
        let old = load();
        let new: HashSet<String> = old
            .into_iter()
            .map(|name| renames.get(&name).cloned().unwrap_or(name))
            .collect();
        save(&new);
    };

    migrate_set(load_favorite_sessions, save_favorite_sessions);
    migrate_set(load_skipped_sessions, save_skipped_sessions);
    migrate_set(load_muted_sessions, save_muted_sessions);
    migrate_set(load_auto_approve_sessions, save_auto_approve_sessions);

    // Restore file (Vec-based, one name per line)
    {
        if let Some(path) = get_restore_file_path() {
            if let Ok(content) = fs::read_to_string(&path) {
                let lines: Vec<String> = content
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| renames.get(l).map(|s| s.as_str()).unwrap_or(l).to_string())
                    .collect();
                if let Ok(mut file) = fs::File::create(&path) {
                    for name in &lines {
                        let _ = writeln!(file, "{}", name);
                    }
                }
            }
        }
    }

    // Todos (tab-separated: name\ttodo)
    let rename = |todos: &mut Todos| {
        for (old, new) in renames {
            if let Some(items) = todos.remove(old) {
                todos.entry(new.clone()).or_default().extend(items);
            }
        }
    };
    // Each on its own: this runs once, so a file that can't be changed must not keep the other
    // under the old names.
    for path in [get_todos_file_path(), get_completed_todos_file_path()] {
        if let Err(e) = edit_todo_file(path, |todos| {
            rename(todos);
            Ok(())
        }) {
            crate::common::debug::debug_log(&format!("todos keep their old session names: {e}"));
        }
    }
}

/// Set global mute state (creates or removes the flag file)
pub fn set_global_mute(enabled: bool) {
    let Some(path) = get_global_mute_path() else {
        return;
    };
    if enabled {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::File::create(&path);
    } else {
        let _ = fs::remove_file(&path);
    }
}

// --- Path-parameterized helpers for testability ---

#[cfg(test)]
/// Load a set of names from a file (one per line)
pub(crate) fn load_set_from(path: &std::path::Path) -> HashSet<String> {
    let Ok(file) = fs::File::open(path) else {
        return HashSet::new();
    };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect()
}

#[cfg(test)]
/// Save a set of names to a file (one per line)
pub(crate) fn save_set_to(path: &std::path::Path, sessions: &HashSet<String>) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::File::create(path) {
        for name in sessions {
            let _ = writeln!(file, "{}", name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use std::sync::atomic::{AtomicU64, Ordering};
    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("hive-test-{}-{}", std::process::id(), id));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    // --- escape / unescape ---

    #[test]
    fn unit_tests_stay_out_of_the_real_hive_home() {
        let real = dirs::home_dir().unwrap().join(".hive");
        for dir in [hive_home(), cache_dir(), crate::common::modes::modes_dir()] {
            assert!(!dir.unwrap().starts_with(&real));
        }
        append_log("unit-test.log", "a line that goes nowhere");
        assert!(!real.join("cache/unit-test.log").exists());
    }

    #[test]
    fn test_escape_no_special_chars() {
        assert_eq!(escape_newlines("hello world"), "hello world");
    }

    #[test]
    fn test_escape_newline() {
        assert_eq!(escape_newlines("line1\nline2"), "line1\\nline2");
    }

    #[test]
    fn test_escape_backslash() {
        assert_eq!(escape_newlines("path\\to"), "path\\\\to");
    }

    #[test]
    fn test_escape_both() {
        assert_eq!(escape_newlines("a\\b\nc"), "a\\\\b\\nc");
    }

    #[test]
    fn test_unescape_no_special_chars() {
        assert_eq!(unescape_newlines("hello world"), "hello world");
    }

    #[test]
    fn test_unescape_newline() {
        assert_eq!(unescape_newlines("line1\\nline2"), "line1\nline2");
    }

    #[test]
    fn test_unescape_backslash() {
        assert_eq!(unescape_newlines("path\\\\to"), "path\\to");
    }

    #[test]
    fn test_unescape_trailing_backslash() {
        assert_eq!(unescape_newlines("end\\"), "end\\");
    }

    #[test]
    fn test_unescape_unknown_escape() {
        assert_eq!(unescape_newlines("\\t"), "\\t");
    }

    #[test]
    fn test_escape_unescape_roundtrip() {
        let original = "line1\nline2\\path\nline3";
        assert_eq!(unescape_newlines(&escape_newlines(original)), original);
    }

    #[test]
    fn test_escape_unescape_empty() {
        assert_eq!(unescape_newlines(&escape_newlines("")), "");
    }

    // --- set load/save ---

    #[test]
    fn test_save_and_load_set() {
        let dir = temp_dir();
        let path = dir.join("test-set.txt");

        let mut set = HashSet::new();
        set.insert("session-a".to_string());
        set.insert("session-b".to_string());

        save_set_to(&path, &set);
        let loaded = load_set_from(&path);

        assert_eq!(loaded, set);
        cleanup(&dir);
    }

    #[test]
    fn test_load_set_missing_file() {
        let path = PathBuf::from("/nonexistent/path/file.txt");
        let loaded = load_set_from(&path);
        assert!(loaded.is_empty());
    }

    #[test]
    fn test_save_set_empty() {
        let dir = temp_dir();
        let path = dir.join("empty-set.txt");

        save_set_to(&path, &HashSet::new());
        let loaded = load_set_from(&path);

        assert!(loaded.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn test_load_set_ignores_blank_lines() {
        let dir = temp_dir();
        let path = dir.join("blanks.txt");
        fs::write(&path, "alpha\n\n  \nbeta\n").unwrap();

        let loaded = load_set_from(&path);
        assert_eq!(loaded.len(), 2);
        assert!(loaded.contains("alpha"));
        assert!(loaded.contains("beta"));
        cleanup(&dir);
    }

    #[test]
    fn test_save_set_overwrites() {
        let dir = temp_dir();
        let path = dir.join("overwrite.txt");

        let mut set1 = HashSet::new();
        set1.insert("old".to_string());
        save_set_to(&path, &set1);

        let mut set2 = HashSet::new();
        set2.insert("new".to_string());
        save_set_to(&path, &set2);

        let loaded = load_set_from(&path);
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains("new"));
        cleanup(&dir);
    }

    // --- todos load/save ---

    #[test]
    fn test_save_and_load_todos() {
        let dir = temp_dir();
        let path = dir.join("todos.txt");

        let mut todos = HashMap::new();
        todos.insert(
            "s1".to_string(),
            vec!["fix bug".to_string(), "write tests".to_string()],
        );
        todos.insert("s2".to_string(), vec!["deploy".to_string()]);

        save_todos_to(&path, &todos).unwrap();
        let loaded = load_todos_from(&path);

        assert_eq!(loaded["s1"].len(), 2);
        assert!(loaded["s1"].contains(&"fix bug".to_string()));
        assert!(loaded["s1"].contains(&"write tests".to_string()));
        assert_eq!(loaded["s2"], vec!["deploy"]);
        cleanup(&dir);
    }

    #[test]
    fn test_load_todos_missing_file() {
        let path = PathBuf::from("/nonexistent/todos.txt");
        let loaded = load_todos_from(&path);
        assert!(loaded.is_empty());
    }

    #[test]
    fn test_todos_with_newlines_roundtrip() {
        let dir = temp_dir();
        let path = dir.join("todos-newlines.txt");

        let mut todos = HashMap::new();
        todos.insert(
            "s1".to_string(),
            vec!["line1\nline2".to_string(), "simple".to_string()],
        );

        save_todos_to(&path, &todos).unwrap();
        let loaded = load_todos_from(&path);

        assert_eq!(loaded["s1"].len(), 2);
        assert!(loaded["s1"].contains(&"line1\nline2".to_string()));
        assert!(loaded["s1"].contains(&"simple".to_string()));
        cleanup(&dir);
    }

    #[test]
    fn test_todos_with_backslashes_roundtrip() {
        let dir = temp_dir();
        let path = dir.join("todos-backslash.txt");

        let mut todos = HashMap::new();
        todos.insert("s1".to_string(), vec!["path\\to\\file".to_string()]);

        save_todos_to(&path, &todos).unwrap();
        let loaded = load_todos_from(&path);

        assert_eq!(loaded["s1"], vec!["path\\to\\file"]);
        cleanup(&dir);
    }

    #[test]
    fn test_todos_ignores_blank_lines() {
        let dir = temp_dir();
        let path = dir.join("todos-blanks.txt");
        fs::write(&path, "s1\ttodo1\n\n  \ns2\ttodo2\n").unwrap();

        let loaded = load_todos_from(&path);
        assert_eq!(loaded.len(), 2);
        cleanup(&dir);
    }

    #[test]
    fn test_todos_ignores_lines_without_tab() {
        let dir = temp_dir();
        let path = dir.join("todos-notab.txt");
        fs::write(&path, "s1\ttodo1\nbadline\ns2\ttodo2\n").unwrap();

        let loaded = load_todos_from(&path);
        assert_eq!(loaded.len(), 2);
        assert!(!loaded.contains_key("badline"));
        cleanup(&dir);
    }

    // --- set with emoji session names ---

    #[test]
    fn test_set_with_emoji_names() {
        let dir = temp_dir();
        let path = dir.join("emoji-set.txt");

        let mut set = HashSet::new();
        set.insert("🐝 hive".to_string());
        set.insert("🌳 [clear] CSD-2527".to_string());

        save_set_to(&path, &set);
        let loaded = load_set_from(&path);

        assert_eq!(loaded, set);
        cleanup(&dir);
    }

    #[test]
    fn a_todo_file_is_read_whole_or_not_to_change() {
        let dir = temp_dir();
        let path = dir.join("todos.txt");
        let read = |text: &[u8]| {
            fs::write(&path, text).unwrap();
            todos_to_change(Some(path.clone())).map(|(_, t)| t)
        };
        assert!(read(b"").unwrap().is_empty());
        assert_eq!(read(b"s\ta\n\n  \ns\tb").unwrap()["s"], ["a", "b"]);
        assert_eq!(read(b"s\ta\r\n").unwrap()["s"], ["a"]);
        let e = read(b"s\ta\n\nno tab\ns\tb\n").unwrap_err().to_string();
        assert!(e.contains("line 3 has no tab"), "{e}");
        assert!(read(b"s\t\xff\n").is_err());
        // To show, the rest is there.
        assert_eq!(load_todos_from(&path)["s"].len(), 1);
        let bad: Todos = [("a\nb".to_string(), vec!["x".to_string()])].into();
        assert!(save_todos_to(&path, &bad).is_err());
        cleanup(&dir);
    }

    #[test]
    fn test_todos_with_emoji_session_names() {
        let dir = temp_dir();
        let path = dir.join("emoji-todos.txt");

        let mut todos = HashMap::new();
        todos.insert("🐝 hive".to_string(), vec!["add tests".to_string()]);

        save_todos_to(&path, &todos).unwrap();
        let loaded = load_todos_from(&path);

        assert_eq!(loaded["🐝 hive"], vec!["add tests"]);
        cleanup(&dir);
    }
}
