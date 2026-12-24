//! The per-window DOM cache: the last snapshot, the `@refs` callers hold and raw
//! page text.

use super::*;
use crate::handlers::now_ms;
use std::sync::PoisonError;
use std::time::Instant;
use tokio::sync::{MutexGuard, OwnedMutexGuard};

/// How many refs stay cached besides those of the last snapshot of the whole
/// page.
const MAX_REFS: usize = 20_000;

/// How long cached DOM stands in for the page, which does not report every
/// change: a box ticked by the app's own code, for example, or a media query.
const MAX_AGE: Duration = Duration::from_secs(10);

/// Metadata for a referenced DOM element (shared with CLI crate).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RefEntry {
    pub tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub name: String,
    pub selector: String,
    /// Opaque page-owned element identity. Modern refs never use fuzzy fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// When a reply last showed the ref.
    #[serde(skip)]
    pub shown_at: Option<Instant>,
}

/// Type alias for the ref map.
pub type RefMap = HashMap<String, RefEntry>;

/// Metadata about a snapshot capture, spelled as the page sends it. A frontend
/// that pushes its own DOM may still use the older snake_case names.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SnapshotMeta {
    #[serde(alias = "element_count")]
    pub element_count: usize,
    pub truncated: bool,
    /// What stopped the walk early: `maxElements`, `maxDepth` or `time`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated_reason: Option<String>,
    /// Some rows are only in the subtree files.
    pub split: bool,
    /// Rows folded out of the inline text.
    pub collapsed_count: usize,
    pub ref_count: usize,
    #[serde(alias = "portal_count")]
    pub portal_count: usize,
    #[serde(alias = "virtual_scroll_containers")]
    pub virtual_scroll_containers: usize,
}

/// What is known about one window's DOM: a snapshot with its refs, and the raw
/// page text, which a frontend may also push by itself.
#[derive(Debug, Clone, Default)]
pub struct DomEntry {
    pub window_id: String,
    pub html: String,
    pub text_content: String,
    pub snapshot: String,
    pub snapshot_mode: String,
    /// Refs callers may use, because a reply has shown them.
    pub refs: RefMap,
    /// All refs of the cached snapshot. Those no reply has shown stay unusable:
    /// an agent may remember their numbers from an earlier run of the app.
    pub snapshot_refs: RefMap,
    pub meta: SnapshotMeta,
    /// When `snapshot` was taken, in milliseconds.
    pub timestamp: u64,
    /// When `html` and `text_content` were read, in milliseconds. 0 is never.
    pub text_timestamp: u64,
    /// When the older of the text and `snapshot` was read.
    pub current_at: Option<Instant>,
    /// Rows a token budget kept out of `snapshot`, one text per subtree file.
    pub subtrees: Vec<String>,
    /// Snapshot session whose `refs.json` holds all of [`Self::latest_refs`].
    pub snapshot_id: Option<String>,
    /// When the last snapshot of the whole page was read that showed a caller all
    /// of its refs, or when another page took its place.
    pub snapshot_at: Option<Instant>,
    /// When the page was read, if the text covers the whole page in the default
    /// form. Text limited by depth, size or options leaves this empty.
    pub whole_page_at: Option<Instant>,
    /// A caller has seen a snapshot or refs of this window. From then on, the
    /// refs of a push are ignored: the frontend chose their numbers, and callers
    /// may know those as something else.
    pub explicit: bool,
    /// When the page last changed or was replaced by another one.
    pub(crate) changed_at: Option<Instant>,
    /// The first number no ref of this window has had. The read whose turn it is
    /// holds the lock.
    pub(crate) next_ref: Arc<Mutex<usize>>,
}

impl DomEntry {
    /// The refs a caller works with now: those that its last snapshot of the
    /// whole page has shown, and those shown since. None after a reload.
    pub fn latest_refs(&self) -> impl Iterator<Item = (&String, &RefEntry)> {
        let refs = self.refs.iter();
        refs.filter(|(_, entry)| entry.shown_at >= self.snapshot_at)
    }

    /// Let callers use the refs in `rows`, which a reply is about to show.
    pub fn show_refs(&mut self, rows: &str) {
        let ids = rows.match_indices("ref=e").map(|(at, _)| {
            let number = rows[at + 5..].bytes();
            let digits = number.take_while(u8::is_ascii_digit).count();
            &rows[at + 4..at + 5 + digits]
        });
        let shown = ids.filter_map(|id| self.snapshot_refs.get_key_value(id));
        let shown = shown.map(|(id, entry)| (id.clone(), entry.clone()));
        let shown = shown.collect();
        self.show(shown);
    }

    /// Let callers use the refs of one reply. When they hold too many, those of
    /// the oldest replies go, but not from the last snapshot of the whole page.
    /// A reply loses all of its refs or none, because the first rows of a long
    /// text are the ones its caller has seen.
    fn show(&mut self, refs: RefMap) {
        let shown_at = Some(Instant::now());
        for (id, entry) in refs {
            self.refs.insert(id, RefEntry { shown_at, ..entry });
        }
        let in_snapshot = |id: &String| self.snapshot_refs.contains_key(id);
        let others = self.refs.iter().filter(|(id, _)| !in_snapshot(id));
        let mut times: Vec<_> = others.map(|(_, entry)| entry.shown_at).collect();
        let excess = times.len().saturating_sub(MAX_REFS);
        if excess > 0 {
            let oldest = *times.select_nth_unstable(excess).1;
            self.refs
                .retain(|id, entry| entry.shown_at >= oldest || in_snapshot(id));
        }
    }

    /// The window shows another page now, in which no ref may find an element.
    /// Those without an identity could, by their selector, so they get one that
    /// no page knows.
    fn leave_page(&mut self) {
        self.changed_at = Some(Instant::now());
        self.snapshot_at = self.changed_at;
        // An answer from the outdated copy would make its refs the latest again.
        self.snapshot_refs.clear();
        for entry in self.refs.values_mut() {
            entry.identity.get_or_insert_default();
        }
    }

    /// The window is closed. One with the same label must still not use a number
    /// again.
    fn close(&mut self) {
        *self = DomEntry {
            explicit: self.explicit,
            changed_at: Some(Instant::now()),
            next_ref: self.next_ref.clone(),
            ..Default::default()
        };
    }
}

/// Something that happened to the window with this label.
type WindowEvent = (String, fn(&mut DomEntry));

/// The DOM of each window, by its label.
#[derive(Clone, Default)]
pub struct DomCache {
    windows: Arc<Mutex<HashMap<String, DomEntry>>>,
    /// What happened to windows while `windows` was in use, oldest first.
    events: Arc<std::sync::Mutex<Vec<WindowEvent>>>,
}

impl DomCache {
    pub async fn lock(&self) -> MutexGuard<'_, HashMap<String, DomEntry>> {
        let mut windows = self.windows.lock().await;
        self.catch_up(&mut windows);
        windows
    }

    /// A window starts to load another page. This and [`Self::window_closed`]
    /// are for Tauri's event hooks: they run on the main thread, which must not
    /// wait for a search to let go of the cache.
    pub fn page_started(&self, window_id: &str) {
        self.note(window_id, DomEntry::leave_page);
    }

    /// A window is gone, and with it all that is cached of its page.
    pub fn window_closed(&self, window_id: &str) {
        self.note(window_id, DomEntry::close);
    }

    fn note(&self, window_id: &str, event: fn(&mut DomEntry)) {
        self.events().push((window_id.to_string(), event));
        if let Ok(mut windows) = self.windows.try_lock() {
            self.catch_up(&mut windows);
        }
    }

    fn catch_up(&self, windows: &mut HashMap<String, DomEntry>) {
        let events = std::mem::take(&mut *self.events());
        for (window_id, event) in events {
            if let Some(entry) = windows.get_mut(&window_id) {
                event(entry);
            }
        }
    }

    fn events(&self) -> std::sync::MutexGuard<'_, Vec<WindowEvent>> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One window's turn to read refs, from choosing the first number for new ones
/// until they are cached. Without turns, a read of a page that has just loaded
/// could use numbers that another read is bringing from the page before.
pub struct RefTurn {
    next: OwnedMutexGuard<usize>,
    cache: DomCache,
    window_id: String,
}

impl RefTurn {
    /// The first number no ref of this window has had.
    pub fn ref_start(&self) -> usize {
        *self.next
    }

    fn mark_used(&mut self, refs: &RefMap) {
        for id in refs.keys() {
            if let Some(Ok(number)) = id.strip_prefix('e').map(str::parse::<usize>) {
                *self.next = self.next.max(number.saturating_add(1));
            }
        }
    }

    /// Cache a snapshot of the whole page. Its `refs`, which a reply shows, join
    /// those callers hold. Raw page text it does not bring along stays as last
    /// read.
    pub async fn store(mut self, mut snapshot: DomEntry) {
        self.mark_used(&snapshot.snapshot_refs);
        let mut cache = self.cache.lock().await;
        let cached = cache.entry(self.window_id.clone()).or_default();
        if snapshot.text_timestamp == 0 {
            snapshot.html = std::mem::take(&mut cached.html);
            snapshot.text_content = std::mem::take(&mut cached.text_content);
            snapshot.text_timestamp = cached.text_timestamp;
            snapshot.current_at = cached.current_at;
        }
        let shown = std::mem::replace(&mut snapshot.refs, std::mem::take(&mut cached.refs));
        *cached = DomEntry {
            window_id: self.window_id,
            snapshot_at: snapshot.snapshot_at.or(cached.snapshot_at),
            explicit: true,
            changed_at: cached.changed_at,
            next_ref: cached.next_ref.clone(),
            ..snapshot
        };
        cached.show(shown);
    }

    /// Cache the refs of single elements or part of the page, which a reply
    /// shows, beside those callers hold.
    pub async fn merge(mut self, refs: RefMap) {
        if refs.is_empty() {
            return;
        }
        self.mark_used(&refs);
        let mut cache = self.cache.lock().await;
        let cached = cache.entry(self.window_id.clone()).or_default();
        cached.window_id = self.window_id;
        cached.snapshot_id = None;
        cached.explicit = true;
        cached.show(refs);
        if cached.snapshot.is_empty() {
            cached.timestamp = now_ms();
        }
    }
}

impl PluginState {
    /// Take a push from the page, which has changed. Content refreshes the raw
    /// text and, until a caller has seen refs, the snapshot.
    pub async fn push_dom(&self, entry: DomEntry) {
        let content = [&entry.html, &entry.text_content, &entry.snapshot];
        if content.iter().all(|text| text.is_empty()) {
            if let Some(cached) = self.dom_cache.lock().await.get_mut(&entry.window_id) {
                cached.changed_at = Some(Instant::now());
            }
            return;
        }
        let mut turn = self.number_refs(&entry.window_id).await;
        let mut cache = self.dom_cache.lock().await;
        let cached = cache.entry(entry.window_id.clone()).or_default();
        let now = Some(Instant::now());
        if cached.explicit {
            cached.html = entry.html;
            cached.text_content = entry.text_content;
            cached.text_timestamp = entry.timestamp;
            cached.changed_at = now;
            return;
        }
        turn.mark_used(&entry.refs);
        *cached = DomEntry {
            refs: RefMap::new(),
            snapshot_refs: entry.refs,
            text_timestamp: entry.timestamp,
            current_at: now,
            changed_at: cached.changed_at,
            next_ref: cached.next_ref.clone(),
            ..entry
        };
    }

    pub async fn get_dom(&self, window_id: &str) -> Option<DomEntry> {
        let cache = self.dom_cache.lock().await;
        cache
            .get(window_id)
            .filter(|entry| !entry.window_id.is_empty())
            .cloned()
    }

    /// Answer a caller from the cached snapshot and page text. `None` when
    /// nothing is cached or, unless `outdated` will do, when the page may have
    /// changed since.
    pub async fn read_dom<T>(
        &self,
        window_id: &str,
        outdated: bool,
        answer: impl FnOnce(&mut DomEntry) -> T,
    ) -> Option<T> {
        let mut cache = self.dom_cache.lock().await;
        let entry = cache.get_mut(window_id)?;
        if entry.snapshot.is_empty() || !(outdated || self.is_current(entry, entry.current_at)) {
            return None;
        }
        entry.explicit = true;
        Some(answer(entry))
    }

    /// Whether what `entry` holds of the page, read `at`, can still stand in for
    /// it. After a command it cannot: the page's report of what that changed may
    /// be on its way.
    pub fn is_current(&self, entry: &DomEntry, at: Option<Instant>) -> bool {
        let window = format!("ui/window/{}", entry.window_id);
        let resources = &self.workflow.resources;
        let acted = resources.last_exclusive(&["backend", &window]);
        let changed = acted.max(entry.changed_at);
        at > changed && at.is_some_and(|at| at.elapsed() < MAX_AGE)
    }

    /// Wait for the turn to read refs of this window.
    pub async fn number_refs(&self, window_id: &str) -> RefTurn {
        let mut cache = self.dom_cache.lock().await;
        let entry = cache.entry(window_id.to_string()).or_default();
        let next = entry.next_ref.clone();
        drop(cache);
        RefTurn {
            next: next.lock_owned().await,
            cache: self.dom_cache.clone(),
            window_id: window_id.to_string(),
        }
    }
}

#[cfg(test)]
mod explicit_snapshot_tests {
    use super::*;
    use std::ops::Range;

    fn refs(ids: impl IntoIterator<Item = usize>, name: &str) -> RefMap {
        ids.into_iter()
            .map(|id| {
                let entry = RefEntry {
                    tag: "input".into(),
                    role: Some("textbox".into()),
                    name: name.into(),
                    selector: "input".into(),
                    ..Default::default()
                };
                (format!("e{id}"), entry)
            })
            .collect()
    }

    fn entry(html: &str, ref_name: &str) -> DomEntry {
        DomEntry {
            window_id: "main".into(),
            html: html.into(),
            snapshot: format!("- textbox \"{ref_name}\" [ref=e1]"),
            snapshot_mode: "ai".into(),
            refs: refs([1], ref_name),
            timestamp: 1,
            ..Default::default()
        }
    }

    /// A snapshot of the whole page, whose reply shows all of its refs.
    fn snapshot(ids: Range<usize>, name: &str) -> DomEntry {
        DomEntry {
            refs: refs(ids.clone(), name),
            snapshot_refs: refs(ids, name),
            ..entry("", name)
        }
    }

    /// What the page sends after it has changed.
    fn notice() -> DomEntry {
        DomEntry {
            window_id: "main".into(),
            ..Default::default()
        }
    }

    fn new_state() -> (PluginState, PathBuf) {
        let dir = std::env::temp_dir().join(format!("connector-dom-{}", uuid::Uuid::new_v4()));
        (PluginState::new(dir.clone()).unwrap(), dir)
    }

    // git-strata #7: a pushed snapshot used to renumber the refs a caller had
    // just read, so `fill @e7` wrote into a different input and still reported
    // success.
    #[tokio::test]
    async fn a_push_keeps_the_refs_of_an_explicit_snapshot() {
        let (state, dir) = new_state();
        let snapshot = DomEntry {
            text_timestamp: 5_000,
            timestamp: 5_000,
            ..entry("<old/>", "Filter sessions")
        };
        state.number_refs("main").await.store(snapshot).await;
        state
            .push_dom(DomEntry {
                timestamp: 9_000,
                ..entry("<new/>", "Commit message")
            })
            .await;
        let kept = state.get_dom("main").await.unwrap();
        assert_eq!(kept.refs["e1"].name, "Filter sessions");
        assert!(kept.snapshot.contains("Filter sessions"));
        assert!(kept.explicit);
        assert_eq!(kept.html, "<new/>", "the raw DOM still refreshes");
        assert_eq!(kept.timestamp, 5_000, "the snapshot keeps its time");
        assert_eq!(kept.text_timestamp, 9_000, "and the page text has its own");
        state
            .number_refs("main")
            .await
            .store(entry("", "Commit message"))
            .await;
        let replaced = state.get_dom("main").await.unwrap();
        assert_eq!(replaced.refs["e1"].name, "Commit message");
        assert_eq!(replaced.html, "<new/>", "a snapshot alone reads no HTML");
        assert_eq!(replaced.text_timestamp, 9_000);
        let _ = std::fs::remove_dir_all(dir);
    }

    // git-strata retest (5): `logs -l error,warn` showed entries from before
    // the current launch.
    #[test]
    fn each_launch_starts_fresh_logs_and_keeps_the_previous_run() {
        let dir = std::env::temp_dir().join(format!("connector-logs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("console.log"), "{\"level\":\"error\"}\n").unwrap();
        let _state = PluginState::new(dir.clone()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("console.log")).unwrap(),
            ""
        );
        assert!(
            std::fs::read_to_string(dir.join("console.prev.log"))
                .unwrap()
                .contains("error")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn pushes_replace_each_other_until_a_caller_reads_one() {
        let (state, dir) = new_state();
        state.push_dom(entry("<a/>", "One")).await;
        state.push_dom(entry("<b/>", "Two")).await;
        let unseen = state.get_dom("main").await.unwrap();
        assert!(unseen.snapshot.contains("Two"));
        assert!(
            unseen.refs.is_empty(),
            "an @e1 from before an app restart must not click something else"
        );
        let show = |entry: &mut DomEntry| entry.show_refs(&entry.snapshot.clone());
        state.read_dom("main", true, show).await.unwrap();
        state.push_dom(entry("<c/>", "Three")).await;
        assert_eq!(state.get_dom("main").await.unwrap().refs["e1"].name, "Two");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn refs_of_part_of_the_page_join_those_callers_hold() {
        let (state, dir) = new_state();
        assert!(state.get_dom("main").await.is_none());
        let turn = state.number_refs("main").await;
        assert_eq!(turn.ref_start(), 0);
        assert!(
            state.get_dom("main").await.is_none(),
            "still nothing cached"
        );
        turn.store(DomEntry {
            snapshot_id: Some("session".into()),
            ..snapshot(1..2, "Save")
        })
        .await;
        let turn = state.number_refs("main").await;
        assert_eq!(turn.ref_start(), 2, "after e1, although e0 is free");
        turn.merge(refs([2, 3], "Row")).await;
        let merged = state.get_dom("main").await.unwrap();
        assert_eq!(merged.refs["e1"].name, "Save");
        assert_eq!(merged.refs["e3"].name, "Row");
        assert!(merged.snapshot.contains("Save"), "the text is unchanged");
        assert_eq!(merged.timestamp, 1);
        assert_eq!(merged.snapshot_id, None, "its refs.json has no e3");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn refs_join_a_snapshot_nobody_has_read_and_keep_their_numbers() {
        let (state, dir) = new_state();
        state.push_dom(entry("<a/>", "Unseen")).await;
        let turn = state.number_refs("main").await;
        assert_eq!(
            turn.ref_start(),
            2,
            "its numbers stay taken, in case it is read"
        );
        turn.merge(refs([2], "Found")).await;
        state
            .push_dom(DomEntry {
                refs: refs([2], "Renumbered"),
                ..entry("<b/>", "Later")
            })
            .await;
        let cached = state.get_dom("main").await.unwrap();
        assert_eq!(cached.refs.len(), 1);
        assert_eq!(cached.refs["e2"].name, "Found");
        assert_eq!(cached.html, "<b/>");

        let turn = state.number_refs("other").await;
        turn.merge(refs([0], "Found")).await;
        let cached = state.get_dom("other").await.unwrap();
        assert!(cached.timestamp > 0, "refs carry their own time");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn refs_are_usable_once_a_reply_has_shown_them() {
        let (state, dir) = new_state();
        let own_read = |ids: Range<usize>| DomEntry {
            refs: RefMap::new(),
            ..snapshot(ids, "Row")
        };
        let turn = state.number_refs("main").await;
        turn.store(snapshot(0..2, "Save")).await;
        let turn = state.number_refs("main").await;
        turn.store(own_read(0..20)).await;
        let show = |entry: &mut DomEntry| entry.show_refs("- row [ref=e3]\n- row [ref=e12, x]");
        state.read_dom("main", true, show).await.unwrap();
        let turn = state.number_refs("main").await;
        assert_eq!(turn.ref_start(), 20, "after refs nobody was shown, too");
        turn.store(own_read(10..40)).await;
        let cached = state.get_dom("main").await.unwrap();
        let mut usable: Vec<_> = cached.refs.keys().map(String::as_str).collect();
        usable.sort_unstable();
        assert_eq!(usable, ["e0", "e1", "e12", "e3"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn overlapping_reads_take_turns_to_number_refs() {
        let (state, dir) = new_state();
        let first = state.number_refs("main").await;
        let waiting = tokio::spawn({
            let state = state.clone();
            async move { state.number_refs("main").await.ref_start() }
        });
        let pushing = tokio::spawn({
            let state = state.clone();
            async move { state.push_dom(entry("<a/>", "Pushed")).await }
        });
        let other = state.number_refs("other").await;
        assert_eq!(other.ref_start(), 0, "per window");
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished() && !pushing.is_finished());
        first.merge(refs(0..5, "First")).await;
        assert_eq!(waiting.await.unwrap(), 5);
        pushing.await.unwrap();
        let cached = state.get_dom("main").await.unwrap();
        assert_eq!(cached.refs["e1"].name, "First");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn refs_are_forgotten_by_whole_replies_and_never_those_of_the_snapshot() {
        let (state, dir) = new_state();
        let show = async |ids: Range<usize>| {
            let turn = state.number_refs("main").await;
            turn.merge(refs(ids, "Row")).await;
        };
        let known = async |id: usize| {
            let refs = state.get_dom("main").await.unwrap().refs;
            refs.contains_key(&format!("e{id}"))
        };
        let turn = state.number_refs("main").await;
        turn.store(snapshot(0..20_010, "Page")).await;
        show(30_000..30_005).await;
        show(30_000..30_001).await;
        show(40_000..59_999).await;
        assert!(known(30_000).await, "shown again since");
        assert!(!known(30_001).await && !known(30_004).await);
        assert!(known(0).await && known(20_009).await, "of the snapshot");

        show(60_000..60_010).await;
        assert!(!known(30_000).await);
        assert!(known(40_000).await, "the first row of a large table");
        show(70_000..90_000).await;
        assert!(!known(59_998).await && !known(60_009).await);
        assert!(known(70_000).await && known(89_999).await);

        let turn = state.number_refs("main").await;
        assert_eq!(turn.ref_start(), 90_000);
        turn.store(snapshot(90_000..90_001, "New page")).await;
        assert!(!known(0).await, "of the last snapshot but one");
        assert!(known(70_000).await && known(90_000).await);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cached_dom_is_outdated_once_the_page_reports_a_change() {
        let (state, dir) = new_state();
        let read = |text: &str| DomEntry {
            text_content: text.into(),
            text_timestamp: now_ms(),
            timestamp: now_ms(),
            current_at: Some(Instant::now()),
            whole_page_at: Some(Instant::now()),
            ..entry("<a/>", "Save")
        };
        let current = async || state.read_dom("main", false, |_| ()).await.is_some();
        let turn = state.number_refs("main").await;
        turn.store(read("Before")).await;
        assert!(current().await);
        state.push_dom(notice()).await;
        assert!(!current().await);
        let cached = state.get_dom("main").await.unwrap();
        assert_eq!(cached.text_content, "Before", "better than nothing");
        assert!(cached.text_timestamp > 0, "and its age is known");
        assert!(cached.refs.contains_key("e1"));
        assert!(!state.is_current(&cached, cached.whole_page_at));

        let turn = state.number_refs("main").await;
        let without_text = DomEntry {
            text_timestamp: 0,
            ..read("")
        };
        turn.store(without_text).await;
        assert!(!current().await, "the text is still from before");
        let turn = state.number_refs("main").await;
        turn.store(read("After")).await;
        assert!(current().await);

        let turn = state.number_refs("main").await;
        let under_way = read("Before the next change");
        state.push_dom(notice()).await;
        turn.store(under_way).await;
        assert!(!current().await, "the read may have missed the change");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_new_page_outdates_all_that_was_read_of_the_last_one() {
        let (state, dir) = new_state();
        let read = |name: &str| DomEntry {
            text_timestamp: now_ms(),
            current_at: Some(Instant::now()),
            ..entry("<a/>", name)
        };
        let current = async || state.read_dom("main", false, |_| ()).await.is_some();
        let turn = state.number_refs("main").await;
        turn.store(read("Before")).await;
        state.dom_cache.page_started("other");
        assert!(current().await);
        // The main thread does not wait for a search.
        let search = state.dom_cache.lock().await;
        state.dom_cache.page_started("main");
        drop(search);
        assert!(!current().await);
        let cached = state.get_dom("main").await.unwrap();
        let identity = cached.refs["e1"].identity.as_deref();
        assert_eq!(identity, Some(""), "its selector may match here, too");
        let latest = cached.latest_refs().next();
        assert!(latest.is_none(), "nobody works with them any more");

        let turn = state.number_refs("main").await;
        let answered_before = read("Before");
        state.dom_cache.page_started("main");
        turn.store(answered_before).await;
        assert!(!current().await);
        let turn = state.number_refs("main").await;
        turn.store(read("After")).await;
        assert!(current().await);

        state
            .push_dom(DomEntry {
                window_id: "app".into(),
                ..entry("<a/>", "Pushed")
            })
            .await;
        state.dom_cache.page_started("app");
        let turn = state.number_refs("app").await;
        turn.store(entry("", "New page")).await;
        let text = state.read_dom("app", false, |_| ()).await;
        assert!(text.is_none(), "the text is still of the last page");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_closed_window_is_forgotten_but_not_the_numbers_of_its_refs() {
        let (state, dir) = new_state();
        let turn = state.number_refs("main").await;
        turn.store(snapshot(0..3, "First")).await;
        state.dom_cache.window_closed("main");
        let left = state.dom_cache.windows.lock().await["main"].clone();
        assert!(left.snapshot.is_empty() && left.snapshot_refs.is_empty());
        assert!(state.get_dom("main").await.is_none(), "no ref is left");

        let turn = state.number_refs("main").await;
        assert_eq!(turn.ref_start(), 3);
        turn.store(snapshot(3..5, "Second")).await;
        // The main thread does not wait for a search.
        let search = state.dom_cache.lock().await;
        state.dom_cache.window_closed("main");
        drop(search);
        assert!(state.get_dom("main").await.is_none());

        state.push_dom(entry("<a/>", "Pushed")).await;
        let pushed = state.read_dom("main", true, |_| ()).await;
        assert!(pushed.is_none(), "e1 has had a meaning in this window");

        let turn = state.number_refs("main").await;
        assert_eq!(turn.ref_start(), 5);
        let answered_before = DomEntry {
            text_timestamp: now_ms(),
            current_at: Some(Instant::now()),
            ..snapshot(5..6, "Third")
        };
        state.dom_cache.window_closed("main");
        turn.store(answered_before).await;
        let late = state.read_dom("main", false, |_| ()).await;
        assert!(late.is_none(), "it is not what a new window shows");
        assert_eq!(state.number_refs("main").await.ref_start(), 6);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cached_dom_is_outdated_when_text_is_newer_than_the_snapshot_or_old() {
        let (state, dir) = new_state();
        let current = async || state.read_dom("main", false, |_| ()).await.is_some();
        assert!(!current().await);
        state.push_dom(entry("<a/>", "One")).await;
        if let Some(entry) = state.dom_cache.lock().await.get_mut("main") {
            entry.current_at = Instant::now().checked_sub(Duration::from_secs(10));
        }
        assert!(!current().await, "too old");
        state.push_dom(entry("<a/>", "One")).await;
        assert!(current().await);
        state.push_dom(entry("<b/>", "Two")).await;
        assert!(!current().await, "the snapshot a caller read stays");
        assert!(state.read_dom("main", true, |_| ()).await.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn snapshot_meta_reads_page_and_older_names_and_writes_page_names() {
        let page: SnapshotMeta = serde_json::from_str(
            r#"{"elementCount":7,"truncated":true,"truncatedReason":"time","split":true,
                "collapsedCount":3,"refCount":5,"portalCount":2,"virtualScrollContainers":1,
                "semanticCoverage":{"iframe":"unsupported"},"overlays":[]}"#,
        )
        .unwrap();
        assert_eq!(page.element_count, 7);
        assert_eq!(page.truncated_reason.as_deref(), Some("time"));
        let written = serde_json::to_value(&page).unwrap();
        assert_eq!(written["elementCount"], 7);
        assert_eq!(written["collapsedCount"], 3);
        assert_eq!(written["refCount"], 5);
        assert_eq!(written["portalCount"], 2);
        assert_eq!(written["virtualScrollContainers"], 1);

        let older: SnapshotMeta = serde_json::from_str(
            r#"{"element_count":4,"portal_count":2,"virtual_scroll_containers":1,"truncated":false}"#,
        )
        .unwrap();
        assert_eq!(
            (
                older.element_count,
                older.portal_count,
                older.virtual_scroll_containers
            ),
            (4, 2, 1)
        );
    }
}
