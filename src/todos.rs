//! The todo list behind the bar's `&` filter: a plain markdown file.
//!
//! `~/.config/herdr/todos.md` holds one `- title` line per todo, with its
//! context indented below it. Anything above the first todo (a heading, say)
//! is kept as written. The file is the only copy: every change reads it,
//! applies the change and writes it back in one rename.
//!
//! A note line `<agent>: <session id>` links the todo to an agent session:
//! `omp`, `pi`, `claude` or `codex`. With no id after the colon, the bar starts
//! a new session for it, in the folder a `dir: <path>` line names.
//! A done todo stays in the file as a `- [x] title` line.
//!
//! The bar dates the todos it adds with a `created: YYYY-MM-DD` line, and the
//! ones it marks done with a `completed: YYYY-MM-DD` line, in local time.

use crate::auto_title::is_session_id;
use crate::items::clean_str;
use crate::mru::{create_temp, write_atomic};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Todo {
    pub title: String,
    pub note: String,
    pub done: bool,
}

pub fn default_path() -> Option<PathBuf> {
    crate::pyos::home().map(|home| PathBuf::from(home).join(".config").join("herdr").join("todos.md"))
}

/// The text before the first todo, and the todos.
fn parse(text: &str) -> (String, Vec<Todo>) {
    let mut preamble = String::new();
    let mut todos: Vec<Todo> = Vec::new();
    for line in text.lines() {
        if let Some(title) = line.strip_prefix("- ") {
            let (done, title) = match title.strip_prefix("[x] ").or_else(|| title.strip_prefix("[X] ")) {
                Some(title) => (true, title),
                None => (false, title),
            };
            todos.push(Todo { title: clean_str(title), note: String::new(), done });
        } else if let Some(todo) = todos.last_mut() {
            todo.note.push_str(line.strip_prefix("  ").unwrap_or(line));
            todo.note.push('\n');
        } else {
            preamble.push_str(line);
            preamble.push('\n');
        }
    }
    for todo in &mut todos {
        todo.note = todo.note.trim_start_matches('\n').trim_end().to_string();
    }
    (preamble, todos)
}

fn render(preamble: &str, todos: &[Todo]) -> String {
    let mut out = preamble.to_string();
    for todo in todos {
        out.push_str(&format!("- {}{}\n", if todo.done { "[x] " } else { "" }, todo.title));
        for line in todo.note.lines() {
            if !line.is_empty() {
                out.push_str("  ");
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn read(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("cannot read {}: {}", path.display(), error)),
    }
}

/// The todos in `path`; a missing file is an empty list.
pub fn load(path: &Path) -> Result<Vec<Todo>, String> {
    Ok(parse(&read(path)?).1)
}

/// Load the list and apply `change`; when it reports a change, save. Returns
/// the list and whether it changed.
pub fn update(path: &Path, change: impl FnOnce(&mut Vec<Todo>) -> bool) -> Result<(Vec<Todo>, bool), String> {
    let (preamble, mut todos) = parse(&read(path)?);
    if !change(&mut todos) {
        return Ok((todos, false));
    }
    // Write through a symlink, so a file linked into a synced folder stays
    // linked, even before the file it points at exists.
    let target = match std::fs::read_link(path) {
        Ok(link) => path.parent().map(|dir| dir.join(&link)).unwrap_or(link),
        Err(_) => path.to_path_buf(),
    };
    write_atomic(&target, ".todos-", ".md", render(&preamble, &todos).as_bytes())
        .map_err(|error| format!("cannot save {}: {}", path.display(), error))?;
    Ok((todos, true))
}

/// The text an editor opens: the title, a blank line, then the note.
pub fn to_text(todo: &Todo) -> String {
    if todo.note.is_empty() {
        format!("{}\n", todo.title)
    } else {
        format!("{}\n\n{}\n", todo.title, todo.note)
    }
}

/// `to_text` read back: the first non-blank line is the title, the rest the
/// note. The title is empty when the text is.
pub fn from_text(text: &str) -> (String, String) {
    let text = text.trim_start();
    let (title, rest) = text.split_once('\n').unwrap_or((text, ""));
    (clean_str(title), rest.trim_start_matches(['\n', '\r']).trim_end().to_string())
}

/// The note's first written line, for the row. The session link is for the
/// bar, not the reader, so it is skipped.
pub fn summary(note: &str) -> String {
    note.lines()
        .filter(|line| {
            parse_link(line).is_none() && parse_dir(line).is_none() && parse_tags(line).is_none() && !is_date_line(line)
        })
        .map(clean_str)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

const DIR_PREFIX: &str = "dir:";

fn parse_dir(line: &str) -> Option<&str> {
    line.trim().strip_prefix(DIR_PREFIX).map(str::trim).filter(|dir| !dir.is_empty())
}

/// The folder on the note's first `dir:` line: where a new session starts.
pub fn dir(note: &str) -> Option<&str> {
    note.lines().find_map(parse_dir)
}

/// The note line that names the folder a todo's sessions start in.
pub fn dir_line(dir: &str) -> String {
    format!("{} {}", DIR_PREFIX, dir)
}

const TAGS: &str = "tags:";

/// A word as a tag: lowercase, without a leading `#`. None when nothing is
/// left, or when it holds a separator a `tags:` line splits on.
pub fn tag(word: &str) -> Option<String> {
    let tag = word.trim().trim_start_matches('#').to_lowercase();
    (!tag.is_empty() && !tag.contains(|c: char| c == ',' || c.is_whitespace())).then_some(tag)
}

fn parse_tags(line: &str) -> Option<Vec<String>> {
    let list = line.trim().strip_prefix(TAGS)?;
    let mut tags: Vec<String> = Vec::new();
    for word in list.split(|c: char| c == ',' || c.is_whitespace()).filter_map(tag) {
        if !tags.contains(&word) {
            tags.push(word);
        }
    }
    Some(tags)
}

/// The tags on the note's first `tags:` line (`tags: work, game`).
pub fn tags(note: &str) -> Vec<String> {
    note.lines().find_map(parse_tags).unwrap_or_default()
}

/// The note line that tags a todo.
pub fn tags_line(tags: &[String]) -> String {
    format!("{} {}", TAGS, tags.join(", "))
}

/// A `#tag` word typed with a title: `#` then a letter, so `#42` stays an
/// issue number.
pub fn typed_tag(word: &str) -> Option<String> {
    word.strip_prefix('#').filter(|rest| rest.starts_with(char::is_alphabetic)).and_then(tag)
}

/// Typed text as a title and the tags its `#tag` words name. Text that is
/// all tags is all title.
pub fn split_tags(text: &str) -> (String, Vec<String>) {
    let mut title: Vec<&str> = Vec::new();
    let mut tags: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match typed_tag(word) {
            Some(tag) if !tags.contains(&tag) => tags.push(tag),
            Some(_) => {}
            None => title.push(word),
        }
    }
    if tags.is_empty() || title.is_empty() {
        return (clean_str(text), Vec::new());
    }
    (clean_str(&title.join(" ")), tags)
}

const CREATED: &str = "created:";
const COMPLETED: &str = "completed:";

/// The date on a `prefix` line, when it is a `YYYY-MM-DD` date.
fn parse_date<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.trim().strip_prefix(prefix).map(str::trim).filter(|date| day_number(date).is_some())
}

fn is_date_line(line: &str) -> bool {
    parse_date(line, CREATED).is_some() || parse_date(line, COMPLETED).is_some()
}

/// The note line that dates a new todo.
pub fn created_line(date: &str) -> String {
    format!("{} {}", CREATED, date)
}

/// The date on the note's first `completed:` line.
pub fn completed(note: &str) -> Option<&str> {
    note.lines().find_map(|line| parse_date(line, COMPLETED))
}

/// `note` ending in a `completed:` line for `date`. A todo opened again by
/// hand may still have an old one; it goes.
pub fn with_completed(note: &str, date: &str) -> String {
    let kept: Vec<&str> = note.lines().filter(|line| parse_date(line, COMPLETED).is_none()).collect();
    let kept = kept.join("\n");
    let line = format!("{} {}", COMPLETED, date);
    if kept.trim().is_empty() {
        line
    } else {
        format!("{}\n{}", kept.trim_end(), line)
    }
}

/// Whole days from the `created:` date to the `completed:` one, or to
/// `today` while the todo is open. None when a date is missing. An end
/// before the start, after a hand edit say, counts as 0.
pub fn days_open(todo: &Todo, today: Option<&str>) -> Option<i64> {
    let created = day_number(todo.note.lines().find_map(|line| parse_date(line, CREATED))?)?;
    let end = if todo.done { completed(&todo.note)? } else { today? };
    Some((day_number(end)? - created).max(0))
}

/// Days since 1970-01-01 for a `YYYY-MM-DD` date, or None for anything
/// else. A day past its month's end (`02-31`) rolls into the next month.
fn day_number(date: &str) -> Option<i64> {
    let bytes = date.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(at, byte)| if at == 4 || at == 7 { *byte == b'-' } else { byte.is_ascii_digit() });
    if !shaped {
        return None;
    }
    let number = |range: std::ops::Range<usize>| date[range].parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's days_from_civil: counting years from March puts the
    // leap day last.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

/// Today's local date as `YYYY-MM-DD`, or None if the clock cannot say.
pub fn today() -> Option<String> {
    let (year, month, day) = crate::host::local_date()?;
    Some(format!("{:04}-{:02}-{:02}", year, month, day))
}

/// The agents a todo can link to, by the word its link line starts with.
/// Each names its sessions with a uuid.
pub const SESSION_KINDS: [&str; 4] = ["omp", "pi", "claude", "codex"];

/// A todo's link to an agent session. No id yet means `^j` starts one.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub kind: &'static str,
    pub id: Option<String>,
}

/// `<agent>:` or `<agent>: <session id>`. Anything else after the colon is
/// prose ("claude: try the other fix"), not a link.
fn parse_link(line: &str) -> Option<Link> {
    let (kind, rest) = line.trim().split_once(':')?;
    let kind = *SESSION_KINDS.iter().find(|known| **known == kind)?;
    match rest.trim() {
        "" => Some(Link { kind, id: None }),
        id if is_session_id(id) => Some(Link { kind, id: Some(id.to_string()) }),
        _ => None,
    }
}

/// The note's first link line.
pub fn link(note: &str) -> Option<Link> {
    note.lines().find_map(parse_link)
}

/// The note line that links a todo to a `kind` session.
pub fn session_line(kind: &str, session_id: &str) -> String {
    format!("{}: {}", kind, session_id)
}

/// `note` with its first link line naming the `kind` session `session_id`.
pub fn with_session(note: &str, kind: &str, session_id: &str) -> String {
    let mut linked = false;
    let lines: Vec<String> = note
        .lines()
        .map(|line| {
            if !linked && parse_link(line).is_some() {
                linked = true;
                session_line(kind, session_id)
            } else {
                line.to_string()
            }
        })
        .collect();
    lines.join("\n")
}

/// A random version 4 uuid, for an agent that takes its session id up front.
/// `RandomState` is seeded from the OS, which is all the randomness std offers.
pub fn new_session_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let random = || std::collections::hash_map::RandomState::new().build_hasher().finish() as u128;
    let bits = (random() << 64) | random();
    let bits = (bits & !(0xfu128 << 76)) | (0x4u128 << 76);
    let bits = (bits & !(0x3u128 << 62)) | (0x2u128 << 62);
    let hex = format!("{:032x}", bits);
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// Open `todo` in `$VISUAL`, `$EDITOR` or `vi`, and return what was saved.
///
/// The command goes through `sh`, as git does, so an editor set with its
/// arguments (`code --wait`) works. The caller owns the terminal around it.
pub fn edit(todo: &Todo) -> Result<(String, String), String> {
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "vi".into());
    let (path, file) = create_temp(&std::env::temp_dir(), "herdr-todo-", ".md").map_err(|e| e.to_string())?;
    drop(file);
    let result = (|| {
        std::fs::write(&path, to_text(todo)).map_err(|e| e.to_string())?;
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{} \"$1\"", editor))
            .arg("sh")
            .arg(&path)
            .status()
            .map_err(|e| format!("cannot start {}: {}", editor, e))?;
        if !status.success() {
            return Err(format!("{} exited with {}; todo unchanged", editor, status));
        }
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        Ok(from_text(&text))
    })();
    let _ = std::fs::remove_file(&path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{env_lock, EnvVars, TempDir};

    fn todo(title: &str, note: &str) -> Todo {
        Todo { title: title.into(), note: note.into(), done: false }
    }

    #[test]
    fn a_done_todo_is_a_checked_task_and_keeps_its_note() {
        let dir = TempDir::new();
        let path = dir.path().join("todos.md");
        std::fs::write(&path, "- open\n- [X] shipped\n  why\n").unwrap();
        let list = load(&path).unwrap();
        assert_eq!(list[1], Todo { title: "shipped".into(), note: "why".into(), done: true });
        assert!(!list[0].done);
        update(&path, |l| {
            l[0].done = true;
            true
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "- [x] open\n- [x] shipped\n  why\n");
    }

    #[test]
    fn a_missing_file_is_an_empty_list() {
        let dir = TempDir::new();
        assert_eq!(load(&dir.path().join("todos.md")), Ok(Vec::new()));
    }

    #[test]
    fn the_file_is_readable_markdown_and_keeps_its_heading() {
        let dir = TempDir::new();
        let path = dir.path().join("herdr").join("todos.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# Todos\n\n- first\n").unwrap();
        update(&path, |l| {
            l.push(todo("second", "why:\n\n  - nested bullet\nend"));
            true
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# Todos\n\n- first\n- second\n  why:\n\n    - nested bullet\n  end\n"
        );
        assert_eq!(load(&path).unwrap(), vec![todo("first", ""), todo("second", "why:\n\n  - nested bullet\nend")]);
        update(&path, |l| {
            l.retain(|t| t.title != "first");
            true
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Todos\n\n- second\n  why:\n\n    - nested bullet\n  end\n");
        std::fs::write(&path, "- untouched\n").unwrap();
        assert_eq!(update(&path, |_| false).unwrap(), (vec![todo("untouched", "")], false));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "- untouched\n");
    }

    #[cfg(unix)]
    #[test]
    fn saving_keeps_a_symlink_in_place() {
        let dir = TempDir::new();
        let real = dir.path().join("synced.md");
        let link = dir.path().join("todos.md");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        update(&link, |l| {
            l.push(todo("a", ""));
            true
        })
        .unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "- a\n");
    }

    #[test]
    fn editor_text_round_trips() {
        for (title, note) in [("call bob", ""), ("ship it", "first\n\n  indented\nlast")] {
            assert_eq!(from_text(&to_text(&todo(title, note))), (title.to_string(), note.to_string()));
        }
        assert_eq!(from_text("\n\n  Title  \r\nnote\n\n"), ("Title".into(), "note".into()));
        assert_eq!(from_text("   \n"), (String::new(), String::new()));
    }

    #[test]
    fn summary_is_the_first_written_line() {
        assert_eq!(summary("\n\n  details here\nmore"), "details here");
        assert_eq!(summary(""), "");
        assert_eq!(summary("omp: 01a21e61-e3b8-7000-8784-abaa478534e2\nwhy"), "why");
        assert_eq!(summary("claude:\nwhy"), "why");
        assert_eq!(summary("claude: try the other fix"), "claude: try the other fix");
        assert_eq!(summary("omp:\ndir: ~/work/app\nwhy"), "why");
        assert_eq!(summary("created: 2026-12-01\ncompleted: 2026-12-02\nwhy"), "why");
        assert_eq!(summary("created: soon"), "created: soon", "not a date, so prose");
        assert_eq!(summary("tags: work\nwhy"), "why");
    }

    #[test]
    fn dates_count_days_across_months_and_leap_years() {
        assert_eq!(day_number("1970-01-01"), Some(0));
        assert_eq!(day_number("2000-03-01"), Some(11_017));
        assert_eq!(day_number("2024-02-29"), Some(19_782));
        for bad in ["", "2026-1-01", "2026-13-01", "2026-00-10", "2026-01-32", "2026-+1-01", "2026/01/01", "２０２６-01-01"] {
            assert_eq!(day_number(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn days_open_runs_from_created_to_completed_or_today() {
        let open = todo("a", "why\ncreated: 2024-02-27");
        assert_eq!(days_open(&open, Some("2024-03-01")), Some(3), "through a leap day");
        assert_eq!(days_open(&open, Some("2024-02-27")), Some(0));
        assert_eq!(days_open(&open, Some("2024-02-01")), Some(0), "never negative");
        assert_eq!(days_open(&open, None), None);
        let done = Todo { done: true, ..todo("a", "created: 2026-11-20\ncompleted: 2026-11-25") };
        assert_eq!(days_open(&done, Some("2030-01-01")), Some(5), "a done todo stops counting");
        let undated = Todo { done: true, ..todo("a", "created: 2026-11-20") };
        assert_eq!(days_open(&undated, Some("2026-11-25")), None);
        assert_eq!(days_open(&todo("a", ""), Some("2026-11-25")), None);
    }

    #[test]
    fn completing_again_keeps_one_completed_line() {
        assert_eq!(with_completed("", "2026-12-02"), "completed: 2026-12-02");
        let note = "why\ncompleted: 2026-11-01\ncreated: 2026-10-01\n";
        assert_eq!(with_completed(note, "2026-12-02"), "why\ncreated: 2026-10-01\ncompleted: 2026-12-02");
        assert_eq!(completed(&with_completed(note, "2026-12-02")), Some("2026-12-02"));
    }

    #[test]
    fn today_is_a_local_date() {
        let today = today().expect("the clock has a date");
        assert!(day_number(&today).is_some(), "{today}");
    }

    #[test]
    fn the_first_dir_line_names_the_folder() {
        assert_eq!(dir(&format!("why\n{}\ndir: /other", dir_line("~/work/app"))), Some("~/work/app"));
        assert_eq!(dir("dir:\nwhy"), None);
        assert_eq!(dir("why"), None);
    }

    #[test]
    fn the_first_tags_line_names_the_tags() {
        assert_eq!(tags("why\n  tags: Work, #game  game,, home\ntags: other"), ["work", "game", "home"]);
        assert_eq!(tags(&tags_line(&["work".into(), "game".into()])), ["work", "game"]);
        assert!(tags("tags:\nwhy").is_empty());
        assert!(tags("why").is_empty());
    }

    #[test]
    fn typed_hash_words_become_tags() {
        assert_eq!(split_tags("fix login #Work"), ("fix login".into(), vec!["work".to_string()]));
        assert_eq!(split_tags("#game  sell screen #work #game"), ("sell screen".into(), vec!["game".into(), "work".into()]));
        assert_eq!(split_tags("fix #42 now"), ("fix #42 now".into(), vec![]), "a number is not a tag");
        assert_eq!(split_tags("a # b"), ("a # b".into(), vec![]));
        assert_eq!(split_tags("#game #work"), ("#game #work".into(), vec![]), "no title, so it is all title");
        assert_eq!(typed_tag("work"), None, "a tag is typed with #");
    }

    #[test]
    fn the_first_link_line_names_the_agent_and_session() {
        let id = "01a21e61-e3b8-7000-8784-abaa478534e2";
        let linked = |kind: &'static str| Some(Link { kind, id: Some(id.to_string()) });
        assert_eq!(link(&session_line("omp", id)), linked("omp"));
        assert_eq!(link(&format!("context\n  codex:  {}  \nomp: {}", id, id)), linked("codex"));
        assert_eq!(link("claude: try the other fix\npi:"), Some(Link { kind: "pi", id: None }), "prose is not a link");
        assert_eq!(link("omp: not-an-id"), None);
        assert_eq!(link("gemini:"), None);
        assert_eq!(link("no link"), None);
    }

    #[test]
    fn a_new_session_fills_in_the_empty_link() {
        let id = "01a21e61-e3b8-7000-8784-abaa478534e2";
        assert_eq!(with_session("why\nclaude:\n\nclaude:", "claude", id), format!("why\nclaude: {}\n\nclaude:", id));
        let first = new_session_id();
        assert!(is_session_id(&first) && first.as_bytes()[14] == b'4', "{first}");
        assert!(matches!(first.as_bytes()[19], b'8' | b'9' | b'a' | b'b'), "{first}");
        assert_ne!(first, new_session_id());
    }

    #[cfg(unix)]
    #[test]
    fn edit_runs_the_editor_with_its_arguments_and_reads_the_result() {
        let _lock = env_lock();
        let mut env = EnvVars::new();
        env.remove("VISUAL").set("EDITOR", "f() { printf 'New title\\n\\nlonger note\\n' > \"$2\"; }; f --flag");
        assert_eq!(edit(&todo("old", "")), Ok(("New title".into(), "longer note".into())));
        env.set("EDITOR", "false");
        assert!(edit(&todo("old", "")).unwrap_err().contains("unchanged"));
    }
}