//! The client cache: see the [crate docs](crate#client-cache) for when to
//! use it, and [`use_cached`] for how a read is answered.

mod hook;

mod store;

pub use hook::*;

use crate::{CacheKey, CacheableFn};
use dioxus::prelude::{GlobalSignal, Signal, document, spawn, use_hook};
use serde::Serialize;
use std::{
    any::Any,
    borrow::Cow,
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

/// The server renders for every visitor from one process, so nothing is
/// cached there: every read fetches, and invalidation does nothing.
pub(crate) const ENABLED: bool = !cfg!(feature = "server");

/// The `fetched_at` of an entry that must be refetched: invalidated, or
/// restored from the persistent store.
pub(crate) const STALE: i64 = i64::MIN;

/// Stored under this key: whose data the persistent store holds.
const OWNER_KEY: &str = "\u{1f}owner";

/// Settings for the client cache, given once to [`use_client_cache`].
///
/// ```
/// use g3_cache::CacheConfig;
/// use std::time::Duration;
///
/// let config = CacheConfig::new("media-mancer").keep_for(Duration::from_secs(3 * 24 * 60 * 60));
/// ```
#[derive(Clone, Debug)]
pub struct CacheConfig {
    pub(crate) name: Cow<'static, str>,
    pub(crate) share_for: Duration,
    pub(crate) keep_for: Duration,
    pub(crate) revalidate_on_focus: bool,
    pub(crate) focus_gap: Duration,
    pub(crate) max_entries: usize,
    pub(crate) max_bytes: usize,
}

impl CacheConfig {
    /// Settings with the defaults below. `name` names the persistent store
    /// (the IndexedDB database, or the redb file on mobile), so it must be
    /// unique to the app on a device or origin.
    pub fn new(name: impl Into<Cow<'static, str>>) -> Self {
        Self {
            name: name.into(),
            share_for: Duration::from_secs(2),
            keep_for: Duration::from_secs(7 * 24 * 60 * 60),
            revalidate_on_focus: true,
            focus_gap: Duration::from_secs(30),
            max_entries: 256,
            max_bytes: 32 * 1024 * 1024,
        }
    }

    /// The persistent store's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Maximum answers in each store. Default 256; zero disables storage.
    pub fn max_entries(mut self, count: usize) -> Self {
        self.max_entries = count;
        self
    }

    /// Maximum combined JSON payload bytes in each store. Default 32 MiB.
    /// This estimates payload size, not the allocator or database overhead.
    pub fn max_bytes(mut self, bytes: usize) -> Self {
        self.max_bytes = bytes;
        self
    }

    /// How recent a fetch a screen may reuse instead of repeating it when it
    /// opens. Default 2 s. This only merges the reads of components that
    /// mount together (a screen and its children reading the same thing);
    /// keep it short, since a change made without [`invalidate_cached`] shows only
    /// once something refetches.
    pub fn share_for(mut self, duration: Duration) -> Self {
        self.share_for = duration;
        self
    }

    /// How old a stored value may be and still be shown on a cold start
    /// while its refetch runs. Default 7 days: an older list is more
    /// misleading than a loading state.
    pub fn keep_for(mut self, duration: Duration) -> Self {
        self.keep_for = duration;
        self
    }

    /// Whether returning to the app (the tab or window regaining focus, the
    /// app coming back to the foreground, the network coming back) refetches
    /// every mounted read. Default on. This is what shows changes made on
    /// another device on a screen that stayed open; see the
    /// [crate docs](crate#several-devices).
    pub fn revalidate_on_focus(mut self, on: bool) -> Self {
        self.revalidate_on_focus = on;
        self
    }

    /// The least time between two refetches caused by focus. Default 30 s,
    /// so switching windows back and forth doesn't refetch every time.
    pub fn focus_gap(mut self, duration: Duration) -> Self {
        self.focus_gap = duration;
        self
    }
}

static CONFIG: OnceLock<CacheConfig> = OnceLock::new();

pub(crate) fn config() -> &'static CacheConfig {
    CONFIG.get_or_init(|| CacheConfig::new("g3-cache"))
}

/// Sets up the client cache. Call once, at the top of the app's root
/// component, before any cached read.
///
/// ```ignore
/// fn App() -> Element {
///     g3_cache::use_client_cache(g3_cache::CacheConfig::new("media-mancer"));
///     // ...
/// }
/// ```
///
/// Without it, reads are still cached with default settings, but a store
/// named `g3-cache` is shared with any other g3 app on the same origin, and
/// nothing refetches on focus.
///
/// Persisting reads to disk also needs [`set_cache_owner`]: until the app has
/// said whose data this is, the cache keeps everything in memory only.
pub fn use_client_cache(config: CacheConfig) {
    use_hook(move || {
        // The server renders the root component once per request, and has
        // no client cache to configure.
        if !ENABLED {
            return;
        }
        if CONFIG.set(config).is_err() {
            tracing::warn!(
                "g3-cache: `use_client_cache` ran more than once, or after the first cached \
                 read; the later settings are ignored. Call it once, first thing in the root \
                 component."
            );
        }
        if self::config().revalidate_on_focus {
            spawn(revalidate_on_focus());
        }
    });
}

/// Refetches every mounted read whenever the app comes back into view.
/// Page visibility and focus events reach the webview on mobile as well as
/// the browser, so one listener covers every client.
async fn revalidate_on_focus() {
    const SCRIPT: &str = r#"
        const send = () => dioxus.send(null);
        document.addEventListener("visibilitychange", () => {
            if (document.visibilityState === "visible") send();
        });
        window.addEventListener("focus", send);
        window.addEventListener("online", send);
        await new Promise(() => {});
    "#;
    let mut events = document::eval(SCRIPT);
    let mut last = now_ms();
    while events.recv::<()>().await.is_ok() {
        let gap = i64::try_from(config().focus_gap.as_millis()).unwrap_or(i64::MAX);
        if now_ms().saturating_sub(last) >= gap {
            last = now_ms();
            invalidate_all_cached();
        }
    }
}

struct MemoryEntry {
    value: Arc<dyn Any + Send + Sync>,
    fetched_at: i64,
    accessed: u64,
    bytes: usize,
    measure: fn(&dyn Any) -> usize,
}

// Process-wide, not thread-local. On Android, Dioxus runs event handlers on
// WebView worker threads while it renders on its own, so a handler saw an
// empty cache of its own: `Cached::peek` answered `None` for a screen that
// was showing data, and handler-side edits and invalidations missed the
// entries the screens read.
static OWNER_GENERATION: AtomicU64 = AtomicU64::new(0);

static ACCESS: AtomicU64 = AtomicU64::new(0);

static MEMORY: Mutex<BTreeMap<CacheKey, MemoryEntry>> = Mutex::new(BTreeMap::new());

/// Whether this run has called `set_cache_owner`, which allows writing to the
/// persistent store.
static OWNER_SET: AtomicBool = AtomicBool::new(false);

/// Whether the persistent store holds a signed-in owner's data, which allows
/// reading it. Checked once, on the first restore.
static STORE_OWNED: Mutex<Option<bool>> = Mutex::new(None);

/// The owner the current owner generation belongs to (empty for nobody),
/// with that generation: set when a [`set_cache_owner`] call starts it, and
/// taken back if that call is dropped before it finishes. A later call for
/// the same owner in the same generation has nothing to do.
static GENERATION_OWNER: Mutex<Option<(u64, String)>> = Mutex::new(None);

fn generation_owner() -> MutexGuard<'static, Option<(u64, String)>> {
    GENERATION_OWNER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One [`set_cache_owner`] call's claim on [`GENERATION_OWNER`]. Dropped
/// unfinished (its task cancelled), it withdraws the claim, so the next
/// call for that owner does the work again instead of trusting it.
struct OwnerChange {
    generation: u64,
    finished: bool,
}

impl OwnerChange {
    fn start(generation: u64, owner: &str) -> Self {
        *generation_owner() = Some((generation, owner.to_owned()));
        Self {
            generation,
            finished: false,
        }
    }

    fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for OwnerChange {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut claim = generation_owner();
        if claim
            .as_ref()
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            *claim = None;
        }
    }
}

pub(crate) fn owner_generation() -> u64 {
    OWNER_GENERATION.load(Ordering::Relaxed)
}

fn next_access() -> u64 {
    ACCESS.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// The memory cache. A panic while it was held cannot leave an entry half
/// written, so a poisoned lock is still usable.
fn memory() -> MutexGuard<'static, BTreeMap<CacheKey, MemoryEntry>> {
    MEMORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn store_owned_flag() -> Option<bool> {
    *STORE_OWNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn set_store_owned(owned: Option<bool>) {
    *STORE_OWNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = owned;
}

fn trim_memory(memory: &mut BTreeMap<CacheKey, MemoryEntry>, limits: &CacheConfig) {
    while memory.len() > limits.max_entries
        || memory.values().map(|entry| entry.bytes).sum::<usize>() > limits.max_bytes
    {
        let Some(key) = memory
            .iter()
            .min_by_key(|(_, entry)| entry.accessed)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        memory.remove(&key);
    }
}

/// Bumped by every invalidation and by [`set_cache_owner`]; every cached read
/// subscribes to it, so each rechecks its entry (cheaply, unless the entry
/// was invalidated).
pub(crate) static EPOCH: GlobalSignal<u64> = Signal::global(|| 0);

pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(crate) fn remembered<T: Clone + 'static>(key: &CacheKey) -> Option<(T, i64)> {
    if !ENABLED {
        return None;
    }
    let mut memory = memory();
    let entry = memory.get_mut(key)?;
    entry.accessed = next_access();
    let value = entry.value.downcast_ref::<T>()?.clone();
    Some((value, entry.fetched_at))
}

pub(crate) fn remember<T: Serialize + Send + Sync + 'static>(
    key: &CacheKey,
    value: T,
    fetched_at: i64,
) {
    if ENABLED {
        let Ok(bytes) = serde_json::to_vec(&value).map(|json| json.len()) else {
            return;
        };
        if bytes > config().max_bytes || config().max_entries == 0 {
            memory().remove(key);
            return;
        }
        let entry = MemoryEntry {
            value: Arc::new(value),
            fetched_at,
            accessed: next_access(),
            bytes,
            measure: |value| {
                value
                    .downcast_ref::<T>()
                    .and_then(|value| serde_json::to_vec(value).ok())
                    .map_or(usize::MAX, |json| json.len())
            },
        };
        let mut memory = memory();
        memory.insert(key.clone(), entry);
        trim_memory(&mut memory, config());
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Stored<T> {
    saved_at: i64,
    value: T,
}

pub(crate) async fn restore<T: serde::de::DeserializeOwned>(key: &CacheKey) -> Option<T> {
    let generation = owner_generation();
    if !ENABLED || !store_owned().await {
        return None;
    }
    let stored: Stored<T> = serde_json::from_str(&store::load(&key.storage_key()).await?).ok()?;
    if generation != owner_generation() {
        return None;
    }
    let keep_for = i64::try_from(config().keep_for.as_millis()).unwrap_or(i64::MAX);
    (now_ms().saturating_sub(stored.saved_at) < keep_for).then_some(stored.value)
}

pub(crate) async fn persist<T: Serialize>(key: &CacheKey, value: &T) {
    if !ENABLED || !OWNER_SET.load(Ordering::Relaxed) {
        return;
    }
    let stored = Stored {
        saved_at: now_ms(),
        value,
    };
    if let Ok(json) = serde_json::to_string(&stored) {
        store::save(&key.storage_key(), &json, owner_generation()).await;
    }
}

async fn store_owned() -> bool {
    let generation = owner_generation();
    if let Some(owned) = store_owned_flag() {
        return owned;
    }
    let owned = store::load(OWNER_KEY)
        .await
        .is_some_and(|owner| !owner.is_empty());
    if generation != owner_generation() {
        return false;
    }
    set_store_owned(Some(owned));
    owned
}

/// Tells the cache whose data it holds: the signed-in user's id, or `None`
/// when signed out. Call it whenever the signed-in user is known or changes,
/// including on sign-out.
///
/// When the owner differs from the one the persistent store was written
/// for, or is `None`, the whole cache (memory and store) is emptied, so one
/// person never sees another's lists on a shared device. Calling it again
/// with the owner the last call set (the same id, or `None` twice) does
/// nothing, even while that call is still running, so it is safe to call on
/// every session check.
///
/// Pass `None` only once you know nobody is signed in, never while still
/// finding out: it empties the cache, so an app that says "nobody" before
/// its session check answers starts every launch cold. Resolve the user on
/// the server (`use_server_future`), or wait for the check.
///
/// Until this is first called, the cache **keeps everything in memory
/// only**. An app that never calls it is still safe, just without instant
/// cold starts. A store written in an earlier run is still read on a cold
/// start before this is called: it only ever holds the data of whoever was
/// signed in last, and this empties it if that is no longer the case.
pub async fn set_cache_owner(owner: Option<String>) {
    if !ENABLED {
        return;
    }
    let owner = owner.unwrap_or_default();
    // The same owner again (a session check that reran, a layout that
    // remounted): the cache already holds, or is loading, this owner's data.
    // Starting over would empty every mounted screen until it refetched.
    if generation_owner()
        .as_ref()
        .is_some_and(|(generation, settled)| *generation == owner_generation() && *settled == owner)
    {
        return;
    }
    // The first owner of this run, and the one the store already holds (the
    // usual launch): what the screens restored from the store before this call
    // is that owner's, so it stands. Starting a new generation here would throw
    // those reads away and hold the screens back until the store had been
    // checked again, which on a cold start is most of the first paint.
    if !owner.is_empty() && generation_owner().is_none() && confirm_stored_owner(&owner).await {
        return;
    }
    let generation = owner_generation().wrapping_add(1);
    OWNER_GENERATION.store(generation, Ordering::Relaxed);
    let change = OwnerChange::start(generation, &owner);
    OWNER_SET.store(false, Ordering::Relaxed);
    set_store_owned(Some(false));
    memory().clear();
    *EPOCH.write() += 1;
    let stored_owner = store::load(OWNER_KEY).await;
    if generation != owner_generation() {
        return;
    }
    if !owner.is_empty() && stored_owner.as_deref() == Some(owner.as_str()) {
        set_store_owned(Some(true));
        OWNER_SET.store(true, Ordering::Relaxed);
        store::prune(generation).await;
        change.finish();
        *EPOCH.write() += 1;
        return;
    }
    store::clear(generation).await;
    if generation != owner_generation() {
        return;
    }
    store::save(OWNER_KEY, &owner, generation).await;
    if generation != owner_generation() {
        return;
    }
    set_store_owned(Some(!owner.is_empty()));
    OWNER_SET.store(!owner.is_empty(), Ordering::Relaxed);
    change.finish();
    *EPOCH.write() += 1;
}

/// Takes `owner` as this run's owner without a new generation, if the store
/// was written for that owner and nothing changed the generation meanwhile.
/// Returns whether it did; otherwise the caller starts a new generation.
async fn confirm_stored_owner(owner: &str) -> bool {
    let generation = owner_generation();
    let stored_owner = store::load(OWNER_KEY).await;
    // Another call claimed the generation, or something bumped it, while the
    // store answered: that call decides.
    if generation != owner_generation()
        || generation_owner().is_some()
        || stored_owner.as_deref() != Some(owner)
    {
        return false;
    }
    let change = OwnerChange::start(generation, owner);
    set_store_owned(Some(true));
    OWNER_SET.store(true, Ordering::Relaxed);
    change.finish();
    store::prune(generation).await;
    true
}

fn mark_stale(matches: impl Fn(&CacheKey) -> bool) {
    if !ENABLED {
        return;
    }
    for (key, entry) in memory().iter_mut() {
        if matches(key) {
            entry.fetched_at = STALE;
        }
    }
    *EPOCH.write() += 1;
}

/// Refetches every cached call of `server_fn`, whatever its arguments.
///
/// Call it on the client after a mutation succeeds, once for each read the
/// mutation changes. Mounted screens refetch and keep showing their old
/// value until the new one arrives; unmounted ones refetch when they next
/// open.
///
/// ```ignore
/// save_rating(media_id.clone(), score).await?;
/// g3_cache::invalidate_cached(get_my_rating);
/// g3_cache::invalidate_cached(get_my_ratings);
/// g3_cache::invalidate_cached(get_profile_stats);
/// ```
///
/// Only the mutation knows which reads it affects, so this cannot be
/// automatic. Forgetting a read leaves it stale until the next screen open
/// or focus. When unsure, [`invalidate_all_cached`] is always correct, only
/// slower.
///
/// This does not reach the server's caches or Cloudflare. Reads cached
/// there (see [`cache_shared`](crate::cache_shared)) are refetched through them, and
/// may come back just as old.
pub fn invalidate_cached<F, Args>(server_fn: F)
where
    F: CacheableFn<Args>,
{
    let _ = server_fn;
    let name = crate::key::fn_name::<F>();
    mark_stale(|key| key.name() == name);
}

/// Refetches one cached call: `server_fn` with exactly these `args`.
///
/// ```ignore
/// g3_cache::invalidate_cached_call(get_list_items, (list_id.clone(),));
/// ```
pub fn invalidate_cached_call<F, Args>(server_fn: F, args: Args)
where
    F: CacheableFn<Args>,
    Args: Serialize,
{
    let target = CacheKey::of(&server_fn, &args);
    mark_stale(|key| *key == target);
}

/// Refetches the read cached under exactly `key`.
pub fn invalidate_cached_key(key: &CacheKey) {
    mark_stale(|candidate| candidate == key);
}

/// Refetches every read cached under a [`CacheKey`] named `name`, whatever
/// its arguments.
pub fn invalidate_cached_name(name: &str) {
    mark_stale(|key| key.name() == name);
}

/// Refetches every cached read. Always correct after a mutation, but every
/// mounted screen refetches everything it shows; prefer [`invalidate_cached`] for
/// the reads the mutation changes.
pub fn invalidate_all_cached() {
    mark_stale(|_| true);
}

/// Edits the cached answer of one call, `server_fn` with exactly these
/// `args`, in place, so a change shows at once rather than after the
/// mutation's round trip. Returns whether there was an answer to edit.
///
/// ```ignore
/// g3_cache::update_cached(get_playlist, (id.clone(),), |playlist| {
///     playlist.videos.retain(|video| video.id != removed);
/// });
/// remove_from_playlist(id.clone(), removed).await?;
/// g3_cache::invalidate_cached_call(get_playlist, (id,));
/// ```
///
/// Mounted screens show the edit without refetching. It is memory only: the
/// persistent store keeps the server's last answer, so **follow the
/// mutation with an invalidation**, whether it succeeded or not. The
/// refetch replaces the guess with what the server holds, which also undoes
/// it if the mutation failed.
pub fn update_cached<F, Args>(server_fn: F, args: Args, update: impl FnOnce(&mut F::Output)) -> bool
where
    F: CacheableFn<Args>,
    Args: Serialize,
    F::Output: Clone + Send + Sync + 'static,
{
    update_cached_key(&CacheKey::of(&server_fn, &args), update)
}

/// [`update_cached`] for every cached call of `server_fn`, whatever its
/// arguments: a video marked watched in every cached page of a feed, say.
/// Returns how many answers were edited.
pub fn update_all_cached<F, Args>(server_fn: F, mut update: impl FnMut(&mut F::Output)) -> usize
where
    F: CacheableFn<Args>,
    F::Output: Clone + Send + Sync + 'static,
{
    let _ = server_fn;
    let name = crate::key::fn_name::<F>();
    edit_entries(|key| key.name() == name, &mut update)
}

/// [`update_cached`] for a read cached under a [`CacheKey`] you named.
pub fn update_cached_key<T: Clone + Send + Sync + 'static>(
    key: &CacheKey,
    update: impl FnOnce(&mut T),
) -> bool {
    let mut update = Some(update);
    edit_entries(|candidate| candidate == key, &mut |value: &mut T| {
        if let Some(update) = update.take() {
            update(value);
        }
    }) > 0
}

fn edit_entries<T: Clone + Send + Sync + 'static>(
    matches: impl Fn(&CacheKey) -> bool,
    update: &mut dyn FnMut(&mut T),
) -> usize {
    if !ENABLED {
        return 0;
    }
    let edited = {
        let mut memory = memory();
        let mut edited = 0;
        for (key, entry) in memory.iter_mut() {
            if !matches(key) {
                continue;
            }
            let Some(current) = entry.value.downcast_ref::<T>() else {
                continue;
            };
            // Copied rather than edited through the `Arc`: a screen still
            // holding the previous value must see a change arrive, not have
            // its value altered underneath it.
            let mut value = current.clone();
            update(&mut value);
            entry.bytes = (entry.measure)(&value);
            entry.accessed = next_access();
            entry.value = Arc::new(value);
            edited += 1;
        }
        trim_memory(&mut memory, config());
        edited
    };
    if edited > 0 {
        // Mounted reads recheck their entry. It keeps its `fetched_at`, so a
        // fresh one shows the edit without refetching and a stale one still
        // refetches.
        *EPOCH.write() += 1;
    }
    edited
}

#[cfg(all(test, not(feature = "server")))]
mod tests {
    use super::*;
    use dioxus::prelude::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FETCHES: AtomicUsize = AtomicUsize::new(0);

    /// The cache is one per process, and the test harness runs tests on
    /// parallel threads, so the tests that use it take turns.
    fn serial() -> MutexGuard<'static, ()> {
        static SERIAL: Mutex<()> = Mutex::new(());
        SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs `test` on a runtime of its own while holding [`serial`].
    fn run_serial(test: impl std::future::Future<Output = ()>) {
        let _serial = serial();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime")
            .block_on(test);
    }

    #[test]
    fn capacity_evicts_the_least_recently_read_payload() {
        let _serial = serial();
        memory().clear();
        for name in ["old", "recent", "new"] {
            remember(&CacheKey::new(name), vec![1_u8; 8], 100);
        }
        remembered::<Vec<u8>>(&CacheKey::new("old")).unwrap();
        trim_memory(&mut memory(), &CacheConfig::new("test").max_entries(2));
        assert!(remembered::<Vec<u8>>(&CacheKey::new("recent")).is_none());
        assert!(remembered::<Vec<u8>>(&CacheKey::new("old")).is_some());
        trim_memory(&mut memory(), &CacheConfig::new("test").max_bytes(1));
        assert!(memory().is_empty());
    }

    /// Android runs Dioxus event handlers on WebView worker threads, not the
    /// thread that renders. A handler's `peek` and `update_cached` must
    /// see the entries the screens read, under the same owner.
    #[test]
    fn another_thread_sees_the_same_cache() {
        let _serial = serial();
        let key = CacheKey::new("across-threads");
        remember(&key, vec![7_u8], 100);
        let generation = owner_generation();
        let seen = std::thread::spawn(move || {
            let seen = (owner_generation(), remembered::<Vec<u8>>(&key));
            remember(&key, vec![7_u8, 8], 200);
            seen
        })
        .join()
        .unwrap();
        assert_eq!(seen, (generation, Some((vec![7], 100))));
        assert_eq!(
            remembered::<Vec<u8>>(&CacheKey::new("across-threads")),
            Some((vec![7, 8], 200))
        );
    }

    #[test]
    fn an_owner_switch_hides_a_mounted_answer_before_refetch() {
        run_serial(an_owner_switch());
    }

    async fn an_owner_switch() {
        let first_generation = owner_generation();
        remember(&CacheKey::new("owner-switch"), first_generation, STALE);
        let mut dom = VirtualDom::new(|| {
            let cached = use_cached_key(CacheKey::new("owner-switch"), || {
                let generation = owner_generation();
                async move { Ok(generation) }
            });
            use_context_provider(|| cached);
            let _ = cached.read();
            rsx! {}
        });
        dom.rebuild_in_place();
        settle(&mut dom).await;
        let cached = dom.in_scope(ScopeId::APP, consume_context::<Cached<u64>>);
        assert_eq!(
            dom.in_runtime(|| cached.peek().as_ref().unwrap().as_ref().unwrap().to_owned()),
            first_generation
        );
        dom.in_scope(ScopeId::APP, || {
            spawn(async move {
                // Checked before this task yields: a persistent store (the
                // `desktop` feature) answers from another thread, and while
                // the switch waits for it the resource reruns.
                let mut switch = std::pin::pin!(set_cache_owner(Some("another-account".into())));
                let switched = std::future::poll_fn(|context| {
                    std::task::Poll::Ready(switch.as_mut().poll(context).is_ready())
                })
                .await;
                // The resource has not rerun yet. Its old signal must be hidden.
                assert!(cached.peek().is_none());
                if !switched {
                    switch.await;
                }
            })
        });
        settle(&mut dom).await;
        let answer =
            dom.in_runtime(|| cached.peek().as_ref().unwrap().as_ref().unwrap().to_owned());
        assert_eq!(answer, first_generation + 1);
    }

    #[test]
    fn the_same_owner_again_keeps_the_cache() {
        run_serial(the_same_owner_again());
    }

    /// A session check that reruns says the same owner again. That must not
    /// empty memory, or every mounted screen flashes empty until it refetches.
    async fn the_same_owner_again() {
        let mut dom = VirtualDom::new(|| rsx! {});
        dom.rebuild_in_place();
        let owner = |id: &'static str| {
            move || {
                spawn(async move { set_cache_owner(Some(id.into())).await });
            }
        };
        dom.in_scope(ScopeId::APP, owner("same-owner"));
        settle(&mut dom).await;
        let generation = owner_generation();
        let key = CacheKey::new("same-owner-answer");
        remember(&key, vec![5_u8], 100);
        dom.in_scope(ScopeId::APP, owner("same-owner"));
        settle(&mut dom).await;
        assert_eq!(owner_generation(), generation);
        assert_eq!(remembered::<Vec<u8>>(&key), Some((vec![5], 100)));
        // Another owner still empties it.
        dom.in_scope(ScopeId::APP, owner("other-owner"));
        settle(&mut dom).await;
        assert_ne!(owner_generation(), generation);
        assert!(remembered::<Vec<u8>>(&key).is_none());
    }

    #[test]
    fn a_memo_over_a_read_recovers_after_an_owner_switch() {
        run_serial(a_memo_after_an_owner_switch());
    }

    /// A memo that runs in the gap after the owner changes reads the hidden
    /// `None`. It must rerun once the hook has the new owner's answer: a
    /// Tawny feed page kept an empty grid over a full page until a refresh.
    async fn a_memo_after_an_owner_switch() {
        let mut dom = VirtualDom::new(|| {
            let cached = use_cached_key(CacheKey::new("owner-switch-memo"), || {
                let generation = owner_generation();
                async move { Ok(generation) }
            });
            let shown = use_memo(move || match &*cached.read() {
                Some(Ok(generation)) => Some(*generation),
                _ => None,
            });
            use_context_provider(|| shown);
            rsx! {}
        });
        dom.rebuild_in_place();
        settle(&mut dom).await;
        let shown = dom.in_scope(ScopeId::APP, consume_context::<Memo<Option<u64>>>);
        assert!(dom.in_runtime(|| shown()).is_some());
        dom.in_scope(ScopeId::APP, || {
            spawn(async move {
                set_cache_owner(Some("memo-account".into())).await;
            })
        });
        settle(&mut dom).await;
        assert_eq!(dom.in_runtime(|| shown()), Some(owner_generation()));
    }

    fn key() -> CacheKey {
        CacheKey::new("numbers")
    }

    #[derive(Props, Clone, PartialEq)]
    struct Shown {
        shown: Signal<Option<Vec<u32>>>,
        pending: Signal<bool>,
    }

    #[component]
    fn Reader(props: Shown) -> Element {
        let Shown {
            mut shown,
            mut pending,
        } = props;
        let numbers = use_cached_key(key(), || async {
            FETCHES.fetch_add(1, Ordering::SeqCst);
            Ok(vec![1, 2, 3])
        });
        let value = numbers
            .read()
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .cloned();
        if *shown.peek() != value {
            shown.set(value);
        }
        if *pending.peek() != numbers.pending() {
            pending.set(numbers.pending());
        }
        rsx! {}
    }

    async fn settle(dom: &mut VirtualDom) {
        for _ in 0..20 {
            tokio::select! {
                () = dom.wait_for_work() => { dom.render_immediate(&mut dioxus::core::NoOpMutations); }
                () = tokio::time::sleep(std::time::Duration::from_millis(20)) => return,
            }
        }
    }

    #[test]
    fn an_update_shows_at_once_and_an_invalidation_reconciles_it() {
        run_serial(update_then_invalidate());
    }

    /// One test, in order: the steps share the cache.
    async fn update_then_invalidate() {
        let mut dom = VirtualDom::new(|| {
            let shown = use_signal(|| None);
            let pending = use_signal(|| false);
            use_context_provider(|| (shown, pending));
            rsx! { Reader { shown, pending } }
        });
        dom.rebuild_in_place();
        settle(&mut dom).await;
        let (shown, pending) = dom.in_scope(ScopeId::APP, || {
            consume_context::<(Signal<Option<Vec<u32>>>, Signal<bool>)>()
        });
        assert_eq!(dom.in_runtime(|| shown()), Some(vec![1, 2, 3]));
        assert_eq!(FETCHES.load(Ordering::SeqCst), 1);
        assert!(!dom.in_runtime(|| pending()));

        let edited =
            dom.in_runtime(|| update_cached_key(&key(), |numbers: &mut Vec<u32>| numbers.push(4)));
        assert!(edited);
        settle(&mut dom).await;
        assert_eq!(dom.in_runtime(|| shown()), Some(vec![1, 2, 3, 4]));
        assert_eq!(
            FETCHES.load(Ordering::SeqCst),
            1,
            "an update must not refetch"
        );

        // A key nothing has cached: nothing to edit, and no wasted rerun.
        assert!(
            !dom.in_runtime(|| update_cached_key(&CacheKey::new("absent"), |_: &mut Vec<u32>| {}))
        );

        dom.in_runtime(|| invalidate_cached_key(&key()));
        settle(&mut dom).await;
        assert_eq!(
            dom.in_runtime(|| shown()),
            Some(vec![1, 2, 3]),
            "the refetch replaces the guess"
        );
        assert_eq!(FETCHES.load(Ordering::SeqCst), 2);
        assert!(!dom.in_runtime(|| pending()));
    }
}
