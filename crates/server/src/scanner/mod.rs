//! Local directory scanning: walkdir full/incremental scan + notify watcher.
//! Incremental rule: mtime + index_version. A broken book is marked
//! `status=broken` and never blocks the rest of the queue.

use crate::db::{BookRow, Database};
use crate::parser;
use crate::search::{SearchIndex, INDEX_VERSION};
use anyhow::{Context, Result};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tracing::{error, info, warn};
use walkdir::WalkDir;

#[derive(Debug, Default)]
pub struct ScanReport {
    pub indexed: usize,
    pub broken: usize,
    pub unchanged: usize,
    pub removed: usize,
    /// Parallel width actually used for this scan.
    pub workers: usize,
}

enum ScanOutcome {
    Indexed,
    Broken,
}

enum ScanMsg {
    Parsed(PublishItem),
    Broken,
}

/// Books per tantivy commit in the scan indexer.
const INDEX_BATCH: usize = 64;
/// Bytes of chapter text per batch: flush early so a few huge txt files
/// cannot balloon batch memory (64 books × 10MB would be 640MB).
const INDEX_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// Stable book id: FNV-1a 64 of the canonical path (or URL for cached books).
/// The hash itself lives in `crate::cache` (shared with `url_hash`);
/// the algorithm must never change — book ids depend on it.
pub fn book_id_for_path(path: &Path) -> u64 {
    let s = path.to_string_lossy();
    crate::cache::fnv1a_64(&s)
}

pub fn book_id_for_url(url: &str) -> String {
    crate::cache::fnv1a_64(url).to_string()
}

fn mtime_secs(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_book_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("epub") | Some("txt")
    )
}

/// One parsed book, ready to be indexed + published.
struct PublishItem {
    id_num: u64,
    id: String,
    title: String,
    author: String,
    path_str: String,
    mtime: i64,
    size: i64,
    /// Total chapter text bytes (for the batch byte cap).
    bytes: usize,
    titles: Vec<(String, i64)>,
    chapter_tuples: Vec<(String, String)>,
    /// (bytes, mime) of the epub cover, if the epub declares one.
    cover: Option<(Vec<u8>, String)>,
}

/// Mark every book in a failed batch broken (the next scan re-picks them
/// up). Shared by the three failure exits of `publish_batch`.
async fn mark_batch_broken(db: &Database, batch: &[PublishItem]) {
    for item in batch {
        let _ = db.mark_book_status(&item.id, "broken").await;
    }
}

/// Index a batch with ONE commit, then publish each book's DB row.
/// "Index first, then DB row" holds per book; a batch index failure marks
/// every book in the batch broken (the next scan re-picks them up).
async fn publish_batch(
    db: &Database,
    search: &Arc<SearchIndex>,
    mut batch: Vec<PublishItem>,
    data_dir: &Path,
) -> Vec<ScanOutcome> {
    // Move (not clone) the chapter texts into the index call: a batch
    // of big books is hundreds of MB of text.
    let tuples: Vec<(u64, String, String, String, Vec<(String, String)>)> = batch
        .iter_mut()
        .map(|b| (b.id_num, b.title.clone(), b.author.clone(), "local".to_string(), std::mem::take(&mut b.chapter_tuples)))
        .collect();
    let search2 = search.clone();
    let indexed = tokio::task::spawn_blocking(move || search2.index_books(&tuples)).await;
    let counts = match indexed {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            error!(target: "scan", books = batch.len(), "batch index: {e}");
            mark_batch_broken(db, &batch).await;
            return batch.into_iter().map(|_| ScanOutcome::Broken).collect();
        }
        Err(e) => {
            error!(target: "scan", books = batch.len(), "batch index task failed: {e}");
            mark_batch_broken(db, &batch).await;
            return batch.into_iter().map(|_| ScanOutcome::Broken).collect();
        }
    };
    let now = chrono::Utc::now().timestamp();
    // Covers first: bytes go to data/covers/<id>, the row only stores the
    // MIME. A failed write clears the mime (the book still indexes); a
    // book whose cover was removed gets its stale file deleted.
    let cover_dir = data_dir.join("covers");
    let mut cover_mimes: Vec<String> = Vec::with_capacity(batch.len());
    for item in &batch {
        match &item.cover {
            Some((bytes, mime)) => {
                let f = cover_dir.join(&item.id);
                if std::fs::create_dir_all(&cover_dir).and_then(|_| std::fs::write(&f, bytes)).is_ok() {
                    cover_mimes.push(mime.clone());
                } else {
                    warn!(target: "scan", path = %item.path_str, "cover write failed");
                    cover_mimes.push(String::new());
                }
            }
            None => {
                let _ = std::fs::remove_file(cover_dir.join(&item.id));
                cover_mimes.push(String::new());
            }
        }
    }
    // One SQLite transaction for the whole batch (see upsert_books_batch:
    // per-book commits were the hidden bottleneck — 400 fsyncs per scan).
    let rows: Vec<BookRow> = batch
        .iter()
        .zip(counts.iter())
        .zip(cover_mimes.iter())
        .map(|((item, n), cover)| {
            BookRow::local(
                item.id.clone(),
                item.title.clone(),
                item.author.clone(),
                item.path_str.clone(),
                item.mtime,
                item.size,
                INDEX_VERSION,
                *n as i64,
                now,
                cover.clone(),
            )
        })
        .collect();
    let chaps: Vec<(String, Vec<(String, i64)>)> =
        batch.iter().map(|item| (item.id.clone(), item.titles.clone())).collect();
    if let Err(e) = db.upsert_books_batch(rows, chaps).await {
        error!(target: "scan", books = batch.len(), "batch upsert: {e}");
        mark_batch_broken(db, &batch).await;
        return batch.into_iter().map(|_| ScanOutcome::Broken).collect();
    }
    for (item, n) in batch.iter().zip(counts.iter()) {
        info!(target: "scan", path = %item.path_str, chapters = n, "indexed");
    }
    batch.into_iter().map(|_| ScanOutcome::Indexed).collect()
}

/// Parse ONE file (blocking CPU work). On parse failure the broken row is
/// written here; the caller only counts the outcome.
async fn parse_one_file(
    db: &Database,
    path: &Path,
    mtime: i64,
    size: i64,
    path_str: &str,
    known_id: Option<&str>,
) -> Option<PublishItem> {
    // A renamed book keeps its original id (progress/bookmarks hang
    // off it); only brand-new paths get the path-hash id.
    let id = known_id.map(|s| s.to_string()).unwrap_or_else(|| book_id_for_path(path).to_string());
    let id_num: u64 = id.parse().unwrap_or_else(|_| book_id_for_path(path));
    let path_clone = path.to_path_buf();
    let parsed = match tokio::task::spawn_blocking(move || parser::parse_book_file(&path_clone)).await {
        Ok(p) => p,
        Err(e) => {
            error!(target: "scan", path = %path_str, "parse task failed: {e}");
            return None;
        }
    };
    match parsed {
        Ok(parsed) => {
            let titles: Vec<(String, i64)> = parsed.chapters.iter().map(|c| (c.title.clone(), c.text.chars().count() as i64)).collect();
            let chapter_tuples: Vec<(String, String)> = parsed
                .chapters
                .iter()
                .map(|c| (c.title.clone(), parser::strip_img_markers(&c.text)))
                .collect();
            let bytes = chapter_tuples.iter().map(|(_, t)| t.len()).sum();
            Some(PublishItem {
                id_num,
                id,
                title: parsed.title,
                author: parsed.author,
                path_str: path_str.to_string(),
                mtime,
                size,
                bytes,
                titles,
                chapter_tuples,
                cover: parsed.cover,
            })
        }
        Err(e) => {
            warn!(target: "scan", path = %path_str, "broken book, skipping: {e}");
            // Known book: only flip status. Replacing the row with a
            // broken stub would wipe author/chapter_count/cover on a
            // transient read error (file mid-copy) until the next scan.
            if known_id.is_some() {
                let _ = db.mark_book_status(&id, "broken").await;
                return None;
            }
            let now = chrono::Utc::now().timestamp();
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "未知".into());
            let _ = db
                .upsert_book(&BookRow::broken(
                    id.clone(),
                    stem,
                    path_str.to_string(),
                    mtime,
                    size,
                    now,
                ))
                .await;
            None
        }
    }
}

/// Scan `dir` (recursive). Parses + indexes only files whose mtime changed
/// or that were never indexed.
///
/// `full_scan` must be true only when `dir` is the whole books dir: the
/// "file vanished -> mark broken" step compares the walked files against
/// every known book, so a partial scan (one file from the watcher, or a
/// subdirectory from POST /api/tasks/scan) would otherwise mark the whole
/// library broken. A partial scan only (re)indexes what it walks.
/// `workers` is the parallel parse width, from Config (`SHUKU_SCAN_WORKERS`).
pub async fn scan_once(db: &Database, search: &Arc<SearchIndex>, dir: &Path, data_dir: &Path, workers: usize, full_scan: bool) -> Result<ScanReport> {
    let mut report = ScanReport::default();
    if !dir.exists() {
        info!(target: "scan", dir = %dir.display(), "books dir does not exist, skipping");
        return Ok(report);
    }
    let known = db.all_book_paths().await?;
    let mut known_map: HashMap<String, (String, i64, i64, i64, String)> = HashMap::new();
    for (id, path, mtime, size, iv, status) in known {
        // Duplicate rows for one path: all_book_paths is newest-first,
        // keep the first (freshest) and ignore the stale rest.
        known_map.entry(path).or_insert((id, mtime, size, iv, status));
    }
    let mut found: Vec<PathBuf> = Vec::new();
    let mut walk_errors = 0usize;
    for entry in WalkDir::new(dir).follow_links(false) {
        match entry {
            Ok(entry) => {
                let p = entry.path().to_path_buf();
                if entry.file_type().is_file() && is_book_file(&p) {
                    found.push(p);
                }
            }
            Err(e) => {
                walk_errors += 1;
                warn!(target: "scan", "walk error: {e}");
            }
        }
    }
    let found_set: std::collections::HashSet<String> = found.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    // Vanished-marking only on a trustworthy walk: a subtree that
    // errored (permissions, mount hiccup) or an empty result against a
    // non-empty library means "couldn't see", not "deleted" — marking
    // then would break the whole library until the next scan.
    if full_scan && walk_errors == 0 && !(found.is_empty() && !known_map.is_empty()) {
        for (path, (id, _mtime, _size, _iv, _status)) in &known_map {
            if !found_set.contains(path) {
                // File vanished: mark broken (do not delete metadata silently).
                let _ = db.mark_book_status(id, "broken").await;
                report.removed += 1;
            }
        }
    }
    // Cheap stat pass first (sequential): only changed / new files need work.
    let mut todo: Vec<(PathBuf, i64, i64, String, Option<String>)> = Vec::new();
    for path in found {
        let mtime = mtime_secs(&path);
        let size = std::fs::metadata(&path).map(|m| m.len() as i64).unwrap_or(0);
        let path_str = path.to_string_lossy().into_owned();
        let needs_index = match known_map.get(&path_str) {
            // A book stuck at status=broken (e.g. marked by an old buggy
            // partial scan) is re-indexed even when its mtime is unchanged,
            // so a later full scan heals it instead of leaving it broken.
            // Size too: mtime is second-granular and cp -p / rsync -t
            // preserve it, so a same-mtime content swap would otherwise
            // never re-scan.
            Some((_, old_mtime, old_size, iv, status)) => {
                *old_mtime != mtime || *old_size != size || *iv < INDEX_VERSION || status == "broken"
            }
            None => true,
        };
        if !needs_index {
            report.unchanged += 1;
        } else {
            let known_id = known_map.get(&path_str).map(|(id, ..)| id.clone());
            todo.push((path, mtime, size, path_str, known_id));
        }
    }
    // Parallel pipeline: each file is parsed (spawn_blocking — txt decode +
    // chapter split is CPU-bound) then indexed + published by one task.
    // The semaphore bounds in-flight files; the tantivy writer mutex inside
    // index_book serializes commits, and DB writes go through
    // tokio-rusqlite's single background connection.
    let workers = workers.max(1);
    report.workers = workers;
    info!(target: "scan", total = todo.len(), workers, "parallel scan starting");
    // Producer/consumer: parse tasks run concurrently (bounded by the
    // semaphore); a single indexer task batches parsed books into one
    // tantivy commit per INDEX_BATCH books, so commit overhead does not
    // dominate a big scan. DB rows are still published only after the
    // batch containing them commits.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<ScanMsg>(workers * 2);
    let db_idx = db.clone();
    let search_idx = search.clone();
    let data_dir_idx = data_dir.to_path_buf();
    let indexer = tokio::spawn(async move {
        let mut rep = ScanReport::default();
        rep.workers = workers;
        let mut batch: Vec<PublishItem> = Vec::new();
        let mut batch_bytes = 0usize;
        while let Some(msg) = rx.recv().await {
            match msg {
                ScanMsg::Parsed(item) => {
                    batch_bytes += item.bytes;
                    batch.push(item);
                    if batch.len() >= INDEX_BATCH || batch_bytes >= INDEX_BATCH_BYTES {
                        batch_bytes = 0;
                        for o in publish_batch(&db_idx, &search_idx, std::mem::take(&mut batch), &data_dir_idx).await {
                            match o {
                                ScanOutcome::Indexed => rep.indexed += 1,
                                ScanOutcome::Broken => rep.broken += 1,
                            }
                        }
                    }
                }
                ScanMsg::Broken => rep.broken += 1,
            }
        }
        if !batch.is_empty() {
            for o in publish_batch(&db_idx, &search_idx, batch, &data_dir_idx).await {
                match o {
                    ScanOutcome::Indexed => rep.indexed += 1,
                    ScanOutcome::Broken => rep.broken += 1,
                }
            }
        }
        rep
    });
    let sem = Arc::new(tokio::sync::Semaphore::new(workers));
    let mut set: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    for (path, mtime, size, path_str, known_id) in todo {
        let permit = sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| anyhow::anyhow!("scan semaphore closed: {e}"))?;
        let db = db.clone();
        let tx = tx.clone();
        set.spawn(async move {
            let _permit = permit; // held until this file is parsed
            match parse_one_file(&db, &path, mtime, size, &path_str, known_id.as_deref()).await {
                Some(item) => {
                    let _ = tx.send(ScanMsg::Parsed(item)).await;
                }
                None => {
                    let _ = tx.send(ScanMsg::Broken).await;
                }
            }
        });
    }
    drop(tx);
    let mut join_errors = 0usize;
    while let Some(res) = set.join_next().await {
        if let Err(e) = res {
            error!(target: "scan", "parse task failed: {e}");
            join_errors += 1;
        }
    }
    let mut rep = indexer.await.map_err(|e| anyhow::anyhow!("indexer task failed: {e}"))?;
    rep.broken += join_errors;
    rep.unchanged = report.unchanged;
    rep.removed = report.removed;
    Ok(rep)
}

/// Re-index cached network books from their per-chapter text files
/// (used by rebuild-index; the directory scanner only covers local books).
/// Incremental by default: only books whose `index_version` is older than
/// the current `INDEX_VERSION` are re-indexed (e.g. after a schema change),
/// and each re-indexed book's version is bumped so the next rebuild skips
/// it. Pass `full=true` to re-index every cached book (e.g. after index
/// corruption). Returns how many books were re-indexed.
pub async fn reindex_cached_books(db: &Database, search: &Arc<SearchIndex>, data_dir: &Path, full: bool) -> Result<usize> {
    let books = db.cached_books().await?;
    let mut n = 0;
    for (id, title, author, index_version) in books {
        if !full && index_version >= INDEX_VERSION {
            continue;
        }
        let (chapters, _total) = db.list_chapters(&id, 1, 100_000).await?;
        let mut tuples: Vec<(String, String)> = Vec::new();
        for ch in chapters {
            let f = data_dir.join("chapters").join(&id).join(format!("{}.txt", ch.idx));
            let text = tokio::fs::read_to_string(&f).await.unwrap_or_default();
            tuples.push((ch.title, text));
        }
        let id_num: u64 = id.parse().context("cached book id is not numeric")?;
        let search2 = search.clone();
        let (t, a) = (title, author);
        tokio::task::spawn_blocking(move || search2.index_book(id_num, &t, &a, "cached", &tuples))
            .await
            .map_err(|e| anyhow::anyhow!("spawn_blocking: {e}"))??;
        // Mark the book current so the next incremental rebuild skips it.
        // (index_book deletes the book's old docs first, so this is safe.)
        let _ = db.set_book_index_version(&id, INDEX_VERSION).await;
        n += 1;
    }
    Ok(n)
}

/// Start a notify watcher: file create/modify under the books dir enqueues
/// an incremental scan task (best-effort; the periodic scan is the fallback).
pub fn start_watcher(db: Database, dir: &Path) -> Result<RecommendedWatcher> {
    // The notify callback runs on notify's own thread, outside any Tokio
    // runtime, so `tokio::spawn` there panics ("there is no reactor
    // running") and kills the watcher thread. Capture the runtime Handle
    // here (inside the runtime) and spawn through it instead.
    let handle = tokio::runtime::Handle::current();
    // Debounce: a big copy fires Modify repeatedly; one scan per path
    // per second is plenty (the periodic full scan is the backstop).
    let mut last_enqueue: HashMap<PathBuf, std::time::Instant> = HashMap::new();
    let mut watcher = notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
        let Ok(event) = res else { return };
        use notify::EventKind;
        let removed = matches!(event.kind, EventKind::Remove(_));
        if !removed && !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
            return;
        }
        let now = std::time::Instant::now();
        last_enqueue.retain(|_, t| now.duration_since(*t) < std::time::Duration::from_secs(60));
        for p in &event.paths {
            if !is_book_file(p) {
                continue;
            }
            if last_enqueue.get(p).is_some_and(|t| now.duration_since(*t) < std::time::Duration::from_secs(1)) {
                continue;
            }
            last_enqueue.insert(p.clone(), now);
            let db2 = db.clone();
            // A removed file can't be partial-scanned (the path is
            // gone); enqueue a full scan so it gets marked broken.
            let payload = if removed {
                "{}".to_string()
            } else {
                serde_json::json!({"path": p.to_string_lossy()}).to_string()
            };
            handle.spawn(async move {
                let _ = db2.enqueue_task("scan_tasks", "scan", &payload).await;
            });
        }
    })?;
    watcher.watch(dir, RecursiveMode::Recursive)?;
    info!(target: "scan", dir = %dir.display(), "notify watcher started");
    Ok(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchIndex;

    fn write_txt(dir: &Path, name: &str, content: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        p
    }

    #[tokio::test]
    async fn incremental_scan_by_mtime() {
        let tmp = std::env::temp_dir().join(format!("shuku-scan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let search = Arc::new(SearchIndex::open_in_ram().unwrap());
        let book = write_txt(&tmp, "test.txt", "第一章 开始\n少年修仙。\n第二章 练功\n打坐修炼。\n");
        let r1 = scan_once(&db, &search, &tmp, &tmp.join("data"), 2, true).await.unwrap();
        assert_eq!(r1.indexed, 1);
        assert_eq!(r1.broken, 0);
        let r2 = scan_once(&db, &search, &tmp, &tmp.join("data"), 2, true).await.unwrap();
        assert_eq!(r2.indexed, 0, "unchanged book must not be re-indexed");
        assert_eq!(r2.unchanged, 1);
        // Touch the file: new mtime forces re-index.
        let later = SystemTime::now() + std::time::Duration::from_secs(2);
        filetime_set(&book, later);
        let r3 = scan_once(&db, &search, &tmp, &tmp.join("data"), 2, true).await.unwrap();
        assert_eq!(r3.indexed, 1, "mtime change must trigger re-index");
        // Search must see the content.
        let (hits, _) = search.search("修仙", None, None, 10, 0).unwrap();
        assert!(!hits.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn partial_scan_does_not_mark_others_broken() {
        // Regression: the watcher enqueues a scan with path=<one file>, and
        // POST /api/tasks/scan accepts a subdirectory. scan_once used to
        // compare the walked files against EVERY known book and mark the
        // rest "broken". A partial scan must only (re)index what it walks.
        let tmp = std::env::temp_dir().join(format!("shuku-scan-partial-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let search = Arc::new(SearchIndex::open_in_ram().unwrap());
        write_txt(&tmp, "a.txt", "第一章 甲\n内容甲。\n");
        let b = write_txt(&tmp, "b.txt", "第一章 乙\n内容乙。\n");
        let r1 = scan_once(&db, &search, &tmp, &tmp.join("data"), 2, true).await.unwrap();
        assert_eq!(r1.indexed, 2);
        // Partial scan of a single file (what the watcher enqueues).
        let r2 = scan_once(&db, &search, &b, &tmp.join("data"), 2, false).await.unwrap();
        assert_eq!(r2.broken, 0, "partial scan must not mark other books broken");
        let (books, _) = db.list_books(None, None, None, "updated", 1, 10).await.unwrap();
        assert_eq!(books.len(), 2);
        assert!(books.iter().all(|bk| bk.status == "ok"), "both books must stay ok, got {:?}", books.iter().map(|bk| (&bk.title, &bk.status)).collect::<Vec<_>>());
        // And a broken book heals on the next full scan even if its mtime
        // did not change (needs_index also keys on status == "broken").
        db.mark_book_status(&books[0].id, "broken").await.unwrap();
        let r3 = scan_once(&db, &search, &tmp, &tmp.join("data"), 2, true).await.unwrap();
        assert_eq!(r3.indexed, 1, "broken book must be re-indexed by a full scan");
        let (books3, _) = db.list_books(None, None, None, "updated", 1, 10).await.unwrap();
        assert!(books3.iter().all(|bk| bk.status == "ok"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn scan_extracts_epub_cover() {
        let tmp = std::env::temp_dir().join(format!("shuku-scan-cover-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let search = Arc::new(SearchIndex::open_in_ram().unwrap());
        std::fs::write(tmp.join("图册.epub"), crate::parser::test_epub_with_cover()).unwrap();
        let data = tmp.join("data");
        let r = scan_once(&db, &search, &tmp, &data, 2, true).await.unwrap();
        assert_eq!(r.indexed, 1);
        let (books, _) = db.list_books(None, None, None, "updated", 1, 10).await.unwrap();
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].cover_mime, "image/jpeg");
        let cover_file = data.join("covers").join(&books[0].id);
        assert!(cover_file.exists(), "cover bytes must be stored under data/covers");
        assert_eq!(std::fs::read(&cover_file).unwrap().as_slice(), b"\xff\xd8\xff\xe0fake-cover");
        // A txt book has no cover.
        write_txt(&tmp, "plain.txt", "第一章 开始\n内容。\n");
        let r2 = scan_once(&db, &search, &tmp, &data, 2, true).await.unwrap();
        assert_eq!(r2.indexed, 1);
        let (books2, _) = db.list_books(None, None, None, "updated", 1, 10).await.unwrap();
        let plain = books2.iter().find(|b| b.title == "plain").unwrap();
        assert!(plain.cover_mime.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn broken_book_does_not_block_queue() {
        let tmp = std::env::temp_dir().join(format!("shuku-scan-broken-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let search = Arc::new(SearchIndex::open_in_ram().unwrap());
        write_txt(&tmp, "good.txt", "第一章 好书\n内容正常。\n");
        let bad = tmp.join("bad.epub");
        std::fs::write(&bad, b"not a zip").unwrap();
        let r = scan_once(&db, &search, &tmp, &tmp.join("data"), 2, true).await.unwrap();
        assert_eq!(r.indexed, 1);
        assert_eq!(r.broken, 1);
        let bad_row = db.get_book_by_path(&bad.to_string_lossy()).await.unwrap().unwrap();
        assert_eq!(bad_row.status, "broken");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn parallel_scan_many_txt_books() {
        let tmp = std::env::temp_dir().join(format!("shuku-scan-par-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let search = Arc::new(SearchIndex::open_in_ram().unwrap());
        // 20 txt books, each with a unique searchable phrase, plus 1 broken epub.
        for i in 0..20 {
            let content = format!("第一章 开篇\n这是第{i}本小说的独特内容词{i}。\n第二章 继续\n故事继续发展词{i}。\n");
            write_txt(&tmp, &format!("book{i:02}.txt"), &content);
        }
        std::fs::write(tmp.join("bad.epub"), b"not a zip").unwrap();
        let r1 = scan_once(&db, &search, &tmp, &tmp.join("data"), 2, true).await.unwrap();
        assert!(r1.workers >= 1, "workers must be reported");
        assert_eq!(r1.indexed, 20, "all 20 txt books must be indexed, got {r1:?}");
        assert_eq!(r1.broken, 1, "broken epub must be counted, not block the queue");
        // Every book must be searchable (index-first invariant holds in parallel).
        for i in [0, 7, 19] {
            let (hits, _) = search.search(&format!("独特内容词{i}"), None, None, 10, 0).unwrap();
            assert!(!hits.is_empty(), "book {i} must be searchable");
        }
        let (hits, total) = search.search("故事继续发展", None, None, 100, 0).unwrap();
        assert_eq!(total, 20, "all 20 books share the phrase, hits: {}", hits.len());
        // Second scan: txt books unchanged, broken epub retried (index_version 0).
        let r2 = scan_once(&db, &search, &tmp, &tmp.join("data"), 2, true).await.unwrap();
        assert_eq!(r2.indexed, 0);
        assert_eq!(r2.unchanged, 20);
        assert_eq!(r2.broken, 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Perf probe: time jieba tokenization modes over the corpus, to see
    /// whether search-mode (cut_for_search + HMM) is what caps scan speed.
    #[test]
    fn probe_jieba_modes() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("perf-books");
        if !dir.exists() {
            return;
        }
        let mut texts: Vec<String> = Vec::new();
        for e in walkdir::WalkDir::new(dir).into_iter().filter_map(|e| e.ok()) {
            if e.file_type().is_file() {
                let parsed = crate::parser::parse_book_file(e.path()).unwrap();
                for c in parsed.chapters {
                    texts.push(c.text);
                }
            }
        }
        let total_bytes: usize = texts.iter().map(|t| t.len()).sum();
        let jieba = tantivy_jieba::jieba_rs::Jieba::new();
        for (name, f) in [
            ("cut", 0u8),
            ("cut_for_search", 1u8),
            ("cut_no_hmm", 2u8),
        ] {
            let t0 = std::time::Instant::now();
            let mut tokens = 0usize;
            for t in &texts {
                let n = match f {
                    0 => jieba.cut(t, true).len(),
                    1 => jieba.cut_for_search(t, true).len(),
                    _ => jieba.cut(t, false).len(),
                };
                tokens += n;
            }
            println!(
                "jieba probe: mode={name} ms={} tokens={tokens} bytes={total_bytes}",
                t0.elapsed().as_millis()
            );
        }
    }

    /// Perf probe (not a correctness test): splits a big scan into parse
    /// time vs index time vs DB time so a bottleneck can be located instead
    /// of guessed. Reads /tmp/shuku-perf/books when present, otherwise skips.
    #[tokio::test]
    async fn probe_scan_split() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("perf-books");
        if !dir.exists() {
            return;
        }
        let t0 = std::time::Instant::now();
        let mut books: Vec<(u64, String, String, String, Vec<(String, String)>)> = Vec::new();
        let mut files: Vec<PathBuf> = Vec::new();
        for e in walkdir::WalkDir::new(dir).into_iter().filter_map(|e| e.ok()) {
            if e.file_type().is_file() {
                files.push(e.path().to_path_buf());
            }
        }
        files.sort();
        for f in &files {
            let parsed = crate::parser::parse_book_file(f).unwrap();
            let tuples: Vec<(String, String)> =
                parsed.chapters.iter().map(|c| (c.title.clone(), c.text.clone())).collect();
            books.push((book_id_for_path(f), parsed.title, parsed.author, "local".to_string(), tuples));
        }
        let parse_ms = t0.elapsed().as_millis();
        // Disk index, 16-book batches, like the real scanner.
        let idx_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("probe-idx-{}", uuid::Uuid::new_v4()));
        let search = Arc::new(SearchIndex::open(&idx_dir, crate::config::default_index_threads(), crate::config::default_index_heap_mb()).unwrap());
        let t1 = std::time::Instant::now();
        let mut total_ch = 0usize;
        for chunk in books.chunks(16) {
            let search2 = search.clone();
            let chunk = chunk.to_vec();
            let counts = tokio::task::spawn_blocking(move || search2.index_books(&chunk))
                .await
                .unwrap()
                .unwrap();
            total_ch += counts.iter().sum::<usize>();
        }
        let index_ms = t1.elapsed().as_millis();
        // DB publish: upsert + chapter titles, like publish_batch.
        let db = Database::open_in_memory().await.unwrap();
        let t2 = std::time::Instant::now();
        let now = chrono::Utc::now().timestamp();
        for (id_num, title, author, _source, chapters) in &books {
            let id = id_num.to_string();
            let titles: Vec<(String, i64)> = chapters.iter().map(|c| (c.0.clone(), c.1.chars().count() as i64)).collect();
            db.upsert_book(&BookRow {
                id: id.clone(),
                title: title.clone(),
                author: author.clone(),
                path: Some(format!("perf-books/{id}.txt")),
                source_url: None,
                source: "local".into(),
                mtime: 0,
                size: 0,
                index_version: INDEX_VERSION,
                status: "ok".into(),
                chapter_count: chapters.len() as i64,
                created_at: now,
                updated_at: now,
                source_id: String::new(),
                has_update: false,
                last_update_check: 0,
                cover_mime: String::new(),
            })
            .await
            .unwrap();
            db.replace_chapters(&id, &titles).await.unwrap();
        }
        let db_ms = t2.elapsed().as_millis();
        println!(
            "probe: files={} parse_ms={parse_ms} index_disk_batched_ms={index_ms} db_ms={db_ms} chapters={total_ch}",
            files.len()
        );
        let _ = std::fs::remove_dir_all(&idx_dir);
    }

    #[tokio::test]
    async fn watcher_enqueues_scan_on_new_book_file() {
        // Regression (#20): the notify callback runs on notify's own thread,
        // outside any Tokio runtime. `tokio::spawn` there panics ("there is
        // no reactor running"), killing the watcher thread, so no scan task
        // is ever enqueued. The callback must spawn via a captured Handle.
        let tmp = std::env::temp_dir().join(format!("shuku-scan-watch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let _watcher = start_watcher(db.clone(), &tmp).unwrap();
        // Give the watcher a moment to start watching.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        write_txt(&tmp, "new.txt", "第一章 新书\n内容。\n");
        // Poll for the enqueued scan task (notify delivery is async).
        let mut found = false;
        for _ in 0..30 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let (_, total) = db.list_all_tasks(None, 1, 10).await.unwrap();
            if total > 0 {
                found = true;
                break;
            }
        }
        assert!(found, "watcher must enqueue a scan task for a new book file");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn filetime_set(p: &Path, t: SystemTime) {
        // Portable mtime touch via std only: rewrite the file with same bytes.
        let _ = t;
        let bytes = std::fs::read(p).unwrap();
        std::fs::write(p, bytes).unwrap();
        // Ensure the mtime actually advanced (fs granularity can be 1s on some FS).
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let bytes = std::fs::read(p).unwrap();
        std::fs::write(p, bytes).unwrap();
    }
}
