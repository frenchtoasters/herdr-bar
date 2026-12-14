//! The bar itself: state, key handling, and the draw loop.

use crate::age::{elapsed_seconds_many, pid_for};
use crate::client::{HerdrClient, Result};
use crate::config::Config;
use crate::fuzzy::{match_prepared, split_query, Match, Term};
use crate::fxhash::FxHashMap;
use crate::icons;
use crate::items::{
    build_action_items, build_items, build_pane_items, build_todo_items, clean_str, Item, KIND_ACTION, KIND_AGENT, KIND_PANE,
    KIND_SPACE, KIND_TAB, KIND_TODO, PLATFORM, TODO_DONE, session_of,
};
use crate::keys::{Event, KeyDecoder, MouseKind};
use crate::mru::Recents;
use crate::paint::Painter;
use crate::pystr;
use crate::pyjson::Value;
use crate::render::{self, compute_layout, scrollbar_column, Layout, Row, Tree};
use crate::term::Terminal;
use crate::textutil::{pad, sanitize};
use crate::theme::Theme;
use crate::todos::{self, Todo};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

/// The filters, in `tab` order. "action" only exists with the action rows,
/// so it stays last: without them, `tab` cycles through the rest.
pub const SCOPES: &[&str] = &["all", "agent", "pane", "tab", "blocked", "action"];

fn scope_sigil(text: &str) -> Option<&'static str> {
    Some(match text {
        "@" => "agent",
        "%" => "pane",
        "$" => "tab",
        "!" => "blocked",
        ">" => "action",
        "&" => "todo",
        _ => return None,
    })
}

fn scope_chip(scope: &str) -> &'static str {
    match scope {
        "all" => "everything",
        "agent" => "@ agents",
        "pane" => "% panes",
        "tab" => "$ shells",
        "blocked" => "! needs you",
        "action" => "> actions",
        "todo" => "& todos",
        "done" => "& done",
        _ => "",
    }
}

/// Places, then todos, then plugin actions: Enter on a fresh bar should take
/// you somewhere, and a todo is closer to the work than an action.
fn kind_order(item: &Item) -> u8 {
    if item.kind == KIND_ACTION {
        2
    } else if item.kind == KIND_TODO {
        1
    } else {
        0
    }
}

/// Done todos only show up in a search, to get back to their context.
fn is_done_todo(item: &Item) -> bool {
    item.kind == KIND_TODO && item.status == TODO_DONE
}

/// A first search term that narrows Everything to the todos.
fn is_todo_word(term: &str) -> bool {
    matches!(pystr::casefold(term).as_str(), "todo" | "todos")
}

pub const TITLE_BONUS: i64 = 40;
pub const PREVIEW_DEBOUNCE: f64 = 0.07;
pub const PREVIEW_TTL: f64 = 1.5;
pub const ESC_TIMEOUT: f64 = 0.04;
pub const STATUS_TTL: f64 = 2.5;

pub const PLACEHOLDER: &str = "jump to a tab, pane or agent…    @ agents   % panes   $ shells   ! needs you   & todos";
pub const PLACEHOLDER_SHORT: &str = "jump to a tab, pane or agent…";
pub const PLACEHOLDER_ACTIONS: &str =
    "jump to a tab, pane or agent, or run an action…    @ agents   % panes   $ shells   ! needs you   & todos   > actions";
pub const PLACEHOLDER_ACTIONS_SHORT: &str = "jump, or run an action…";
pub const PLACEHOLDER_TODO: &str = "type a todo and press enter…";
pub const PLACEHOLDER_DONE: &str = "search the done todos…";

/// The todo list and the done todos, which `^d` switches between.
fn is_todo_scope(scope: &str) -> bool {
    scope == "todo" || scope == "done"
}

/// time.monotonic(): seconds on a clock that only moves forward. It starts
/// far from zero, as Python's does, so "never" (0.0) is long ago.
pub fn monotonic() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() + 1_000_000.0
}

pub(crate) fn char_len(text: &str) -> usize {
    text.chars().count()
}

pub(crate) fn char_slice(text: &str, start: usize, stop: usize) -> String {
    text.chars().skip(start).take(stop.saturating_sub(start)).collect()
}

pub(crate) fn char_from(text: &str, start: usize) -> String {
    text.chars().skip(start).collect()
}

/// The words of a backward delete: `head.rstrip()`, cut after its last space.
pub(crate) fn delete_word_head(text: &str, cursor: usize) -> String {
    let head = char_slice(text, 0, cursor);
    let head = pystr::rstrip(&head);
    match head.rfind(' ') {
        Some(space) => head[..space + 1].to_string(),
        None => String::new(),
    }
}

/// `" ".join(text.split())`
pub(crate) fn squeeze(text: &str) -> String {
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
    /// Go to this pool item, which need not be on screen.
    Jump(usize),
}

/// How a match ranks: score, then places before todos before actions,
/// recency, status, and shorter titles first.
type SortKey = (i64, u8, usize, i64, usize);

/// The rows one snapshot makes, before the bar takes them in.
pub struct Pool {
    workspace_count: usize,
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
        Pool { workspace_count, items, item_count }
    }
}

pub struct Bar {
    pub client: HerdrClient,
    pub config: Config,
    pub recents: Recents,
    pub theme: Theme,
    /// Rows point into this: the tab and agent items, the pane items, the
    /// action items, then the todo items.
    pub pool: Vec<Item>,
    item_count: usize,
    pane_end: usize,
    action_end: usize,
    /// The todo file, and the list last read from or written to it.
    pub todo_path: Option<PathBuf>,
    pub todos: Vec<Todo>,
    /// The local date when the bar opened, `YYYY-MM-DD`: what new and
    /// finished todos are dated, and open ones counted to.
    pub today: Option<String>,
    /// A todo to open in the editor once the key handling is done.
    pub pending_edit: Option<Todo>,
    /// The action rows, read once per run: plugins cannot change while the
    /// popup owns the screen.
    pub actions: Vec<Item>,
    pub rows: Vec<Row>,
    /// Workspace headings in `rows` that the filter did not keep itself.
    tree_headers: usize,
    pub query: String,
    pub cursor: usize,
    pub scope: &'static str,
    pub selected: usize,
    pub offset: usize,
    pub preview_enabled: bool,
    pub preview_chosen: bool,
    preview_showing: bool,
    pub workspace_count: usize,
    pub current_key: Option<String>,
    pub current_title: String,
    pub status: Option<String>,
    pub status_until: f64,
    pub pending_close: Option<(String, String, usize)>,
    pub pending_rename: Option<(String, String)>,
    pub rename_text: String,
    pub rename_cursor: usize,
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
}

impl Bar {
    pub fn new(client: HerdrClient, config: Config, recents: Recents, mut theme: Theme) -> Bar {
        theme.agent_icons = icons::enabled(&config.agent_icons);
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
            action_end: 0,
            // Tests that want a todo file set one; none read the real one.
            todo_path: if cfg!(test) { None } else { todos::default_path() },
            todos: Vec::new(),
            // Tests that count days set the date they count to.
            today: if cfg!(test) { None } else { todos::today() },
            pending_edit: None,
            actions: Vec::new(),
            rows: Vec::new(),
            tree_headers: 0,
            query: String::new(),
            cursor: 0,
            scope,
            selected: 0,
            offset: 0,
            preview_enabled: preview,
            preview_chosen: false,
            preview_showing: preview,
            workspace_count: 0,
            current_key: None,
            current_title: String::new(),
            status: None,
            status_until: 0.0,
            pending_close: None,
            pending_rename: None,
            rename_text: String::new(),
            rename_cursor: 0,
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
        }
    }

    pub fn items(&self) -> &[Item] {
        &self.pool[..self.item_count]
    }

    pub fn pane_items(&self) -> &[Item] {
        &self.pool[self.item_count..self.pane_end]
    }

    pub fn action_items(&self) -> &[Item] {
        &self.pool[self.pane_end..self.action_end]
    }

    pub fn todo_items(&self) -> &[Item] {
        &self.pool[self.action_end..]
    }

    // -- data ---------------------------------------------------------------

    /// First load, outside the alt screen, so failures can be reported.
    ///
    /// The caller fetches the snapshot and builds its rows itself, so that
    /// work can overlap the rest of startup.
    pub fn bootstrap(&mut self, pool: Result<Pool>, answer: Vec<u8>) -> Result<()> {
        let pool = pool?;
        self.snapshot_answer = answer;
        if let Some(path) = self.todo_path.clone() {
            match todos::load(&path) {
                Ok(list) => self.todos = list,
                Err(message) => self.flash(message),
            }
        }
        self.install(pool, false);
        if self.config.select_current {
            // Open on the row you are in instead of the one you came from.
            // The order stays alt-tab's: that row follows the recent ones.
            self.reselect(self.current_key.clone());
        }
        Ok(())
    }

    pub fn refresh(&mut self, force: bool) {
        match self.client.snapshot_since(&mut self.snapshot_answer) {
            Ok(Some(snapshot)) => {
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
        self.workspace_count = pool.workspace_count;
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
        self.action_end = items.len();
        items.extend(build_todo_items(&self.todos, self.today.as_deref()));
        let old = std::mem::replace(&mut self.pool, items);
        crate::par::drop_aside(old, self.pool.len() >= crate::par::MIN_PARALLEL);
        self.last_refresh = monotonic();
        self.rebuild(if force { None } else { keep });
    }

    /// Show `list` as the todo rows, keeping the rest of the pool.
    fn install_todos(&mut self, list: Vec<Todo>, keep_key: Option<String>) {
        self.pool.truncate(self.action_end);
        self.pool.extend(build_todo_items(&list, self.today.as_deref()));
        self.todos = list;
        self.rebuild(keep_key);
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
        self.config.layout == "tree" && self.scope != "action" && !is_todo_scope(self.scope)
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
                header.tree = Tree::Header;
                out.push(header);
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
            "todo" => item.kind == KIND_TODO,
            "done" => is_done_todo(item),
            _ => true,
        }
    }

    fn filter(&self) -> Vec<Row> {
        let source: Vec<usize> = match self.scope {
            "pane" => (self.item_count..self.pane_end).collect(),
            "action" => (self.pane_end..self.action_end).collect(),
            "todo" | "done" => (self.action_end..self.pool.len()).collect(),
            "all" => (0..self.pool.len()).collect(),
            _ => (0..self.item_count).collect(),
        };
        let mut candidates: Vec<usize> = source.into_iter().filter(|&i| self.in_scope(&self.pool[i])).collect();
        let mut terms = split_query(&self.query);
        if self.scope == "all" && terms.first().is_some_and(|term| is_todo_word(term)) {
            // "todo" names the list rather than searching for the word, as `&` does.
            terms.remove(0);
            candidates.retain(|&i| self.pool[i].kind == KIND_TODO);
        }
        let named = self.named_tags(&terms);
        candidates.retain(|&i| self.todo_of(&self.pool[i]).is_none_or(|todo| self.keeps_tags(todo, &named)));
        if self.scope == "todo" {
            // Here the input is the next todo, not a search: keep the file's order.
            candidates.retain(|&i| !is_done_todo(&self.pool[i]));
            return candidates
                .into_iter()
                .map(|item| Row { item, positions: Vec::new(), field_positions: BTreeMap::new(), tree: Tree::None })
                .collect();
        }
        if terms.is_empty() && self.scope == "done" {
            // Newest first; a todo marked done by hand has no date and goes last.
            let completed = |i: usize| self.todo_of(&self.pool[i]).and_then(|todo| todos::completed(&todo.note));
            candidates.sort_by(|&a, &b| completed(b).cmp(&completed(a)));
            return candidates
                .into_iter()
                .map(|item| Row { item, positions: Vec::new(), field_positions: BTreeMap::new(), tree: Tree::None })
                .collect();
        }
        if terms.is_empty() {
            candidates.retain(|&i| !is_done_todo(&self.pool[i]));
            return self
                .resting_order(&candidates)
                .into_iter()
                .map(|item| Row { item, positions: Vec::new(), field_positions: BTreeMap::new(), tree: Tree::None })
                .collect();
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
                // On a tie the place beats the todo and the action: Enter should go somewhere.
                scored.push((
                    (-score, kind_order(item), rank, item.status_rank(), char_len(&item.title)),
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
        order.into_iter().filter_map(|at| rows[at].take()).collect()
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
            match self.recents.rank(&item.key, &item.title) {
                None => rest.push(index),
                Some(rank) => recent.push((rank, index)),
            }
        }
        recent.sort_by_key(|entry| entry.0);
        rest.sort_by(|&a, &b| {
            let (a, b) = (&self.pool[a], &self.pool[b]);
            let key = |item: &Item| (kind_order(item), item.kind == KIND_SPACE, item.status_rank());
            key(a).cmp(&key(b)).then_with(|| {
                if a.kind == KIND_ACTION || a.kind == KIND_TODO {
                    // Last, in Herdr's or the file's order, which keeps each plugin's together.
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
        self.dirty = true;
    }

    fn set_query(&mut self, query: String, cursor: Option<usize>) {
        let length = char_len(&query);
        self.cursor = cursor.map(|c| c.min(length)).unwrap_or(length);
        self.query = query;
        self.selected = 0;
        self.offset = 0;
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
        self.scope = scopes[(index + step).rem_euclid(scopes.len() as isize) as usize];
        self.selected = 0;
        self.rebuild(None);
    }

    pub fn insert(&mut self, text: &str, pasted: bool) {
        let mut text = sanitize(text, " ");
        if pasted {
            text = squeeze(&text);
        }
        if self.query.is_empty() && text == " " && !pasted && self.selected_todo().is_some_and(|todo| !todo.done) {
            // Space on an empty line marks the todo done: it is never the start of one.
            self.complete_todo();
            return;
        }
        if text.is_empty() || (self.query.is_empty() && pystr::strip(&text).is_empty()) {
            return;
        }
        if self.query.is_empty() && text == "&" && self.scope != "todo" {
            // Outside the tab cycle, so it is always one key away.
            self.scope = "todo";
            self.selected = 0;
            self.rebuild(None);
            return;
        }
        if self.query.is_empty() && char_len(&text) == 1 && self.scope != "todo" {
            if let Some(scope) = scope_sigil(&text).filter(|scope| self.scopes().contains(scope)) {
                // A leading sigil is a filter, not a character: "@" scopes the
                // list to agents instead of searching for a literal at sign.
                self.scope = scope;
                self.selected = 0;
                self.rebuild(None);
                return;
            }
        }
        let query = format!("{}{}{}", char_slice(&self.query, 0, self.cursor), text, char_from(&self.query, self.cursor));
        let cursor = self.cursor + char_len(&text);
        self.set_query(query, Some(cursor));
    }

    fn backspace(&mut self) {
        if self.query.is_empty() {
            if self.scope != "all" {
                self.scope = "all";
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
            "esc" | "ctrl+c" | "ctrl+g" | "ctrl+q" => return Some(Outcome::Cancel),
            "enter" if self.scope == "todo" && !clean_str(&self.query).is_empty() => self.add_todo(),
            "enter" if self.selected_todo().is_some() => self.pending_edit = self.selected_todo(),
            // On a todo linked to an open session ^j goes there, on one whose link has
            // no id yet it starts a session; elsewhere it moves down.
            "ctrl+j" if self.selected_linked_agent().is_some() => return self.selected_linked_agent().map(Outcome::Jump),
            "ctrl+j" if self.selected_unstarted_link().is_some() => return self.start_session(),
            "enter" => return if self.rows.is_empty() { None } else { Some(Outcome::Confirm) },
            "up" | "ctrl+p" | "ctrl+k" => self.move_by(-1, true),
            "down" | "ctrl+n" | "ctrl+j" => self.move_by(1, true),
            "tab" => self.cycle_scope(1),
            "shift+tab" => self.cycle_scope(-1),
            "pgup" | "alt+v" => self.move_by(-self.page(), false),
            "pgdn" | "ctrl+v" => self.move_by(self.page(), false),
            "home" | "ctrl+home" | "ctrl+a" => {
                self.cursor = 0;
                self.dirty = true;
            }
            "end" | "ctrl+end" | "ctrl+e" => {
                self.cursor = char_len(&self.query);
                self.dirty = true;
            }
            "left" => {
                self.cursor = self.cursor.saturating_sub(1);
                self.dirty = true;
            }
            "right" => {
                self.cursor = (self.cursor + 1).min(char_len(&self.query));
                self.dirty = true;
            }
            "backspace" => self.backspace(),
            "delete" => self.request_close(),
            "ctrl+d" if self.query.is_empty() && is_todo_scope(self.scope) => {
                // Nothing to delete, so it switches between the open and the done todos.
                self.scope = if self.scope == "todo" { "done" } else { "todo" };
                self.selected = 0;
                self.rebuild(None);
            }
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
            // Space marks done only on an empty line; with a search typed, such
            // as a tag, ^x does.
            "ctrl+x" if self.selected_todo().is_some_and(|todo| !todo.done) => self.complete_todo(),
            _ => {}
        }
        None
    }

    // -- todos --------------------------------------------------------------

    /// Change the todo file, then show what it now holds. `change` reports
    /// whether it changed anything; the file may have moved on since it was
    /// read, so changes find their todo by content, never by position.
    /// None when the file could not be changed, which is already flashed.
    fn change_todos(&mut self, keep_key: Option<String>, change: impl FnOnce(&mut Vec<Todo>) -> bool) -> Option<bool> {
        let Some(path) = self.todo_path.clone() else {
            self.flash("no home directory for the todo file");
            return None;
        };
        match todos::update(&path, change) {
            Ok((list, changed)) => {
                self.install_todos(list, keep_key);
                Some(changed)
            }
            Err(message) => {
                self.flash(message);
                None
            }
        }
    }

    fn selected_todo(&self) -> Option<Todo> {
        let item = self.rows.get(self.selected).map(|row| &self.pool[row.item])?;
        self.todo_of(item).cloned()
    }

    /// The todo a todo row shows.
    fn todo_of(&self, item: &Item) -> Option<&Todo> {
        let index = item.key.strip_prefix("todo:")?.parse::<usize>().ok()?;
        self.todos.get(index)
    }

    /// The search terms that name a tag some todo has, with or without `#`.
    /// On the todo filter the input is a new todo, so only its `#tag` words
    /// count: the list shows where it will go.
    fn named_tags(&self, terms: &[String]) -> Vec<String> {
        let known: Vec<String> = self.todos.iter().flat_map(|todo| todos::tags(&todo.note)).collect();
        let as_tag = if self.scope == "todo" { todos::typed_tag } else { todos::tag };
        terms.iter().filter_map(|term| as_tag(term)).filter(|tag| known.contains(tag)).collect()
    }

    /// Whether the tag filter shows `todo`. Tags a search names replace the
    /// default tag; an untagged todo shows under the default, not under a
    /// named tag.
    fn keeps_tags(&self, todo: &Todo, named: &[String]) -> bool {
        let tags = todos::tags(&todo.note);
        if !named.is_empty() {
            return named.iter().all(|tag| tags.contains(tag));
        }
        self.config.todo_tag.as_ref().is_none_or(|default| tags.is_empty() || tags.contains(default))
    }

    /// The agent row of the live session `todo` is linked to.
    fn linked_agent(&self, todo: &Todo) -> Option<usize> {
        let session_id = todos::link(&todo.note)?.id?;
        self.items().iter().position(|item| item.kind == KIND_AGENT && item.session.as_ref().is_some_and(|(_, id)| *id == session_id))
    }

    /// The selected todo and its agent, when its link has no session yet.
    fn selected_unstarted_link(&self) -> Option<(Todo, &'static str)> {
        let todo = self.selected_todo()?;
        let link = todos::link(&todo.note).filter(|link| link.id.is_none())?;
        Some((todo, link.kind))
    }

    /// `^j` on a todo whose link has no session: open a tab in the workspace
    /// you came from and the todo's `dir:` folder (else yours), start the
    /// agent there and write its session id into the link. The bar then
    /// closes on the new tab, which shows how the start went, prompts and
    /// errors included.
    fn start_session(&mut self) -> Option<Outcome> {
        let (todo, kind) = self.selected_unstarted_link()?;
        let current = self.current_item();
        let workspace = current.map(|item| item.workspace_id.clone()).filter(|id| !id.is_empty());
        let dir = todos::dir(&todo.note)
            .map(String::from)
            .or_else(|| current.map(|item| item.subtitle.clone()).filter(|cwd| !cwd.is_empty()))
            .map(|dir| crate::pyos::expanduser(&dir));
        let pane = match self.client.create_tab(workspace.as_deref(), dir.as_deref(), &todo.title) {
            Ok(pane) => pane,
            Err(error) => {
                self.flash(format!("cannot open a tab: {}", error.message));
                return None;
            }
        };
        // Claude takes its id up front, so the link holds even when Claude
        // stops at a prompt (trust this folder?) before Herdr sees a session.
        let chosen = (kind == "claude").then(todos::new_session_id);
        let args: Vec<String> = chosen.iter().flat_map(|id| ["--session-id".to_string(), id.clone()]).collect();
        let command = self.config.session_commands.get(kind).and_then(|c| c.as_str()).map(String::from);
        let reported = match command {
            Some(command) if chosen.is_some() => {
                let _ = self.client.run_in_pane(&pane, &format!("{} {}", command, args.join(" ")));
                None
            }
            Some(command) => match self.client.run_in_pane(&pane, &command) {
                Ok(()) => self.wait_for_session(&pane, kind),
                Err(_) => None,
            },
            None => self.client.start_agent(&pane, kind, &args).ok().and_then(|agent| session_of(&agent, &Value::Null)),
        }
        .map(|(_, id)| id);
        if let Some(id) = chosen.or(reported) {
            self.change_todos(None, |list| match list.iter_mut().find(|t| **t == todo) {
                Some(slot) => {
                    slot.note = todos::with_session(&slot.note, kind, &id);
                    true
                }
                None => false,
            });
        }
        Some(Outcome::Cancel)
    }

    /// The `kind` session that a command typed into `pane` started, once
    /// Herdr sees it. The shell and agent take a few seconds; 30 is plenty.
    fn wait_for_session(&mut self, pane: &str, kind: &str) -> Option<(&'static str, String)> {
        let deadline = monotonic() + 30.0;
        loop {
            let session = self.client.pane(pane).ok().and_then(|pane| session_of(&pane, &Value::Null));
            if session.as_ref().is_some_and(|(found, _)| *found == kind) || monotonic() >= deadline {
                return session.filter(|(found, _)| *found == kind);
            }
            crate::client::sleep(0.25);
        }
    }

    /// The row you opened the bar from.
    fn current_item(&self) -> Option<&Item> {
        let key = self.current_key.as_ref()?;
        self.items().iter().find(|item| &item.key == key)
    }

    /// The agent row of the selected todo's session, when a pane has it open.
    fn selected_linked_agent(&self) -> Option<usize> {
        self.linked_agent(&self.selected_todo()?)
    }

    /// The session of the agent you opened the bar from, if a todo can link it.
    fn current_session(&self) -> Option<(&'static str, String)> {
        self.current_item()?.session.clone()
    }

    /// Enter on the todo filter with text typed: add it, linked to the
    /// session you came from, with the `#tag` words typed or else the
    /// default tag.
    fn add_todo(&mut self) {
        let (title, mut tags) = todos::split_tags(&self.query);
        if tags.is_empty() {
            tags.extend(self.config.todo_tag.clone());
        }
        let session = self.current_session();
        let mut lines: Vec<String> = Vec::new();
        if let Some((kind, id)) = &session {
            lines.push(todos::session_line(kind, id));
            // The folder goes with the link, so a new session for it starts there.
            let cwd = self.current_item().map(|item| item.subtitle.clone()).filter(|cwd| !cwd.is_empty());
            lines.extend(cwd.map(|cwd| todos::dir_line(&cwd)));
        }
        if !tags.is_empty() {
            lines.push(todos::tags_line(&tags));
        }
        lines.extend(self.today.as_deref().map(todos::created_line));
        let note = lines.join("\n");
        let todo = Todo { title: title.clone(), note, done: false };
        if self.change_todos(None, |list| {
            list.push(todo);
            true
        }) == Some(true)
        {
            self.set_query(String::new(), None);
            self.selected = self.rows.len().saturating_sub(1);
            // A todo tagged away from the default is out of the list now; the
            // flash says where it went.
            let title = format!("{}{}", title, tags.iter().map(|tag| format!(" #{}", tag)).collect::<String>());
            match session {
                Some(_) => self.flash(format!("added {}, linked to {}", title, self.current_title)),
                None => self.flash(format!("added {}", title)),
            }
        }
    }

    /// Mark the selected todo done. It stays in the file, out of the lists
    /// until a search finds it.
    fn complete_todo(&mut self) {
        let Some(todo) = self.selected_todo() else { return };
        let keep = self.selected;
        let title = todo.title.clone();
        let today = self.today.clone();
        let outcome = self.change_todos(None, |list| match list.iter_mut().find(|t| **t == todo) {
            Some(slot) => {
                slot.done = true;
                if let Some(today) = &today {
                    slot.note = todos::with_completed(&slot.note, today);
                }
                true
            }
            None => false,
        });
        self.selected = keep.min(self.rows.len().saturating_sub(1));
        match outcome {
            Some(true) => self.flash(format!("done: {}", title)),
            Some(false) => self.flash("that todo changed elsewhere; list reloaded"),
            None => {}
        }
    }

    /// Save what the editor returned over `before`.
    pub fn finish_edit(&mut self, before: Todo, edited: std::result::Result<(String, String), String>) {
        let (title, note) = match edited {
            Ok(edited) => edited,
            Err(message) => return self.flash(message),
        };
        if title.is_empty() {
            return self.flash("empty title; todo unchanged");
        }
        let after = Todo { title, note, done: before.done };
        if after == before {
            return self.flash("todo unchanged");
        }
        let keep = self.rows.get(self.selected).map(|row| self.pool[row.item].key.clone());
        let outcome = self.change_todos(keep, |list| match list.iter_mut().find(|t| **t == before) {
            Some(slot) => {
                *slot = after;
                true
            }
            None => false,
        });
        match outcome {
            Some(true) => self.flash("todo saved"),
            Some(false) => self.flash("that todo changed elsewhere; edit not saved"),
            None => {}
        }
    }

    fn page(&self) -> isize {
        (self.list_height - 1).max(1)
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
        if pasted {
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

    /// Whether backspace currently arms a close rather than erasing.
    fn backspace_closes(&self) -> bool {
        self.query.is_empty() && self.scope == "all"
    }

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
            if self.scope == "todo" || self.selected_todo().is_some() {
                self.pending_edit = self.selected_todo();
                return None;
            }
            return Some(Outcome::Confirm);
        }
        self.selected = target as usize;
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

    /// The rows of one frame at this size, before painting.
    fn compose(&mut self, width: isize, height: isize) -> Vec<String> {
        let preview_on = self.preview_enabled && self.config.fits_preview((width - 2).max(0), self.preview_chosen);
        self.preview_showing = preview_on;
        let layout = compute_layout(width, height, preview_on);
        self.list_top = layout.list_top;
        self.list_height = layout.list_height;
        self.scroll_into_view(layout.list_height);

        let mut rows: Vec<String> = Vec::new();
        let chip = scope_chip(self.scope);
        let placeholder = match (self.config.actions, layout.inner_width >= 62) {
            _ if self.scope == "todo" => PLACEHOLDER_TODO,
            _ if self.scope == "done" => PLACEHOLDER_DONE,
            (false, true) => PLACEHOLDER,
            (false, false) => PLACEHOLDER_SHORT,
            (true, true) => PLACEHOLDER_ACTIONS,
            (true, false) => PLACEHOLDER_ACTIONS_SHORT,
        };
        if let Some((_, old_title)) = &self.pending_rename {
            rows.push(format!(
                " {}",
                render::render_input(
                    &self.theme,
                    &self.rename_text,
                    self.rename_cursor,
                    layout.inner_width,
                    &format!("new name for “{}”", old_title),
                    "⏎ save · esc keep",
                    "rename ❯",
                )
            ));
        } else {
            rows.push(format!(
                " {}",
                render::render_input(&self.theme, &self.query, self.cursor, layout.inner_width, placeholder, chip, render::PROMPT)
            ));
        }
        if layout.rules {
            rows.push(format!(" {}", render::render_rule(&self.theme, layout.inner_width)));
        }

        let selected = if self.rows.is_empty() { None } else { Some(self.rows[self.selected].item) };
        let mut preview_body: Vec<String> = Vec::new();
        if layout.preview_width != 0 {
            let (lines, loading) = match self.selected_todo() {
                Some(todo) => (todo.note.lines().map(|line| sanitize(line, " ")).collect(), false),
                None => self.preview_lines(selected),
            };
            preview_body = render::render_preview(
                &self.theme,
                selected.map(|i| &self.pool[i]),
                &lines,
                layout.preview_width,
                layout.list_height,
                loading,
            );
        }

        let list_body = self.list_rows(&layout);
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
                rows.push(format!(" {}", render::render_rule(&self.theme, layout.inner_width)));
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

    fn list_rows(&mut self, layout: &Layout) -> Vec<String> {
        if self.rows.is_empty() {
            let filter = if self.scope != "all" { scope_chip(self.scope) } else { "" };
            let empty = render::render_empty_state(&self.theme, layout.list_width, &self.query, !self.items().is_empty(), filter);
            let top = ((layout.list_height - empty.len() as isize).max(0) / 2) as usize;
            let mut out = vec![String::new(); top];
            out.extend(empty);
            return out;
        }
        let marks = scrollbar_column(self.rows.len() as isize, layout.list_height, self.offset as isize, layout.list_height);
        let content_width = layout.list_width - if marks.is_empty() { 0 } else { 1 };
        // In the tree the heading already names the workspace.
        let show_workspace = self.workspace_count > 1 && !self.tree_layout();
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
                    show_workspace,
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
        if let Some((_, title, agents)) = &self.pending_close {
            return render::render_confirm(&self.theme, width, title, *agents);
        }
        if let Some(status) = &self.status {
            if !status.is_empty() && monotonic() < self.status_until {
                return self.theme.paint("accent", status);
            }
        }
        if self.pending_rename.is_some() {
            return render::render_footer(&self.theme, width, &[("⏎", "save"), ("esc", "keep"), ("^u", "clear")], "renaming");
        }
        let todo = self.selected_todo();
        let on_todo = todo.is_some();
        let mut hints: Vec<(&str, &str)> = if is_todo_scope(self.scope) || on_todo {
            let adds = self.scope == "todo" && !clean_str(&self.query).is_empty();
            let jumps = !adds && todo.as_ref().is_some_and(|todo| self.linked_agent(todo).is_some());
            let starts = !adds && self.selected_unstarted_link().is_some();
            let mut hints = vec![("↑↓", "move"), ("⏎", if adds { "add" } else { "edit" })];
            if jumps {
                hints.push(("^j", "jump"));
            } else if starts {
                hints.push(("^j", "new session"));
            }
            if todo.as_ref().is_some_and(|todo| !todo.done) {
                hints.push((if self.query.is_empty() { "␣" } else { "^x" }, "done"));
            }
            if self.query.is_empty() {
                match self.scope {
                    "todo" => hints.push(("^d", "show done")),
                    "done" => hints.push(("^d", "show open")),
                    _ => {}
                }
            }
            hints.push(if is_todo_scope(self.scope) { ("⌫", "back") } else { ("⇥", "scope") });
            hints.push(("esc", "quit"));
            hints
        } else {
            let close_key = if self.backspace_closes() { "⌫" } else { "⌦" };
            let runs = !self.rows.is_empty() && self.selected_item().kind == KIND_ACTION;
            vec![
                ("↑↓", "move"),
                ("⏎", if runs { "run" } else { "jump" }),
                ("⇥", "scope"),
                // Backspace only reaches the close once there is nothing left for
                // it to erase, so the footer names whichever key works right now.
                (close_key, "close"),
                ("^r", "rename"),
                ("^o", "preview"),
                ("esc", "quit"),
            ]
        };
        if width < 52 {
            hints = vec![("↑↓", ""), ("⏎", ""), ("esc", "")];
        }
        // Done todos count only while a search shows some of them.
        let hidden = if self.rows.iter().any(|row| is_done_todo(&self.pool[row.item])) {
            0
        } else {
            self.todo_items().iter().filter(|item| is_done_todo(item)).count()
        };
        let total = match self.scope {
            "pane" => self.pane_items().len(),
            "action" => self.action_items().len(),
            "todo" => self.todo_items().len() - hidden,
            "done" => self.todo_items().iter().filter(|item| is_done_todo(item)).count(),
            "all" => self.pool.len() - hidden,
            _ => self.items().len(),
        };
        // Headings the tree adds to give a match its place are not matches.
        let shown = self.rows.len() - self.tree_headers;
        let mut counter = if shown != total { format!("{}/{}", shown, total) } else { total.to_string() };
        if is_todo_scope(self.scope) {
            // The tag the list is filtered to, so the todos it hides are not a mystery.
            let named = self.named_tags(&split_query(&self.query));
            let tags = if named.is_empty() { self.config.todo_tag.iter().cloned().collect() } else { named };
            counter = format!("{}{}", tags.iter().map(|tag| format!("#{} ", tag)).collect::<String>(), counter);
        }
        render::render_footer(&self.theme, width, &hints, &counter)
    }

    // -- main loop ----------------------------------------------------------

    pub fn run(&mut self, terminal: &mut Terminal) -> Option<usize> {
        let mut decoder = KeyDecoder::new();
        self.draw(terminal);
        let mut escape_deadline: Option<f64> = None;
        loop {
            let timeout = self.next_timeout(escape_deadline);
            if terminal.wait(timeout) {
                let data = terminal.read();
                if data.is_empty() {
                    return None;
                }
                let events = decoder.feed(&data);
                let outcome = self.consume(&events);
                escape_deadline = if decoder.pending_escape() { Some(monotonic() + ESC_TIMEOUT) } else { None };
                match outcome {
                    Some(Outcome::Cancel) => return None,
                    Some(Outcome::Confirm) => return if self.rows.is_empty() { None } else { Some(self.rows[self.selected].item) },
                    Some(Outcome::Jump(item)) => return Some(item),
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

            if let Some(todo) = self.pending_edit.take() {
                // The decoder starts fresh: nothing typed into the editor is ours.
                decoder = KeyDecoder::new();
                escape_deadline = None;
                match terminal.suspended(|| todos::edit(&todo)) {
                    Some(edited) => self.finish_edit(todo, edited),
                    None => self.flash("editing a todo needs macOS or Linux"),
                }
            }
            if terminal.take_resize() {
                self.invalidate();
            }
            let now = monotonic();
            if now - self.last_refresh >= self.config.refresh_ms as f64 / 1000.0 {
                self.refresh(false);
            }
            self.pump_preview(self.list_height);
            self.pump_ages();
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
            if self.pending_close.is_some() {
                if let Some(found) = self.handle_confirm(event) {
                    outcome = Some(found);
                }
                if matches!(outcome, Some(Outcome::Cancel)) {
                    return outcome;
                }
                continue;
            }
            if self.pending_rename.is_some() {
                if let Some(found) = self.handle_rename(event) {
                    outcome = Some(found);
                }
                if matches!(outcome, Some(Outcome::Cancel)) {
                    return outcome;
                }
                continue;
            }
            let found = match event {
                Event::Key(name) => self.handle_key(name),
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
        if item.kind == KIND_AGENT {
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
            "tab.create" => {
                state.calls.push(vec!["tab_create".into(), s(&params, "workspace_id"), s(&params, "label"), s(&params, "cwd")]);
                result.insert("root_pane", pyjson::loads(r#"{"pane_id": "w1:p99"}"#).unwrap());
            }
            "pane.send_input" => {
                state.calls.push(vec!["input".into(), s(&params, "pane_id"), s(&params, "text")]);
            }
            "pane.get" => {
                // The typed command has started an omp session by now.
                let typed = state.calls.iter().any(|call| call[0] == "input");
                state.calls.push(vec!["pane_get".into(), s(&params, "pane_id")]);
                let path = format!("/home/me/.omp/agent/sessions/-work-app/2026-11-30T21-20-29-563Z_{}.jsonl", NEW_SESSION);
                let pane = if typed {
                    format!(r#"{{"agent": "omp", "agent_session": {{"agent": "omp", "kind": "path", "value": "{}"}}}}"#, path)
                } else {
                    "{}".to_string()
                };
                result.insert("pane", pyjson::loads(&pane).unwrap());
            }
            "agent.start" => {
                let kind = s(&params, "kind");
                let args: Vec<String> = match params.get("args") {
                    Value::List(args) => args.iter().map(|a| a.as_str().unwrap_or("").to_string()).collect(),
                    _ => Vec::new(),
                };
                state.calls.push(vec!["start".into(), s(&params, "pane_id"), kind.clone(), s(&params, "name"), args.join(" ")]);
                if kind == "claude" {
                    // As a real Claude does at its folder trust prompt.
                    return err("agent todo-w1-p99 is blocked during startup and is not ready for prompts");
                }
                let path = format!("/home/me/.omp/agent/sessions/-work-app/2026-11-30T21-20-29-563Z_{}.jsonl", NEW_SESSION);
                let session = format!(r#"{{"agent": "{}", "kind": "path", "value": "{}"}}"#, kind, path);
                result.insert("agent", pyjson::loads(&format!(r#"{{"agent": "{}", "agent_session": {}}}"#, kind, session)).unwrap());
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
            Outcome::Jump(_) => "jump",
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
    fn empty_query_lists_regular_items_and_named_panes() {
        let t = bar();
        assert_eq!(t.bar.rows.len(), t.bar.items().len() + t.bar.pane_items().len());
        assert!(titles(&t.bar).contains(&"server logs".to_string()));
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
    fn named_current_pane_does_not_replace_the_current_agent_row() {
        let mut snapshot = testutil::snapshot();
        if let Some(Value::List(panes)) = snapshot.as_dict_mut().unwrap().get_mut("panes") {
            let focused = panes.iter_mut().find(|p| p.get("pane_id").as_str() == Some("w1:p3")).unwrap();
            focused.as_dict_mut().unwrap().insert("label", Value::str("current editor"));
        }
        let t = bar_with(snapshot, Config::default(), Recents::new(None));
        let keys: Vec<&str> = t.bar.rows.iter().map(|row| t.bar.pool[row.item].key.as_str()).collect();
        assert!(keys.contains(&"w1:p3"));
        assert!(keys.contains(&"pane:w1:p3"));
    }

    #[cfg(unix)]
    #[test]
    fn search_reaches_the_working_directory() {
        let mut t = bar();
        t.bar.set_query("worktrees".into(), None);
        assert!(titles(&t.bar).contains(&"library depth battery".to_string()));
    }

    #[cfg(unix)]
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
                Tree::Header => {
                    assert_eq!(*kind, KIND_SPACE, "row {index}");
                    assert!(open.is_none(), "row {index}: heading inside a group");
                    open = Some(workspace.clone());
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
        assert!(t.bar.footer(80).contains(&format!("{}/", t.bar.rows.len() - 1)));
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
        press(&mut t.bar, &[b"@"]);
        press(&mut t.bar, &[b"\x15"]);
        assert_eq!(t.bar.scope, "all");
    }

    // -- KeyTest ----------------------------------------------------------------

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
    fn enter_confirms_and_escape_cancels() {
        let mut t = bar();
        assert_eq!(press(&mut t.bar, &[b"\r"]), Some("confirm"));
        assert_eq!(escape(&mut t.bar), Some("cancel"));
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
    fn at_rest_actions_come_last_in_herdrs_order() {
        let t = action_bar();
        let sessions = t.bar.items().len() + t.bar.pane_items().len();
        assert_eq!(t.bar.rows.len(), sessions + 3);
        assert!(kinds(&t.bar)[..sessions].iter().all(|kind| *kind != KIND_ACTION));
        assert_eq!(titles(&t.bar)[sessions..], ["Open servers", "Broken servers", "Weekly digest"]);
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
        t.bar.selected = 3;
        let keep = t.bar.selected_item().key.clone();
        t.bar.refresh(false);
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
        assert!(t.bar.backspace_closes());
    }

    #[cfg(unix)]
    #[test]
    fn backspace_erases_the_query_before_it_closes_anything() {
        let mut t = bar();
        press(&mut t.bar, &[b"week"]);
        press(&mut t.bar, &[b"\x7f"]);
        assert_eq!(t.bar.query, "wee");
        assert!(t.bar.pending_close.is_none());
        assert!(!t.bar.backspace_closes());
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

    // -- TodoTest ---------------------------------------------------------------

    /// `bar()` with its todo file in a fresh directory holding `text`.
    #[cfg(unix)]
    fn todo_bar(text: Option<&str>) -> (T, testutil::TempDir) {
        todo_bar_with(testutil::snapshot(), text)
    }

    #[cfg(unix)]
    fn todo_bar_with(snapshot: Value, text: Option<&str>) -> (T, testutil::TempDir) {
        let dir = testutil::TempDir::new();
        let path = dir.path().join("todos.md");
        if let Some(text) = text {
            std::fs::write(&path, text).unwrap();
        }
        let env = testutil::env_lock();
        let fake = Fake::new(snapshot);
        let mut client = fake.client();
        let config = Config::default();
        let pool = client.snapshot().map(|snapshot| Pool::build(&snapshot, &config));
        let mut bar = Bar::new(client, config, Recents::new(None), Theme::new(None, None, None));
        bar.todo_path = Some(path);
        bar.bootstrap(pool, Vec::new()).expect("bootstrap");
        (T { bar, fake, _env: env }, dir)
    }

    #[cfg(unix)]
    fn todo_file(dir: &testutil::TempDir) -> String {
        std::fs::read_to_string(dir.path().join("todos.md")).unwrap_or_default()
    }

    #[cfg(unix)]
    #[test]
    fn ampersand_shows_only_the_todos_in_file_order() {
        let (mut t, _dir) = todo_bar(Some("# mine\n- b first\n  why\n- a second\n"));
        press(&mut t.bar, &[b"&"]);
        assert_eq!(t.bar.scope, "todo");
        assert_eq!(titles(&t.bar), ["b first", "a second"]);
        assert_eq!(row_item(&t.bar, 0).detail, "why");
        press(&mut t.bar, &[b"\x7f"]);
        assert_eq!(t.bar.scope, "all");
    }

    #[cfg(unix)]
    #[test]
    fn everything_lists_todos_after_the_places_and_before_the_actions() {
        let (mut t, _dir) = todo_bar(Some("- b first\n- a second\n"));
        let kinds = kinds(&t.bar);
        let first_todo = kinds.iter().position(|kind| *kind == KIND_TODO).expect("todos are in everything");
        assert!(first_todo > 0, "a fresh bar still opens on a place");
        assert!(kinds[first_todo..].iter().all(|kind| *kind == KIND_TODO));
        assert_eq!(titles(&t.bar)[first_todo..], ["b first", "a second"]);
        // A search finds them too, behind a place that matches as well.
        press(&mut t.bar, &[b"first"]);
        assert!(titles(&t.bar).contains(&"b first".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn typing_todo_narrows_everything_to_the_todos() {
        let (mut t, _dir) = todo_bar(Some("- fix login\n- buy milk\n"));
        press(&mut t.bar, &[b"Todo"]);
        assert_eq!(t.bar.scope, "all", "the word is a search, not a filter switch");
        assert_eq!(titles(&t.bar), ["fix login", "buy milk"]);
        press(&mut t.bar, &[b" milk"]);
        assert_eq!(titles(&t.bar), ["buy milk"]);
        // Enter opens the todo instead of jumping.
        press(&mut t.bar, &[b"\r"]);
        assert_eq!(t.bar.pending_edit.take().map(|todo| todo.title), Some("buy milk".into()));
        assert!(t.fake.calls("focus").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn enter_adds_the_typed_todo_to_the_file() {
        let (mut t, dir) = todo_bar(None);
        // Sigils are text here: "&" and "@" go into the todo.
        press(&mut t.bar, &[b"&", b"@bob & co", b"\r"]);
        assert_eq!(todo_file(&dir), "- @bob & co\n");
        assert_eq!(t.bar.query, "");
        assert_eq!(titles(&t.bar), ["@bob & co"]);
        assert!(t.fake.calls("focus").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn space_marks_the_selected_todo_done_and_only_it() {
        let (mut t, dir) = todo_bar(Some("- one\n- two\n  ctx\n- three\n"));
        press(&mut t.bar, &[b"&", b"\x1b[B", b" "]);
        assert_eq!(todo_file(&dir), "- one\n- [x] two\n  ctx\n- three\n");
        assert_eq!(titles(&t.bar), ["one", "three"]);
        assert_eq!(t.bar.selected, 1);
        assert_eq!(t.bar.status.take().as_deref(), Some("done: two"));
        let footer = crate::textutil::strip_ansi(&t.bar.footer(80));
        assert!(footer.trim_end().ends_with('2'), "the count leaves out the done todo: {:?}", footer);
        // Inside a todo a space is a space.
        press(&mut t.bar, &[b"buy milk", b"\r"]);
        assert_eq!(todo_file(&dir), "- one\n- [x] two\n  ctx\n- three\n- buy milk\n");
        assert!(t.fake.calls("close").is_empty(), "no tab was closed");
    }

    #[cfg(unix)]
    #[test]
    fn space_marks_a_todo_done_in_everything_but_not_a_place() {
        let (mut t, dir) = todo_bar(Some("- one\n"));
        let places = t.bar.rows.len() - 1;
        press(&mut t.bar, &[b" "]);
        assert_eq!(todo_file(&dir), "- one\n", "space on a tab does nothing");
        assert_eq!(t.bar.rows.len(), places + 1);
        t.bar.selected = places;
        press(&mut t.bar, &[b" "]);
        assert_eq!(todo_file(&dir), "- [x] one\n");
        assert_eq!(t.bar.rows.len(), places);
    }

    #[cfg(unix)]
    #[test]
    fn a_search_finds_a_done_todo_and_opens_its_context() {
        let (mut t, _dir) = todo_bar(Some("- open\n- [x] shipped login\n  the notes\n"));
        assert!(!titles(&t.bar).contains(&"shipped login".to_string()), "hidden in Everything");
        press(&mut t.bar, &[b"todo"]);
        assert_eq!(titles(&t.bar), ["open"], "the word alone lists the open todos");
        press(&mut t.bar, &[b" login"]);
        assert_eq!(titles(&t.bar), ["shipped login"]);
        assert_eq!(row_item(&t.bar, 0).status, TODO_DONE);
        press(&mut t.bar, &[b"\x15", b"shipped"]);
        assert!(titles(&t.bar).contains(&"shipped login".to_string()), "a plain search finds it too");
        press(&mut t.bar, &[b"\x15", b"&"]);
        assert_eq!(titles(&t.bar), ["open"], "the todo list leaves it out");
        press(&mut t.bar, &[b"\x7f", b"todo login", b"\r"]);
        let todo = t.bar.pending_edit.take().expect("Enter opens the done todo");
        assert_eq!((todo.title.as_str(), todo.note.as_str(), todo.done), ("shipped login", "the notes", true));
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_d_in_the_todo_list_shows_the_done_todos_newest_first() {
        let text = "- open\n- [x] by hand\n- [x] older\n  completed: 2026-11-01\n- [x] newer\n  completed: 2026-11-30\n";
        let (mut t, _dir) = todo_bar(Some(text));
        press(&mut t.bar, &[b"&"]);
        let footer = crate::textutil::strip_ansi(&t.bar.footer(120));
        assert!(footer.contains("^d show done"), "{footer:?}");
        press(&mut t.bar, &[b"\x04"]);
        assert_eq!(t.bar.scope, "done");
        assert_eq!(titles(&t.bar), ["newer", "older", "by hand"]);
        let footer = crate::textutil::strip_ansi(&t.bar.footer(120));
        assert!(footer.contains("^d show open") && !footer.contains("␣"), "{footer:?}");
        assert!(footer.trim_end().ends_with('3'), "{footer:?}");
        // The input searches them, and space does not mark anything.
        press(&mut t.bar, &[b" ", b"nex", b"\x1b[D", b"\x04"]);
        assert_eq!((t.bar.scope, t.bar.query.as_str()), ("done", "ne"), "with text, ^d deletes forward");
        assert_eq!(titles(&t.bar), ["newer"]);
        press(&mut t.bar, &[b"\r"]);
        assert_eq!(t.bar.pending_edit.take().map(|todo| todo.title), Some("newer".into()));
        // ^u would leave the list; backspace clears the search and stays.
        press(&mut t.bar, &[b"\x7f", b"\x7f", b"\x04"]);
        assert_eq!(t.bar.scope, "todo");
        assert_eq!(titles(&t.bar), ["open"]);
        press(&mut t.bar, &[b"\x04", b"\x7f"]);
        assert_eq!(t.bar.scope, "all");
    }

    #[cfg(unix)]
    #[test]
    fn todos_are_dated_when_added_and_when_done_and_show_their_days_open() {
        let (mut t, dir) = todo_bar(Some("- old\n  why\n  created: 2026-11-28\n"));
        t.bar.today = Some("2026-12-02".into());
        press(&mut t.bar, &[b"&", b"new", b"\r"]);
        assert_eq!(todo_file(&dir), "- old\n  why\n  created: 2026-11-28\n- new\n  created: 2026-12-02\n");
        assert_eq!(row_item(&t.bar, 0).meta, ["open 4d"]);
        assert_eq!(row_item(&t.bar, 1).meta, ["open 0d"]);
        assert_eq!(row_item(&t.bar, 1).detail, "", "the date is not the summary");
        press(&mut t.bar, &[b"\x1b[A", b" "]);
        assert_eq!(todo_file(&dir), "- [x] old\n  why\n  created: 2026-11-28\n  completed: 2026-12-02\n- new\n  created: 2026-12-02\n");
        press(&mut t.bar, &[b"\x04"]);
        assert_eq!(row_item(&t.bar, 0).meta, ["done 2026-12-02", "open 4d"]);
    }

    #[cfg(unix)]
    fn tagged_bar() -> (T, testutil::TempDir) {
        let (mut t, dir) = todo_bar(Some(
            "- fix login\n  tags: work\n- buy milk\n- sell screen\n  tags: game\n- hearts\n  tags: Game, #art\n",
        ));
        t.bar.config.todo_tag = Some("work".into());
        (t, dir)
    }

    #[cfg(unix)]
    /// The todos a search finds, in file order: the score orders them.
    fn todo_titles(bar: &Bar) -> Vec<String> {
        let mut found: Vec<&String> = bar.rows.iter().filter_map(|row| bar.todo_of(&bar.pool[row.item])).map(|todo| &todo.title).collect();
        found.sort_by_key(|title| bar.todos.iter().position(|todo| todo.title == **title));
        found.into_iter().cloned().collect()
    }

    #[cfg(unix)]
    #[test]
    fn the_default_tag_filters_the_todos_until_a_search_names_another() {
        let (mut t, _dir) = tagged_bar();
        press(&mut t.bar, &[b"&"]);
        assert_eq!(titles(&t.bar), ["fix login", "buy milk"], "untagged todos stay in");
        let footer = crate::textutil::strip_ansi(&t.bar.footer(110));
        assert!(footer.trim_end().ends_with("#work 2/4"), "{:?}", footer);
        press(&mut t.bar, &[b"\x7f", b"game"]);
        assert_eq!(todo_titles(&t.bar), ["sell screen", "hearts"]);
        press(&mut t.bar, &[b" art"]);
        assert_eq!(todo_titles(&t.bar), ["hearts"], "every named tag must match");
        press(&mut t.bar, &[b"\x15", b"#game"]);
        assert_eq!(todo_titles(&t.bar), ["sell screen", "hearts"], "with # too");
        press(&mut t.bar, &[b"\x15", b"sell"]);
        assert!(todo_titles(&t.bar).is_empty(), "a plain search keeps the default tag");
        press(&mut t.bar, &[b"\x15", b"milk"]);
        assert_eq!(todo_titles(&t.bar), ["buy milk"]);
        t.bar.config.todo_tag = None;
        press(&mut t.bar, &[b"\x15", b"&"]);
        assert_eq!(titles(&t.bar), ["fix login", "buy milk", "sell screen", "hearts"], "no default, no filter");
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_x_marks_a_todo_done_while_a_tag_search_is_typed() {
        let (mut t, dir) = tagged_bar();
        press(&mut t.bar, &[b"game"]);
        let first = todo_titles(&t.bar)[0].clone();
        t.bar.selected = t.bar.rows.iter().position(|row| t.bar.pool[row.item].title == first).unwrap();
        let footer = crate::textutil::strip_ansi(&t.bar.footer(110));
        assert!(footer.contains("^x done") && !footer.contains("␣"), "{footer:?}");
        press(&mut t.bar, &[b"\x18"]);
        assert_eq!(t.bar.status.take(), Some(format!("done: {}", first)));
        assert!(todo_file(&dir).contains(&format!("- [x] {}\n", first)), "{}", todo_file(&dir));
        assert_eq!(t.bar.query, "game", "the search stays");
        let done = todo_file(&dir);
        press(&mut t.bar, &[b"\x18"]);
        assert_eq!(todo_file(&dir), done, "^x on a done todo changes nothing");
        assert!(t.bar.status.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_new_todo_takes_its_typed_tags_or_the_default() {
        let (mut t, dir) = tagged_bar();
        press(&mut t.bar, &[b"&", b"glossary #game"]);
        assert_eq!(titles(&t.bar), ["sell screen", "hearts"], "the list shows where it will go");
        press(&mut t.bar, &[b"\r"]);
        assert!(todo_file(&dir).ends_with("- glossary\n  tags: game\n"), "{}", todo_file(&dir));
        assert_eq!(t.bar.status.as_deref(), Some("added glossary #game"));
        assert_eq!(titles(&t.bar), ["fix login", "buy milk"], "back on the default tag");
        press(&mut t.bar, &[b"game", b"\r"]);
        assert!(todo_file(&dir).ends_with("- game\n  tags: work\n"), "a word without # is title: {}", todo_file(&dir));
        assert_eq!(titles(&t.bar), ["fix login", "buy milk", "game"]);
    }

    #[cfg(unix)]
    #[test]
    fn changes_go_to_the_todo_as_it_is_in_the_file_now() {
        let (mut t, dir) = todo_bar(Some("- one\n- two\n"));
        press(&mut t.bar, &[b"&", b"\x1b[B"]);
        // Another bar, or a hand edit, put a todo in front of "two".
        std::fs::write(dir.path().join("todos.md"), "- zero\n- one\n- two\n").unwrap();
        press(&mut t.bar, &[b" "]);
        assert_eq!(todo_file(&dir), "- zero\n- one\n- [x] two\n");
        std::fs::write(dir.path().join("todos.md"), "- other\n").unwrap();
        press(&mut t.bar, &[b" "]);
        assert_eq!(todo_file(&dir), "- other\n", "a todo that is gone is not marked by position");
        assert!(t.bar.status.as_deref().unwrap_or("").contains("changed elsewhere"));
    }

    #[cfg(unix)]
    #[test]
    fn empty_enter_queues_the_selected_todo_for_the_editor() {
        let (mut t, dir) = todo_bar(Some("- one\n- two\n"));
        press(&mut t.bar, &[b"&", b"\x1b[B", b"\r"]);
        let todo = t.bar.pending_edit.take().expect("an edit is queued");
        assert_eq!(todo.title, "two");
        t.bar.finish_edit(todo, Ok(("two, renamed".into(), "the long\n\nversion".into())));
        assert_eq!(todo_file(&dir), "- one\n- two, renamed\n  the long\n\n  version\n");
        assert_eq!(t.bar.selected, 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_or_empty_edit_saves_nothing() {
        let (mut t, dir) = todo_bar(Some("- one\n"));
        press(&mut t.bar, &[b"&", b"\r"]);
        let todo = t.bar.pending_edit.take().unwrap();
        t.bar.finish_edit(todo.clone(), Err("vi exited with 1; todo unchanged".into()));
        t.bar.finish_edit(todo.clone(), Ok((String::new(), "note".into())));
        assert_eq!(todo_file(&dir), "- one\n");
        assert!(t.bar.status.as_deref().unwrap_or("").contains("empty title"));
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_todo_file_is_reported() {
        let (mut t, dir) = todo_bar(None);
        // A file where the todo file's folder should be: nothing can be saved.
        std::fs::write(dir.path().join("blocker"), "").unwrap();
        t.bar.todo_path = Some(dir.path().join("blocker").join("todos.md"));
        press(&mut t.bar, &[b"&", b"lost?", b"\r"]);
        assert!(t.bar.status.as_deref().unwrap_or("").contains("cannot"));
        assert_eq!(t.bar.query, "lost?", "what was typed is kept");
    }

    #[cfg(unix)]
    const SESSION: &str = "01a21e61-e3b8-7000-8784-abaa478534e2";

    /// The session the fake's `agent.start` reports.
    #[cfg(unix)]
    const NEW_SESSION: &str = "01a22e54-a77b-7000-86d6-bcc2c310655d";

    /// The fixture with the focused agent, `w1:p3`, made an oh-my-pi session.
    #[cfg(unix)]
    fn omp_snapshot() -> Value {
        let mut snapshot = testutil::snapshot();
        let Some(Value::List(agents)) = snapshot.as_dict_mut().unwrap().get_mut("agents") else { panic!("agents") };
        let agent = agents.iter_mut().find(|a| a.get("pane_id").as_str() == Some("w1:p3")).unwrap().as_dict_mut().unwrap();
        agent.insert("agent", Value::str("omp"));
        let path = format!("/home/me/.omp/agent/sessions/-work-app/2026-11-27T19-01-01-496Z_{}.jsonl", SESSION);
        agent.insert("agent_session", pyjson::loads(&format!(r#"{{"agent": "omp", "kind": "path", "value": "{}"}}"#, path)).unwrap());
        snapshot
    }

    #[cfg(unix)]
    #[test]
    fn a_todo_added_from_an_omp_pane_is_linked_to_its_session() {
        let (mut t, dir) = todo_bar_with(omp_snapshot(), None);
        let cwd = t.bar.current_item().unwrap().subtitle.clone();
        assert!(!cwd.is_empty());
        press(&mut t.bar, &[b"&", b"ship it", b"\r"]);
        assert_eq!(todo_file(&dir), format!("- ship it\n  omp: {}\n  dir: {}\n", SESSION, cwd));
        assert_eq!(row_item(&t.bar, 0).detail, "", "the link is not the todo's summary");
        assert!(t.bar.status.as_deref().unwrap_or("").contains("linked to"));
        drop(t);
        // From a pane that is not pi or oh-my-pi there is nothing to link.
        let (mut t, dir) = todo_bar(None);
        press(&mut t.bar, &[b"&", b"ship it", b"\r"]);
        assert_eq!(todo_file(&dir), "- ship it\n");
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_j_on_a_linked_todo_jumps_to_its_live_session() {
        let text = format!("- linked\n  omp: {}\n- gone\n  omp: 01a21e61-0000-7000-8784-abaa478534e2\n- last\n", SESSION);
        let (mut t, _dir) = todo_bar_with(omp_snapshot(), Some(&text));
        press(&mut t.bar, &[b"&"]);
        assert!(t.bar.footer(80).contains("jump"));
        match t.bar.handle_key("ctrl+j") {
            Some(Outcome::Jump(item)) => assert_eq!(t.bar.pool[item].pane_id.as_deref(), Some("w1:p3")),
            _ => panic!("^j should jump to the session"),
        }
        assert!(t.bar.pending_edit.is_none());
        // Enter edits a linked todo, as any other.
        assert_eq!(press(&mut t.bar, &[b"\r"]), None);
        assert_eq!(t.bar.pending_edit.take().map(|todo| todo.title), Some("linked".into()));
        // A session no pane has open: ^j is "down" again.
        press(&mut t.bar, &[b"\x1b[B"]);
        assert!(!t.bar.footer(80).contains("jump"));
        assert_eq!(press(&mut t.bar, &[b"\n"]), None);
        assert_eq!(t.bar.selected, 2);
        assert!(t.bar.pending_edit.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ctrl_j_on_an_empty_link_starts_a_session_in_a_new_tab() {
        let (mut t, dir) = todo_bar_with(omp_snapshot(), Some("- ship it\n  why\n  omp:\n"));
        let current = t.bar.current_item().unwrap().clone();
        press(&mut t.bar, &[b"&"]);
        assert!(t.bar.footer(80).contains("new session"));
        assert!(matches!(t.bar.handle_key("ctrl+j"), Some(Outcome::Cancel)), "the bar closes on the new tab");
        // No dir: line, so the session starts in the folder you came from.
        let cwd = crate::pyos::expanduser(&current.subtitle);
        assert_eq!(t.fake.calls("tab_create"), [vec!["tab_create".to_string(), current.workspace_id, "ship it".into(), cwd]]);
        assert_eq!(t.fake.calls("start"), [vec!["start".to_string(), "w1:p99".into(), "omp".into(), "todo-w1-p99".into(), String::new()]]);
        assert_eq!(todo_file(&dir), format!("- ship it\n  why\n  omp: {}\n", NEW_SESSION));
    }

    #[cfg(unix)]
    #[test]
    fn a_configured_command_starts_the_session_in_the_todos_folder() {
        let (mut t, dir) = todo_bar(Some("- ship it\n  omp:\n  dir: /work/other\n"));
        t.bar.config.session_commands.insert("omp", Value::str("om"));
        press(&mut t.bar, &[b"&"]);
        assert!(matches!(t.bar.handle_key("ctrl+j"), Some(Outcome::Cancel)));
        assert_eq!(t.fake.calls("tab_create")[0][3], "/work/other");
        assert_eq!(t.fake.calls("input"), [vec!["input".to_string(), "w1:p99".into(), "om".into()]]);
        assert!(t.fake.calls("start").is_empty(), "Herdr's own start is not used");
        assert_eq!(todo_file(&dir), format!("- ship it\n  omp: {}\n  dir: /work/other\n", NEW_SESSION));
        drop(t);
        // Claude through a command: the id goes on the command line, nothing waits.
        let (mut t, dir) = todo_bar(Some("- review\n  claude:\n"));
        t.bar.config.session_commands.insert("claude", Value::str("cl --fast"));
        press(&mut t.bar, &[b"&"]);
        t.bar.handle_key("ctrl+j");
        let typed = t.fake.calls("input").remove(0).remove(2);
        let id = typed.strip_prefix("cl --fast --session-id ").expect("the id is on the command line");
        assert!(t.fake.calls("pane_get").is_empty());
        assert_eq!(todo_file(&dir), format!("- review\n  claude: {}\n", id));
    }

    #[cfg(unix)]
    #[test]
    fn claude_gets_its_session_id_up_front() {
        let (mut t, dir) = todo_bar(Some("- review\n  claude:\n"));
        press(&mut t.bar, &[b"&"]);
        assert!(matches!(t.bar.handle_key("ctrl+j"), Some(Outcome::Cancel)));
        let start = t.fake.calls("start").remove(0);
        assert_eq!(start[2], "claude");
        let id = start[4].strip_prefix("--session-id ").expect("the id is passed to claude").to_string();
        assert!(crate::auto_title::is_session_id(&id));
        // Claude stopped at a prompt, so Herdr reported nothing: the id still links.
        assert_eq!(todo_file(&dir), format!("- review\n  claude: {}\n", id));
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
        assert!(agent.contains(&format!("{} @ agents ", accent)));
        assert!(crate::textutil::strip_ansi(&agent).contains("@ agents"));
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
    fn the_footer_names_the_delete_key_that_works() {
        let empty = crate::textutil::strip_ansi(draw(110, 20, "").rows.last().unwrap());
        let typed = crate::textutil::strip_ansi(draw(110, 20, "week").rows.last().unwrap());
        assert!(empty.contains("⌫ close"), "{:?}", empty);
        assert!(typed.contains("⌦ close"), "{:?}", typed);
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
        assert!(row.contains("action"), "{}", row);
        // The preview: the id a keybinding would use, then the description.
        assert!(plain.contains("herdr-servers.open"), "{}", plain);
        assert!(plain.contains("Every dev server running"), "{}", plain);
        let footer = crate::textutil::strip_ansi(rows.last().unwrap());
        assert!(footer.contains("⏎ run"), "{:?}", footer);
        t.bar.insert("x", false);
        t.bar.handle_key("backspace");
        t.bar.handle_key("backspace");
        let footer = crate::textutil::strip_ansi(t.bar.compose(140, 20).last().unwrap());
        assert!(footer.contains("⏎ jump"), "{:?}", footer);
    }

    #[cfg(unix)]
    #[test]
    fn the_placeholder_mentions_actions_only_when_they_are_on() {
        let without = joined(&draw(140, 20, "").rows);
        assert!(!without.contains("> actions"), "{}", without);
        let mut t = action_bar();
        let with = joined(&t.bar.compose(140, 20));
        assert!(with.contains("run an action"), "{}", with);
        assert!(with.contains("> actions"), "{}", with);
    }
}
