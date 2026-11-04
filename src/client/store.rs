//! Where cached reads outlive the app: a redb file on mobile and desktop, IndexedDB in
//! the browser, and nowhere on the server. Every backend stores the same
//! thing (a JSON string per key) and fails soft: a store that can't be read
//! or written is just a cache miss.

pub(crate) use backend::{clear, load, prune, save};

/// Oldest saved answers go first; malformed and expired entries are removed
/// even when the store is below its capacity. The owner marker is metadata.
#[cfg(any(
    test,
    all(
        not(feature = "server"),
        any(
            feature = "mobile",
            feature = "desktop",
            all(feature = "web", target_arch = "wasm32")
        )
    )
))]
fn eviction_keys(
    entries: Vec<(String, String)>,
    limits: &super::CacheConfig,
    now: i64,
) -> Vec<String> {
    let mut remove = Vec::new();
    let mut retained = Vec::new();
    let keep_for = i64::try_from(limits.keep_for.as_millis()).unwrap_or(i64::MAX);
    for (key, value) in entries {
        if key == super::OWNER_KEY {
            continue;
        }
        // Only the stamp. Building a `Value` of every stored answer to read one
        // number was most of the cost of a save.
        #[derive(serde::Deserialize)]
        struct Stamp {
            saved_at: i64,
        }
        let saved_at = serde_json::from_str::<Stamp>(&value)
            .ok()
            .map(|stamp| stamp.saved_at);
        match saved_at {
            Some(saved_at)
                if now.saturating_sub(saved_at) < keep_for && value.len() <= limits.max_bytes =>
            {
                retained.push((saved_at, key, value.len()))
            }
            _ => remove.push(key),
        }
    }
    retained.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let mut bytes = retained.iter().map(|entry| entry.2).sum::<usize>();
    let mut count = retained.len();
    for (_, key, size) in retained {
        if count <= limits.max_entries && bytes <= limits.max_bytes {
            break;
        }
        remove.push(key);
        count -= 1;
        bytes -= size;
    }
    remove
}

/// Nine tenths of `limit`, rounded up, so a small limit keeps its last entries.
#[cfg(any(
    test,
    all(
        not(feature = "server"),
        any(
            feature = "mobile",
            feature = "desktop",
            all(feature = "web", target_arch = "wasm32")
        )
    )
))]
fn nine_tenths(limit: usize) -> usize {
    limit - limit / 10
}

#[cfg(all(any(feature = "mobile", feature = "desktop"), not(feature = "server")))]
mod backend {
    use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
    use std::{path::PathBuf, sync::OnceLock};

    const ENTRIES: TableDefinition<&str, &str> = TableDefinition::new("entries");

    fn database() -> Option<&'static Database> {
        static DATABASE: OnceLock<Option<Database>> = OnceLock::new();
        DATABASE
            .get_or_init(|| {
                let dir = cache_dir()?;
                std::fs::create_dir_all(&dir).ok()?;
                let file = format!("{}.redb", super::super::config().name);
                Database::create(dir.join(file)).ok()
            })
            .as_ref()
    }

    /// The OS-managed cache directory, which the OS may clear under storage
    /// pressure. That suits a cache: nothing here is the only copy.
    #[cfg(target_os = "android")]
    fn cache_dir() -> Option<PathBuf> {
        use jni::objects::{JObject, JString};

        let context = ndk_context::android_context();
        // SAFETY: `ndk_context` hands out the process's live JavaVM and
        // Application context, which outlive this call. Dioxus stores the
        // Application rather than the Activity, so an Activity recreated on
        // rotation never leaves this pointer dangling; `getCacheDir` is a
        // `Context` method and answers the same on either.
        let vm = unsafe { jni::JavaVM::from_raw(context.vm().cast()) }.ok()?;
        let mut env = vm.attach_current_thread().ok()?;
        let application = unsafe { JObject::from_raw(context.context().cast()) };
        let dir = env
            .call_method(&application, "getCacheDir", "()Ljava/io/File;", &[])
            .ok()?
            .l()
            .ok()?;
        let path = env
            .call_method(&dir, "getAbsolutePath", "()Ljava/lang/String;", &[])
            .ok()?
            .l()
            .ok()?;
        let path: String = env.get_string(&JString::from(path)).ok()?.into();
        Some(PathBuf::from(path))
    }

    #[cfg(target_os = "ios")]
    fn cache_dir() -> Option<PathBuf> {
        Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Caches"))
    }

    /// Desktop apps keep it in the user's cache directory. Desktop runs of
    /// a mobile build (the simulator host, `dx serve`) use the temp directory.
    #[cfg(all(not(any(target_os = "android", target_os = "ios")), not(test)))]
    fn cache_dir() -> Option<PathBuf> {
        #[cfg(feature = "desktop")]
        if let Some(dir) = dirs::cache_dir() {
            return Some(dir.join("g3-cache"));
        }
        Some(std::env::temp_dir().join("g3-cache"))
    }

    /// Tests get a store of their own, emptied when first opened. A store
    /// shared with earlier runs (and with the other test processes nextest
    /// runs at once) answered with their owners and their saved answers, so
    /// an owner switch to an owner an earlier run had stored found nothing
    /// to clear and restored that run's answer.
    #[cfg(all(not(any(target_os = "android", target_os = "ios")), test))]
    fn cache_dir() -> Option<PathBuf> {
        let dir = std::env::temp_dir()
            .join("g3-cache-tests")
            .join(std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
        Some(dir)
    }

    pub(crate) async fn load(key: &str) -> Option<String> {
        let read = database()?.begin_read().ok()?;
        let table = read.open_table(ENTRIES).ok()?;
        let value = table.get(key).ok()??;
        Some(value.value().to_string())
    }

    type Job = Box<dyn FnOnce() + Send>;

    /// Runs `work` on the store's writer thread and waits for it there.
    ///
    /// Writes ran on whichever thread awaited them, which on Android is the
    /// one that renders the app and answers the WebView. A write transaction
    /// with its commit took long enough on a phone that a navigation waiting
    /// for that thread froze the screen for seconds. One thread keeps writes
    /// in the order they were asked for; the caller's task only waits.
    async fn on_writer(work: impl FnOnce() + Send + 'static) {
        static WRITER: OnceLock<Option<std::sync::mpsc::Sender<Job>>> = OnceLock::new();
        let writer = WRITER.get_or_init(|| {
            let (sender, jobs) = std::sync::mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("g3-cache-store".into())
                .spawn(move || {
                    for job in jobs {
                        job();
                    }
                })
                .ok()
                .map(|_| sender)
        });
        let (done, finished) = futures_channel::oneshot::channel();
        let job: Job = Box::new(move || {
            work();
            let _ = done.send(());
        });
        match writer {
            Some(writer) => {
                if let Err(refused) = writer.send(job) {
                    (refused.0)();
                }
            }
            // No thread to be had: slower here than nowhere.
            None => job(),
        }
        let _ = finished.await;
    }

    pub(crate) async fn save(key: &str, value: &str, generation: u64) {
        let (key, value) = (key.to_string(), value.to_string());
        on_writer(move || {
            // Checked where it runs: the owner can change while this waits.
            if generation != super::super::owner_generation() {
                return;
            }
            let Some(database) = database() else { return };
            let Ok(write) = database.begin_write() else {
                return;
            };
            if let Ok(mut table) = write.open_table(ENTRIES) {
                let _ = table.insert(key.as_str(), value.as_str());
                trim_if_full(&mut table);
            }
            let _ = write.commit();
        })
        .await;
    }

    /// Evicts only once the store is over its limits, which lengths alone can
    /// tell. Reading every stored answer on every save made a save cost as
    /// much as the whole store. Expired answers wait for [`prune`]; a read
    /// already ignores them.
    fn trim_if_full(table: &mut redb::Table<'_, &str, &str>) {
        let limits = super::super::config();
        let Ok(iter) = table.iter() else { return };
        let (count, bytes) = iter
            .filter_map(Result::ok)
            .fold((0_usize, 0_usize), |(count, bytes), (_, value)| {
                (count + 1, bytes + value.value().len())
            });
        if count > limits.max_entries || bytes > limits.max_bytes {
            // Down to nine tenths, so the next few saves do not each come
            // back here for one more entry. Rounded up: a limit under ten
            // would otherwise round down to zero and empty the store.
            let below = limits
                .clone()
                .max_entries(super::nine_tenths(limits.max_entries))
                .max_bytes(super::nine_tenths(limits.max_bytes));
            trim(table, &below);
        }
    }

    fn trim(table: &mut redb::Table<'_, &str, &str>, limits: &super::super::CacheConfig) {
        let Ok(iter) = table.iter() else { return };
        let entries = iter
            .filter_map(Result::ok)
            .map(|(key, value)| (key.value().to_string(), value.value().to_string()))
            .collect();
        for key in super::eviction_keys(entries, limits, super::super::now_ms()) {
            let _ = table.remove(key.as_str());
        }
    }

    pub(crate) async fn prune(generation: u64) {
        on_writer(move || {
            if generation != super::super::owner_generation() {
                return;
            }
            let Some(database) = database() else { return };
            let Ok(write) = database.begin_write() else {
                return;
            };
            if let Ok(mut table) = write.open_table(ENTRIES) {
                trim(&mut table, super::super::config());
            }
            let _ = write.commit();
        })
        .await;
    }

    pub(crate) async fn clear(generation: u64) {
        on_writer(move || {
            if generation != super::super::owner_generation() {
                return;
            }
            let Some(database) = database() else { return };
            let Ok(write) = database.begin_write() else {
                return;
            };
            let _ = write.delete_table(ENTRIES);
            let _ = write.commit();
        })
        .await;
    }
}

#[cfg(all(
    feature = "web",
    target_arch = "wasm32",
    not(feature = "mobile"),
    not(feature = "desktop"),
    not(feature = "server")
))]
mod backend {
    use futures_channel::oneshot;
    use rexie::{ObjectStore, Rexie, TransactionMode};
    use std::{
        collections::HashSet,
        future::Future,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use wasm_bindgen::JsValue;

    const ENTRIES: &str = "entries";

    /// Not yet measured this session.
    const UNMEASURED: usize = usize::MAX;

    /// Bytes stored, as of the last full scan plus every save since. A save
    /// that overwrites an answer counts it twice, so this can only be too
    /// high, which costs at worst an early scan that finds nothing to evict.
    /// Saves from another tab of the app are only seen by the next scan; the
    /// entry count, which IndexedDB keeps, always includes them.
    static STORED_BYTES: AtomicUsize = AtomicUsize::new(UNMEASURED);

    /// Runs `work` to completion on a task of its own, and waits for it.
    ///
    /// A cached read is a `use_resource`, and a rerun (an invalidation, a new
    /// key) drops its previous future wherever it was. Dropped mid-transaction,
    /// an IndexedDB request loses the handler the browser still calls when the
    /// request completes, which throws "closure invoked recursively or after
    /// being dropped". Detached, the transaction always finishes; the caller
    /// only stops waiting for it.
    async fn detached<T: 'static>(work: impl Future<Output = T> + 'static) -> Option<T> {
        let (answer, answered) = oneshot::channel();
        wasm_bindgen_futures::spawn_local(async move {
            let _ = answer.send(work.await);
        });
        answered.await.ok()
    }

    /// Opened per call: IndexedDB handles are cheap, and holding one in a
    /// static would need it to be `Sync`, which browser objects are not.
    async fn open() -> Option<Rexie> {
        Rexie::builder(&super::super::config().name)
            .version(1)
            .add_object_store(ObjectStore::new(ENTRIES))
            .build()
            .await
            .ok()
    }

    pub(crate) async fn load(key: &str) -> Option<String> {
        let key = key.to_string();
        detached(async move {
            let database = open().await?;
            let transaction = database
                .transaction(&[ENTRIES], TransactionMode::ReadOnly)
                .ok()?;
            let value = transaction
                .store(ENTRIES)
                .ok()?
                .get(JsValue::from_str(&key))
                .await
                .ok()?;
            // Finish the transaction before dropping it, for the same reason
            // as `detached`: its completion handler must outlive the request.
            let _ = transaction.done().await;
            value?.as_string()
        })
        .await
        .flatten()
    }

    pub(crate) async fn save(key: &str, value: &str, generation: u64) {
        let (key, value) = (key.to_string(), value.to_string());
        detached(async move {
            let Some(database) = open().await else { return };
            if generation != super::super::owner_generation() {
                return;
            }
            let Ok(transaction) = database.transaction(&[ENTRIES], TransactionMode::ReadWrite)
            else {
                return;
            };
            if let Ok(store) = transaction.store(ENTRIES)
                && store
                    .put(&JsValue::from_str(&value), Some(&JsValue::from_str(&key)))
                    .await
                    .is_ok()
            {
                trim_if_full(&store, value.len()).await;
            }
            let _ = transaction.done().await;
        })
        .await;
    }

    /// Evicts only once the store is over its limits, as the redb store
    /// does. Scanning and parsing every stored answer on each save ran on the
    /// browser's main thread and cost as much as the whole store. The count
    /// is IndexedDB's own; the bytes are tracked between scans (see
    /// [`STORED_BYTES`]), so the first save of a session measures them once.
    /// Expired answers wait for [`prune`]; a read already ignores them.
    async fn trim_if_full(store: &rexie::Store, added: usize) {
        let limits = super::super::config();
        let Ok(count) = store.count(None).await else {
            return;
        };
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        let bytes = match STORED_BYTES.load(Ordering::Relaxed) {
            UNMEASURED => UNMEASURED,
            bytes => bytes.saturating_add(added),
        };
        STORED_BYTES.store(bytes, Ordering::Relaxed);
        if count > limits.max_entries || bytes > limits.max_bytes {
            // Down to nine tenths, so the next few saves do not each come
            // back here for one more entry.
            let below = limits
                .clone()
                .max_entries(super::nine_tenths(limits.max_entries))
                .max_bytes(super::nine_tenths(limits.max_bytes));
            trim(store, &below).await;
        }
    }

    /// Evicts by `limits`, and records the bytes left behind.
    async fn trim(store: &rexie::Store, limits: &super::super::CacheConfig) {
        let Ok(entries) = store.scan(None, None, None, None).await else {
            return;
        };
        let entries: Vec<(String, String)> = entries
            .into_iter()
            .filter_map(|(key, value)| Some((key.as_string()?, value.as_string()?)))
            .collect();
        let sizes: Vec<(String, usize)> = entries
            .iter()
            .map(|(key, value)| (key.clone(), value.len()))
            .collect();
        let mut removed = HashSet::new();
        for key in super::eviction_keys(entries, limits, super::super::now_ms()) {
            if store.delete(JsValue::from_str(&key)).await.is_ok() {
                removed.insert(key);
            }
        }
        let kept = sizes
            .iter()
            .filter(|(key, _)| !removed.contains(key))
            .map(|(_, size)| size)
            .sum();
        STORED_BYTES.store(kept, Ordering::Relaxed);
    }

    pub(crate) async fn prune(generation: u64) {
        detached(async move {
            let Some(database) = open().await else { return };
            if generation != super::super::owner_generation() {
                return;
            }
            let Ok(transaction) = database.transaction(&[ENTRIES], TransactionMode::ReadWrite)
            else {
                return;
            };
            if let Ok(store) = transaction.store(ENTRIES) {
                trim(&store, super::super::config()).await;
            }
            let _ = transaction.done().await;
        })
        .await;
    }

    pub(crate) async fn clear(generation: u64) {
        detached(async move {
            let Some(database) = open().await else { return };
            if generation != super::super::owner_generation() {
                return;
            }
            let Ok(transaction) = database.transaction(&[ENTRIES], TransactionMode::ReadWrite)
            else {
                return;
            };
            if let Ok(store) = transaction.store(ENTRIES)
                && store.clear().await.is_ok()
            {
                STORED_BYTES.store(0, Ordering::Relaxed);
            }
            let _ = transaction.done().await;
        })
        .await;
    }
}

/// No persistent store: the server (which must not cache per-user data), a
/// native check of a web build, or a build with none of `web`, `mobile` or
/// `desktop`.
/// The in-memory cache still works; nothing survives a restart.
#[cfg(not(any(
    all(any(feature = "mobile", feature = "desktop"), not(feature = "server")),
    all(
        feature = "web",
        target_arch = "wasm32",
        not(feature = "mobile"),
        not(feature = "desktop"),
        not(feature = "server")
    )
)))]
mod backend {
    pub(crate) async fn load(_key: &str) -> Option<String> {
        None
    }

    pub(crate) async fn save(_key: &str, _value: &str, _generation: u64) {}

    pub(crate) async fn clear(_generation: u64) {}

    pub(crate) async fn prune(_generation: u64) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trimming_a_full_store_never_rounds_a_small_limit_down_to_zero() {
        assert_eq!(nine_tenths(256), 231);
        assert_eq!(nine_tenths(9), 9);
        assert_eq!(nine_tenths(1), 1);
        assert_eq!(nine_tenths(0), 0);
    }

    #[test]
    fn persistent_eviction_removes_expiry_then_oldest_and_keeps_the_owner() {
        let answer =
            |saved_at| serde_json::json!({"saved_at": saved_at, "value": [1, 2, 3]}).to_string();
        let limits = super::super::CacheConfig::new("test")
            .keep_for(std::time::Duration::from_millis(100))
            .max_entries(1);
        let entries = vec![
            (super::super::OWNER_KEY.into(), "account-a".into()),
            ("expired".into(), answer(10)),
            ("older".into(), answer(950)),
            ("newest".into(), answer(990)),
            ("invalid".into(), "broken".into()),
        ];
        let keys = eviction_keys(entries.clone(), &limits, 1000);
        assert_eq!(keys, ["expired", "invalid", "older"]);
        let keys = eviction_keys(entries, &limits.max_bytes(1), 1000);
        assert!(keys.contains(&"newest".to_string()));
        assert!(!keys.contains(&super::super::OWNER_KEY.to_string()));
    }
}
