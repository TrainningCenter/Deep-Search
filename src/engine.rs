
use crate::content::extract_text;
use crate::database::{Database, SearchExpression, SearchResult, SearchSortDirection, SearchSortField};
use crate::indexer::scan_paths_batched;
use crate::media::{extract_image_metadata, extract_media_metadata, is_supported_image_extension};
use rusqlite::Result;
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc, Mutex, RwLock};
use rayon::{ThreadPool, ThreadPoolBuilder};
use std::time::Duration;


#[derive(Debug, Default)]
pub struct IndexingReport {
    pub files_discovered: u64,
    pub directories_scanned: u64,
    pub errors: u64,
    pub files_saved: u64,
    pub files_unchanged: u64,
    pub files_removed: u64,
}

const MAX_INDEXING_THREADS: usize = 256;

/// One replaceable Rayon pool shared by the service, every client connection,
/// and the filesystem watcher. In-flight work safely finishes on the old pool.
pub struct IndexingPool {
    pool: RwLock<Arc<ThreadPool>>,
    configured_threads: AtomicUsize,
    update_lock: Mutex<()>,
}

impl IndexingPool {
    fn build(threads: usize) -> std::result::Result<Arc<ThreadPool>, String> {
        if threads > MAX_INDEXING_THREADS {
            return Err(format!("Indexing threads must be between 0 and {MAX_INDEXING_THREADS}"));
        }
        let mut builder = ThreadPoolBuilder::new();
        if threads > 0 {
            builder = builder.num_threads(threads);
        }
        builder.build().map(Arc::new).map_err(|error| error.to_string())
    }

    pub fn new(threads: usize) -> std::result::Result<Self, String> {
        Ok(Self {
            pool: RwLock::new(Self::build(threads)?),
            configured_threads: AtomicUsize::new(threads),
            update_lock: Mutex::new(()),
        })
    }

    fn replace(&self, pool: Arc<ThreadPool>, threads: usize) {
        let mut current = self.pool.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        *current = pool;
        self.configured_threads.store(threads, Ordering::Release);
    }

    fn install<OP, R>(&self, operation: OP) -> R
    where
        OP: FnOnce() -> R + Send,
        R: Send,
    {
        let pool = self.pool.read()
            .unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        pool.install(operation)
    }

    pub fn configured_threads(&self) -> usize {
        self.configured_threads.load(Ordering::Acquire)
    }

    pub fn worker_count(&self) -> usize {
        self.pool.read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .current_num_threads()
    }
}

/// Shared activity counter used to give foreground searches priority over
/// background file extraction across every service connection.
pub struct SearchPriority {
    active_searches: AtomicUsize,
}

struct SearchPriorityGuard<'a> {
    priority: &'a SearchPriority,
}

impl SearchPriority {
    pub fn new() -> Self {
        Self { active_searches: AtomicUsize::new(0) }
    }

    fn enter(&self) -> SearchPriorityGuard<'_> {
        self.active_searches.fetch_add(1, Ordering::AcqRel);
        SearchPriorityGuard { priority: self }
    }

    fn is_active(&self) -> bool {
        self.active_searches.load(Ordering::Acquire) > 0
    }
}

impl Default for SearchPriority {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SearchPriorityGuard<'_> {
    fn drop(&mut self) {
        self.priority.active_searches.fetch_sub(1, Ordering::AcqRel);
    }
}

fn wait_for_search_priority(priority: &SearchPriority) {
    while priority.is_active() {
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub struct SearchEngine {
    database: Database,
    database_path: PathBuf,
    indexing_paused: Arc<AtomicBool>,
    indexing_pool: Arc<IndexingPool>,
    search_priority: Arc<SearchPriority>,
}

impl SearchEngine {
    pub fn open<P: AsRef<Path>>(database_path: P) -> Result<Self> {
        let requested_path = database_path.as_ref().to_path_buf();
        let database = Database::open(&requested_path)?;
        let threads = database.indexing_threads()?;
        let indexing_pool = Arc::new(IndexingPool::new(threads)
            .map_err(rusqlite::Error::InvalidParameterName)?);
        let database_path = std::fs::canonicalize(&requested_path).unwrap_or(requested_path);
        Ok(Self {
            database, database_path,
            indexing_paused: Arc::new(AtomicBool::new(false)),
            indexing_pool,
            search_priority: Arc::new(SearchPriority::new()),
        })
    }

    /// Backwards-compatible constructor that shares pause and worker-pool
    /// state while keeping search priority local to this engine.
    pub fn connect_existing_with_shared_state<P: AsRef<Path>>(
        database_path: P,
        indexing_paused: Arc<AtomicBool>,
        indexing_pool: Arc<IndexingPool>,
    ) -> Result<Self> {
        Self::connect_existing_with_shared_state_and_priority(
            database_path, indexing_paused, indexing_pool,
            Arc::new(SearchPriority::new()),
        )
    }

    /// Connect to an initialized database and share indexing, pause, and
    /// foreground-search priority state with the other service workers.
    pub fn connect_existing_with_shared_state_and_priority<P: AsRef<Path>>(
        database_path: P,
        indexing_paused: Arc<AtomicBool>,
        indexing_pool: Arc<IndexingPool>,
        search_priority: Arc<SearchPriority>,
    ) -> Result<Self> {
        let requested_path = database_path.as_ref().to_path_buf();
        let database = Database::connect_existing(&requested_path)?;
        let database_path = std::fs::canonicalize(&requested_path).unwrap_or(requested_path);
        Ok(Self {
            database, database_path, indexing_paused, indexing_pool, search_priority,
        })
    }

    /// Compatibility constructor for independent engine users and tests.
    pub fn connect_existing_with_indexing_state<P: AsRef<Path>>(
        database_path: P,
        indexing_paused: Arc<AtomicBool>,
    ) -> Result<Self> {
        let requested_path = database_path.as_ref().to_path_buf();
        let database = Database::connect_existing(&requested_path)?;
        let threads = database.indexing_threads()?;
        let indexing_pool = Arc::new(IndexingPool::new(threads)
            .map_err(rusqlite::Error::InvalidParameterName)?);
        let database_path = std::fs::canonicalize(&requested_path).unwrap_or(requested_path);
        Ok(Self {
            database, database_path, indexing_paused, indexing_pool,
            search_priority: Arc::new(SearchPriority::new()),
        })
    }

    /// Connect to an initialized database without sharing pause state.
    pub fn connect_existing<P: AsRef<Path>>(database_path: P) -> Result<Self> {
        Self::connect_existing_with_indexing_state(
            database_path,
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub fn set_indexing_paused(&self, paused: bool) {
        self.indexing_paused.store(paused, Ordering::Release);
    }

    pub fn is_indexing_paused(&self) -> bool {
        self.indexing_paused.load(Ordering::Acquire)
    }

    pub fn index_roots(&self) -> Result<Vec<PathBuf>> {
        self.database.index_roots()
    }

    pub fn index_roots_with_state(&self) -> Result<Vec<(PathBuf, bool)>> {
        self.database.index_roots_with_state()
    }

    pub fn set_index_root_enabled(&self, path: &Path, enabled: bool) -> Result<bool> {
        self.database.set_index_root_enabled(path, enabled)
    }

    pub fn stop_on_logout(&self) -> Result<bool> {
        self.database.stop_on_logout()
    }

    pub fn set_stop_on_logout(&self, enabled: bool) -> Result<()> {
        self.database.set_stop_on_logout(enabled)
    }

    pub fn indexing_pool(&self) -> Arc<IndexingPool> {
        Arc::clone(&self.indexing_pool)
    }

    pub fn search_priority(&self) -> Arc<SearchPriority> {
        Arc::clone(&self.search_priority)
    }

    pub fn indexing_threads(&self) -> Result<usize> {
        self.database.indexing_threads()
    }

    pub fn available_parallelism() -> usize {
        std::thread::available_parallelism().map(|value| value.get()).unwrap_or(1)
    }

    pub fn set_indexing_threads(&self, threads: usize) -> Result<()> {
        // Serialize concurrent setting requests so the persisted value and the
        // active pool can never be left representing different limits.
        let _update_guard = self.indexing_pool.update_lock.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if threads > MAX_INDEXING_THREADS {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "Indexing threads must be between 0 and {MAX_INDEXING_THREADS}"
            )));
        }
        let replacement = IndexingPool::build(threads)
            .map_err(rusqlite::Error::InvalidParameterName)?;
        self.database.set_indexing_threads(threads)?;
        self.indexing_pool.replace(replacement, threads);
        Ok(())
    }

    pub fn index_paths<P: AsRef<Path>>(
        &self,
        paths: &[P],
    ) -> IndexingReport {
        self.index_paths_internal(paths, true)
    }

    fn index_paths_internal<P: AsRef<Path>>(
        &self,
        paths: &[P],
        persist_roots: bool,
    ) -> IndexingReport {
        const INDEX_BATCH_SIZE: usize = 128;
        if persist_roots && self.database.add_index_roots(paths).is_err() {
            return IndexingReport { errors: 1, ..IndexingReport::default() };
        }
        let scan_id = match self.database.begin_scan() {
            Ok(id) => id,
            Err(_) => {
                return IndexingReport {
                    errors: 1,
                    ..IndexingReport::default()
                };
            }
        };

        let mut report = IndexingReport::default();
        let mut indexing_failed = false;
        let mut internal_files_skipped = 0_u64;

        let scan = scan_paths_batched(paths, INDEX_BATCH_SIZE, |batch| {
            // Pause at batch boundaries so file traversal and metadata extraction
            // stop promptly without abandoning the active database transaction.
            while self.indexing_paused.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(100));
            }
            // Foreground searches get the next safe batch boundary before
            // traversal and indexing-side SQLite reads continue.
            wait_for_search_priority(&self.search_priority);
            let filtered_batch = batch.iter().filter(|file| {
                if is_database_sidecar(&file.path, &self.database_path) {
                    internal_files_skipped += 1;
                    false
                } else {
                    true
                }
            }).cloned().collect::<Vec<_>>();
            if filtered_batch.is_empty() {
                return true;
            }
            if self.database.mark_scan_seen(scan_id, &filtered_batch).is_err() {
                indexing_failed = true;
                return false;
            }

            // SQLite stays on the indexing thread, while independent file reads
            // and document extraction run concurrently across available CPU cores.
            let mut changed_files = Vec::with_capacity(filtered_batch.len());
            for file in &filtered_batch {
                match self.database.is_file_unchanged(file) {
                    Ok(true) => {
                        report.files_unchanged += 1;
                    }
                    Ok(false) => changed_files.push(file.clone()),
                    Err(_) => {
                        report.errors += 1;
                        indexing_failed = true;
                    }
                }
            }

            // A database read failure makes the current scan unreliable. Abort
            // before doing more extraction or issuing writes for this batch.
            if indexing_failed {
                return false;
            }

            let search_priority = Arc::clone(&self.search_priority);
            let extracted_batch: Vec<_> = self.indexing_pool.install(|| {
                changed_files.into_par_iter()
                    .map(|file| {
                        wait_for_search_priority(&search_priority);
                        let content = extract_text(&file.path, file.size_bytes);
                        let media = if is_supported_image_extension(file.extension.as_deref()) {
                            extract_image_metadata(&file.path, file.extension.as_deref())
                                .or_else(|| extract_media_metadata(&file.path, file.extension.as_deref()))
                        } else {
                            extract_media_metadata(&file.path, file.extension.as_deref())
                        };
                        (file, content, media)
                    })
                    .collect()
            });

            // Give a newly arrived foreground query a chance to run before
            // the next indexing write batch.
            wait_for_search_priority(&self.search_priority);
            if !extracted_batch.is_empty() {
                let saved = extracted_batch.len() as u64;
                let mut content_batch = Vec::with_capacity(extracted_batch.len());
                let mut media_batch = Vec::with_capacity(extracted_batch.len());
                for (file, content, media) in extracted_batch {
                    media_batch.push((file.path.clone(), media));
                    content_batch.push((file, content));
                }
                match self.database.replace_files_with_content_and_media_batch(
                    &content_batch, &media_batch,
                ) {
                    Ok(()) => report.files_saved += saved,
                    Err(_) => {
                        report.errors += saved.max(1);
                        indexing_failed = true;
                    }
                }
            }
            // Stop traversal immediately after any persistence failure. The scan
            // is discarded below, so unseen paths are never treated as removed.
            !indexing_failed
        });

        report.files_discovered = scan.files_discovered.saturating_sub(internal_files_skipped);
        report.directories_scanned = scan.directories_scanned;
        report.errors += scan.errors;

        if !indexing_failed && scan.errors == 0 && !scan.completed_roots.is_empty() {
            wait_for_search_priority(&self.search_priority);
            match self.database.finish_scan(scan_id, &scan.completed_roots) {
                Ok(removed) => report.files_removed = removed,
                Err(_) => {
                    report.errors += 1;
                    let _ = self.database.discard_scan(scan_id);
                }
            }
        } else {
            let _ = self.database.discard_scan(scan_id);
        }

        report
    }

    /// Refresh only paths reported by the filesystem watcher. Removed paths are
    /// deleted directly; existing files or directories are scanned incrementally.
    pub fn refresh_changed_paths(&self, paths: &[PathBuf]) -> IndexingReport {
        let mut total = IndexingReport::default();
        for path in paths {
            wait_for_search_priority(&self.search_priority);
            let report = if path.exists() {
                self.index_paths_internal(std::slice::from_ref(path), false)
            } else {
                match self.database.remove_path_tree(path) {
                    Ok(removed) => IndexingReport { files_removed: removed, ..IndexingReport::default() },
                    Err(_) => IndexingReport { errors: 1, ..IndexingReport::default() },
                }
            };
            total.files_discovered += report.files_discovered;
            total.directories_scanned += report.directories_scanned;
            total.errors += report.errors;
            total.files_saved += report.files_saved;
            total.files_unchanged += report.files_unchanged;
            total.files_removed += report.files_removed;
        }
        total
    }

    pub fn indexed_file_count(&self) -> Result<u64> {
        self.database.file_count()
    }

    pub fn search(&self, expression: &SearchExpression) -> Result<Vec<SearchResult>> {
        let _priority = self.search_priority.enter();
        self.database.search(expression)
    }

    /// Search a bounded result page. The database enforces a maximum page size
    /// of 1000 records.
    pub fn search_page(
        &self,
        expression: &SearchExpression,
        limit: u32,
        offset: u64,
    ) -> Result<Vec<SearchResult>> {
        let _priority = self.search_priority.enter();
        self.database.search_page(expression, limit, offset)
    }

    pub fn search_page_sorted(
        &self,
        expression: &SearchExpression,
        limit: u32,
        offset: u64,
        sort_field: SearchSortField,
        sort_direction: SearchSortDirection,
    ) -> Result<Vec<SearchResult>> {
        let _priority = self.search_priority.enter();
        self.database.search_page_sorted(
            expression, limit, offset, sort_field, sort_direction,
        )
    }

    pub fn search_page_sorted_snapshot(
        &self,
        expression: &SearchExpression,
        limit: u32,
        offset: u64,
        sort_field: SearchSortField,
        sort_direction: SearchSortDirection,
    ) -> Result<(u64, Vec<SearchResult>, u64)> {
        let _priority = self.search_priority.enter();
        self.database.search_page_sorted_snapshot(
            expression, limit, offset, sort_field, sort_direction,
        )
    }

    pub fn count_search_results(&self, expression: &SearchExpression) -> Result<u64> {
        let _priority = self.search_priority.enter();
        self.database.count_search_results(expression)
    }

    pub fn search_content(&self, term: &str) -> Result<Vec<SearchResult>> {
        let _priority = self.search_priority.enter();
        self.database.search_content(term)
    }

    pub fn search_by_name(&self, term: &str) -> Result<Vec<SearchResult>> {
        let _priority = self.search_priority.enter();
        self.database.search_by_name(term)
    }

    pub fn search_by_extension(
        &self,
        extension: &str,
    ) -> Result<Vec<SearchResult>> {
        let _priority = self.search_priority.enter();
        self.database.search_by_extension(extension)
    }

    pub fn search_by_size_range(
        &self,
        min_bytes: Option<u64>,
        max_bytes: Option<u64>,
    ) -> Result<Vec<SearchResult>> {
        let _priority = self.search_priority.enter();
        self.database.search_by_size_range(min_bytes, max_bytes)
    }
}

fn is_database_sidecar(candidate: &Path, database_path: &Path) -> bool {
    let database = database_path.to_string_lossy().into_owned();
    let candidates = [
        database_path.to_path_buf(),
        PathBuf::from(format!("{database}-wal")),
        PathBuf::from(format!("{database}-shm")),
        PathBuf::from(format!("{database}-journal")),
    ];
    candidates.iter().any(|path| {
        candidate == path
            || (std::fs::canonicalize(candidate).ok().is_some()
                && std::fs::canonicalize(candidate).ok() == std::fs::canonicalize(path).ok())
    })
}

#[cfg(test)]
mod content_indexing_tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_file(extension: &str, contents: &[u8]) -> std::path::PathBuf {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!(
            "deep-search-content-{}-{unique}.{extension}",
            std::process::id()
        ));
        fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn indexing_waits_at_batch_boundaries_while_paused() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::thread;
        use std::time::Duration;

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-pause-{}-{unique}", std::process::id()
        ));
        let root = base.join("files");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("paused.txt"), b"resume me").unwrap();

        let database_path = base.join("index.sqlite");
        drop(SearchEngine::open(&database_path).unwrap());
        let paused = Arc::new(AtomicBool::new(true));
        let engine = SearchEngine::connect_existing_with_indexing_state(
            &database_path, Arc::clone(&paused),
        ).unwrap();
        let worker = thread::spawn(move || engine.index_paths(&[root.as_path()]));

        thread::sleep(Duration::from_millis(250));
        assert!(!worker.is_finished(), "indexing must remain paused until resumed");
        paused.store(false, Ordering::Release);
        let report = worker.join().unwrap();
        assert_eq!(report.errors, 0);
        assert_eq!(report.files_saved, 1);

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn worker_pool_changes_are_shared_by_all_service_engines() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-shared-index-pool-{}-{unique}", std::process::id()
        ));
        fs::create_dir_all(&base).unwrap();
        let database_path = base.join("index.sqlite");
        drop(SearchEngine::open(&database_path).unwrap());

        let paused = Arc::new(AtomicBool::new(false));
        let first = SearchEngine::connect_existing_with_indexing_state(
            &database_path, Arc::clone(&paused),
        ).unwrap();
        let shared_pool = first.indexing_pool();
        let shared_search_priority = first.search_priority();
        let second = SearchEngine::connect_existing_with_shared_state_and_priority(
            &database_path, paused, Arc::clone(&shared_pool),
            Arc::clone(&shared_search_priority),
        ).unwrap();
        let search_guard = shared_search_priority.enter();
        assert!(second.search_priority.is_active());
        drop(search_guard);
        assert!(!second.search_priority.is_active());

        first.set_indexing_threads(2).unwrap();
        assert_eq!(second.indexing_threads().unwrap(), 2);
        assert_eq!(shared_pool.configured_threads(), 2);
        assert_eq!(second.indexing_pool().worker_count(), 2);

        first.set_indexing_threads(0).unwrap();
        assert_eq!(second.indexing_threads().unwrap(), 0);
        assert!(second.indexing_pool().worker_count() >= 1);

        drop(second);
        drop(first);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn concurrent_worker_limit_changes_keep_database_and_pool_in_sync() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-concurrent-index-pool-{}-{unique}", std::process::id()
        ));
        fs::create_dir_all(&base).unwrap();
        let database_path = base.join("index.sqlite");
        drop(SearchEngine::open(&database_path).unwrap());

        let paused = Arc::new(AtomicBool::new(false));
        let first = SearchEngine::connect_existing_with_indexing_state(
            &database_path, Arc::clone(&paused),
        ).unwrap();
        let second = SearchEngine::connect_existing_with_shared_state_and_priority(
            &database_path, paused, first.indexing_pool(), first.search_priority(),
        ).unwrap();
        let pool = first.indexing_pool();

        let first_update = std::thread::spawn(move || first.set_indexing_threads(2).unwrap());
        let second_update = std::thread::spawn(move || second.set_indexing_threads(3).unwrap());
        first_update.join().unwrap();
        second_update.join().unwrap();

        let persisted = Database::connect_existing(&database_path)
            .unwrap().indexing_threads().unwrap();
        assert!(persisted == 2 || persisted == 3);
        assert_eq!(pool.configured_threads(), persisted);
        assert_eq!(pool.worker_count(), persisted);

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn foreground_search_priority_pauses_background_extraction_until_queries_finish() {
        let priority = Arc::new(SearchPriority::new());
        let first = priority.enter();
        assert!(priority.is_active());

        let worker_priority = Arc::clone(&priority);
        let worker = std::thread::spawn(move || wait_for_search_priority(&worker_priority));
        std::thread::sleep(Duration::from_millis(30));
        assert!(!worker.is_finished(), "indexing must yield while a search is active");

        let second = priority.enter();
        drop(first);
        assert!(priority.is_active(), "a concurrent search must keep indexing paused");
        drop(second);
        worker.join().unwrap();
        assert!(!priority.is_active());
    }

    #[test]
    fn indexing_pool_uses_configured_worker_count_and_can_be_replaced() {
        let pool = IndexingPool::new(2).unwrap();
        assert_eq!(pool.configured_threads(), 2);
        assert_eq!(pool.worker_count(), 2);
        pool.replace(IndexingPool::build(1).unwrap(), 1);
        assert_eq!(pool.configured_threads(), 1);
        assert_eq!(pool.worker_count(), 1);
        let automatic = IndexingPool::new(0).unwrap();
        assert_eq!(automatic.configured_threads(), 0);
        assert!(automatic.worker_count() >= 1);
        assert!(IndexingPool::new(MAX_INDEXING_THREADS + 1).is_err());
    }

    #[test]
    fn reads_supported_utf8_text_files() {
        let path = temporary_file("txt", "searchable document text".as_bytes());
        let content = extract_text(&path, 24);
        assert_eq!(content.as_deref(), Some("searchable document text"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn removes_deleted_files_after_a_complete_rescan() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-reconcile-{}-{unique}",
            std::process::id()
        ));
        let scan_root = base.join("data");
        fs::create_dir_all(&scan_root).unwrap();
        let file_path = scan_root.join("temporary.txt");
        fs::write(&file_path, b"indexed once").unwrap();

        let engine = SearchEngine::open(base.join("index.sqlite")).unwrap();
        let first = engine.index_paths(&[scan_root.as_path()]);
        assert_eq!(first.errors, 0);
        assert_eq!(first.files_saved, 1);
        assert_eq!(engine.indexed_file_count().unwrap(), 1);

        fs::remove_file(&file_path).unwrap();
        let second = engine.index_paths(&[scan_root.as_path()]);
        assert_eq!(second.errors, 0);
        assert_eq!(second.files_removed, 1);
        assert_eq!(engine.indexed_file_count().unwrap(), 0);

        drop(engine);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn preserves_existing_records_when_a_root_becomes_unavailable() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-unavailable-root-{}-{unique}",
            std::process::id()
        ));
        let scan_root = base.join("data");
        fs::create_dir_all(&scan_root).unwrap();
        fs::write(scan_root.join("kept.txt"), b"still indexed").unwrap();

        let engine = SearchEngine::open(base.join("index.sqlite")).unwrap();
        let first = engine.index_paths(&[scan_root.as_path()]);
        assert_eq!(first.errors, 0);
        assert_eq!(engine.indexed_file_count().unwrap(), 1);

        fs::remove_dir_all(&scan_root).unwrap();
        let second = engine.index_paths(&[scan_root.as_path()]);
        assert!(second.errors > 0);
        assert_eq!(second.files_removed, 0);
        assert_eq!(engine.indexed_file_count().unwrap(), 1);

        drop(engine);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn skips_unsupported_binary_and_oversized_files() {
        let binary = temporary_file("txt", b"hello\0world");
        assert!(extract_text(&binary, 11).is_none());
        fs::remove_file(binary).unwrap();

        let unsupported = temporary_file("pdf", b"%PDF-1.7");
        assert!(extract_text(&unsupported, 8).is_none());
        fs::remove_file(unsupported).unwrap();

        let large = temporary_file("txt", b"small");
        assert!(extract_text(&large, 1024 * 1024 + 1).is_none());
        fs::remove_file(large).unwrap();
    }

    #[test]
    fn malformed_pdf_is_skipped_without_blocking_other_files_in_the_same_scan() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-malformed-pdf-{}-{unique}",
            std::process::id()
        ));
        let root = base.join("documents");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("broken.pdf"),
            b"%PDF-1.7\\n1 0 obj\\n<< /Type /Catalog >>\\nendobj\\n%%EOF\\n",
        ).unwrap();
        fs::write(
            root.join("healthy.txt"),
            b"healthy document remains searchable after malformed PDF",
        ).unwrap();

        let engine = SearchEngine::open(base.join("index.sqlite")).unwrap();
        let report = engine.index_paths(&[root.as_path()]);
        assert_eq!(report.errors, 0);
        assert_eq!(report.files_discovered, 2);
        assert_eq!(report.files_saved, 2);
        assert_eq!(engine.indexed_file_count().unwrap(), 2);
        assert_eq!(engine.search_content("healthy document").unwrap().len(), 1);

        drop(engine);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn persists_index_roots_and_never_indexes_its_own_database_files() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-self-index-{}-{unique}", std::process::id()
        ));
        let root = base.join("data");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("document.txt"), b"searchable").unwrap();

        let database_path = root.join("index.sqlite");
        let engine = SearchEngine::open(&database_path).unwrap();
        let report = engine.index_paths(&[root.as_path()]);

        assert_eq!(report.errors, 0);
        assert_eq!(report.files_discovered, 1);
        assert_eq!(report.files_saved, 1);
        assert_eq!(engine.index_roots().unwrap(), vec![root.clone()]);
        assert!(engine.search_by_name("index.sqlite").unwrap().is_empty());
        assert_eq!(engine.indexed_file_count().unwrap(), 1);

        drop(engine);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn opens_independent_connections_for_concurrent_service_clients() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-multi-client-{}-{unique}", std::process::id()
        ));
        let root = base.join("files");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("shared.txt"), b"concurrent readers").unwrap();
        let database_path = base.join("index.sqlite");

        let engine = SearchEngine::open(&database_path).unwrap();
        let indexed = engine.index_paths(&[root.as_path()]);
        assert_eq!(indexed.errors, 0);
        assert_eq!(indexed.files_saved, 1);
        drop(engine);

        let mut readers = Vec::new();
        for _ in 0..4 {
            let path = database_path.clone();
            readers.push(std::thread::spawn(move || {
                let client = SearchEngine::connect_existing(path).unwrap();
                assert_eq!(client.indexed_file_count().unwrap(), 1);
                assert_eq!(client.search_by_name("shared").unwrap().len(), 1);
            }));
        }
        for reader in readers { reader.join().unwrap(); }

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn large_index_reconciles_changes_and_survives_database_reopen() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-stress-recovery-{}-{unique}",
            std::process::id()
        ));
        let root = base.join("dataset");
        fs::create_dir_all(&root).unwrap();

        const INITIAL_FILES: usize = 5_000;
        for index in 0..INITIAL_FILES {
            fs::write(
                root.join(format!("document-{index:04}.txt")),
                format!("shared-stress-marker document number {index}"),
            ).unwrap();
        }

        let database_path = base.join("index.sqlite");
        let engine = SearchEngine::open(&database_path).unwrap();
        engine.set_indexing_threads(4).unwrap();

        let first = engine.index_paths(&[root.as_path()]);
        assert_eq!(first.errors, 0);
        assert_eq!(first.files_discovered, INITIAL_FILES as u64);
        assert_eq!(first.files_saved, INITIAL_FILES as u64);
        assert_eq!(engine.indexed_file_count().unwrap(), INITIAL_FILES as u64);
        assert_eq!(
            engine.search_content("shared-stress-marker").unwrap().len(),
            INITIAL_FILES
        );

        for index in 0..25 {
            fs::write(
                root.join(format!("document-{index:04}.txt")),
                format!("shared-stress-marker updated document number {index} with changed size"),
            ).unwrap();
        }
        for index in 25..40 {
            fs::remove_file(root.join(format!("document-{index:04}.txt"))).unwrap();
        }
        for index in 0..10 {
            fs::write(
                root.join(format!("added-{index:04}.txt")),
                format!("shared-stress-marker newly added document {index}"),
            ).unwrap();
        }

        let second = engine.index_paths(&[root.as_path()]);
        assert_eq!(second.errors, 0);
        assert_eq!(second.files_saved, 35);
        assert_eq!(second.files_removed, 15);
        assert_eq!(engine.indexed_file_count().unwrap(), 4_995);
        assert_eq!(
            engine.search_content("shared-stress-marker").unwrap().len(),
            4_995
        );

        drop(engine);
        let reopened = SearchEngine::connect_existing(&database_path).unwrap();
        assert_eq!(reopened.indexed_file_count().unwrap(), 4_995);
        assert_eq!(
            reopened.search_content("shared-stress-marker").unwrap().len(),
            4_995
        );
        drop(reopened);
        fs::remove_dir_all(base).unwrap();
    }

    fn refreshes_a_changed_file_and_removes_deleted_paths() {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!(
            "deep-search-watch-refresh-{}-{unique}", std::process::id()
        ));
        fs::create_dir_all(&base).unwrap();
        let file = base.join("watch-me.txt");
        fs::write(&file, b"first version").unwrap();

        let engine = SearchEngine::open(base.join("index.sqlite")).unwrap();
        let first = engine.index_paths(&[base.as_path()]);
        assert_eq!(first.files_saved, 1);

        fs::write(&file, b"second version with more bytes").unwrap();
        let changed = engine.refresh_changed_paths(std::slice::from_ref(&file));
        assert_eq!(changed.files_saved, 1);
        assert!(engine.search_content("second version").unwrap().len() == 1);

        fs::remove_file(&file).unwrap();
        let removed = engine.refresh_changed_paths(std::slice::from_ref(&file));
        assert_eq!(removed.files_removed, 1);
        assert!(engine.search_by_name("watch-me").unwrap().is_empty());

        drop(engine);
        fs::remove_dir_all(base).unwrap();
    }

}
