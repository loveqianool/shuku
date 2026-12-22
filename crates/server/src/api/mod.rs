//! Axum REST API (see docs/API.md). All handlers are thin: heavy work
//! (HTML parse, JS, tantivy, file parse) runs in spawn_blocking upstream.

use crate::chapter_check::ChapterIssue;
use crate::config::Config;
use crate::db::{BookRow, Database};
use crate::parser;
use crate::scheduler::Scheduler;
use crate::search::SearchIndex;
use crate::semantic::{SemanticHit, SemanticStore};
use crate::source::{Engine, SourceDef};
use anyhow::{anyhow, Context, Result};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

#[derive(Clone)]
pub struct AppState {
    pub db: Database,
    pub search: Arc<SearchIndex>,
    pub engine: Arc<Engine>,
    pub scheduler: Arc<Scheduler>,
    pub config: Config,
    /// Parsed local-book chapters, so `get_chapter` does not re-parse the
    /// whole book file on every chapter request.
    pub chapter_cache: Arc<ChapterCache>,
    /// Precomputed semantic-search chunk embeddings, when a
    /// `$data_dir/semantic.json` was present and loaded at startup.
    /// `None` means the feature is unavailable (never a boot failure).
    pub semantic: Option<Arc<SemanticStore>>,
}

/// In-memory cache of parsed local-book chapters. Keyed by book id; each
/// entry records the file mtime (unix seconds) it was parsed from, so a
/// file changed on disk invalidates it. Bounded to a few books (a book's
/// chapters are a few MB); evicts the least-recently-used entry.
pub struct ChapterCache {
    max_books: usize,
    inner: std::sync::Mutex<ChapterCacheInner>,
}

struct ChapterCacheInner {
    map: std::collections::HashMap<String, (i64, Arc<Vec<String>>)>,
    order: std::collections::VecDeque<String>, // LRU: front = least recently used
}

impl ChapterCache {
    pub fn new(max_books: usize) -> Self {
        Self {
            max_books: max_books.max(1),
            inner: std::sync::Mutex::new(ChapterCacheInner {
                map: std::collections::HashMap::new(),
                order: std::collections::VecDeque::new(),
            }),
        }
    }

    /// Return the cached chapter texts for `book_id` if the entry exists
    /// and was parsed from a file with this mtime.
    pub fn get(&self, book_id: &str, mtime: i64) -> Option<Arc<Vec<String>>> {
        let mut inner = crate::lock_or_poisoned(&self.inner);
        // Clone the Arc (cheap) so the map borrow ends before mutating.
        let (stored_mtime, chapters) = match inner.map.get(book_id) {
            Some((m, c)) => (*m, c.clone()),
            None => return None,
        };
        if stored_mtime != mtime {
            // Stale: the file changed on disk; drop the entry.
            inner.map.remove(book_id);
            inner.order.retain(|k| k != book_id);
            return None;
        }
        // Refresh LRU position.
        inner.order.retain(|k| k != book_id);
        inner.order.push_back(book_id.to_string());
        Some(chapters)
    }

    pub fn put(&self, book_id: String, mtime: i64, chapters: Arc<Vec<String>>) {
        let mut inner = crate::lock_or_poisoned(&self.inner);
        if inner.map.contains_key(&book_id) {
            inner.order.retain(|k| k != &book_id);
        }
        inner.map.insert(book_id.clone(), (mtime, chapters));
        inner.order.push_back(book_id);
        while inner.map.len() > self.max_books {
            match inner.order.pop_front() {
                Some(oldest) => {
                    inner.map.remove(&oldest);
                }
                None => break,
            }
        }
    }
}

pub struct ApiError {
    status: StatusCode,
    error: anyhow::Error,
}

impl ApiError {
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self { status: StatusCode::NOT_FOUND, error: anyhow!(msg.into()) }
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self { status: StatusCode::BAD_REQUEST, error: anyhow!(msg.into()) }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self { status: StatusCode::CONFLICT, error: anyhow!(msg.into()) }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({ "error": self.error.to_string() });
        (self.status, Json(body)).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self { status: StatusCode::INTERNAL_SERVER_ERROR, error: e }
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(e: tokio::task::JoinError) -> Self {
        Self { status: StatusCode::INTERNAL_SERVER_ERROR, error: anyhow!("blocking task failed: {e}") }
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        Self { status: StatusCode::BAD_REQUEST, error: anyhow!("json: {e}") }
    }
}

pub(crate) type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug, Deserialize, Default)]
pub struct PageQuery {
    pub page: Option<i64>,
    pub page_size: Option<i64>,
}

impl PageQuery {
    fn page(&self) -> i64 {
        // Upper bound so (page - 1) * page_size can never overflow i64
        // (page_size is clamped to 500; 10000 * 500 = 5,000,000).
        self.page.unwrap_or(1).clamp(1, 10000)
    }
    fn page_size(&self) -> i64 {
        self.page_size.unwrap_or(20).clamp(1, 500)
    }
}

fn page_envelope<T: Serialize>(items: Vec<T>, total: i64, page: i64, page_size: i64) -> Json<Value> {
    Json(json!({ "items": items, "total": total, "page": page, "page_size": page_size }))
}

/// The list/search query structs each carry `page`/`page_size` and expose
/// them as a `PageQuery`. (Do NOT use `#[serde(flatten)]` here: it made
/// `?page_size=1` fail with 400 — see the integration test.)
macro_rules! impl_pq {
    ($t:ty) => {
        impl $t {
            fn pq(&self) -> PageQuery {
                PageQuery { page: self.page, page_size: self.page_size }
            }
        }
    };
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/books", get(list_books))
        .route("/api/books/duplicates", get(list_duplicates))
        .route("/api/books/recent", get(list_recent_books))
        .route("/api/books/{id}", get(get_book).delete(delete_book))
        .route("/api/books/{id}/rename", post(rename_book))
        .route("/api/books/{id}/chapters", get(list_chapters))
        .route("/api/books/{id}/chapters/{idx}", get(get_chapter))
        .route("/api/books/{id}/matches", get(list_book_matches))
        .route("/api/books/{id}/images/{*path}", get(get_book_image))
        .route("/api/books/{id}/cover", get(get_book_cover))
        .route("/api/search", get(search))
        .route("/api/suggest", get(suggest))
        .route("/api/semantic/status", get(semantic_status))
        .route("/api/semantic/search", post(semantic_search))
        .route("/api/sources", get(list_sources).post(create_source))
        .route("/api/sources/import", post(import_sources))
        .route("/api/sources/export", get(export_sources))
        .route("/api/sources/{id}", get(get_source).put(update_source).delete(delete_source))
        .route("/api/sources/{id}/test", post(test_source))
        .route("/api/sources/{id}/health-check", post(trigger_health_check))
        .route("/api/sources/subscribe", post(subscribe_sources))
        .route("/api/picker/fetch", post(picker_fetch))
        .route("/api/download/preview", post(download_preview))
        .route("/api/download/fetch-one", post(download_fetch_one))
        .route("/api/download", post(download_create))
        .route("/api/settings/pixiv", get(pixiv_cookie_status).post(pixiv_cookie_set))
        .route("/api/books/{id}/progress", get(get_progress).put(put_progress).delete(delete_progress))
        .route("/api/books/{id}/reading-time", post(add_reading_time))
        .route("/api/stats", get(reading_stats))
        .route("/api/books/{id}/bookmarks", get(list_bookmarks).post(add_bookmark))
        .route("/api/books/{id}/bookmarks/{bid}", delete(delete_bookmark))
        .route("/api/books/{id}/tags", get(list_tags).post(add_tag))
        .route("/api/books/{id}/tags/{tag}", delete(delete_tag))
        .route("/api/tags", get(all_tags))
        .route("/api/tasks", get(list_tasks))
        .route("/api/tasks/stats", get(task_stats))
        .route("/api/tasks/scan", post(trigger_scan))
        .route("/api/tasks/chapter-check", post(trigger_chapter_check))
        .route("/api/books/chapter-issues", get(list_books_with_chapter_issues))
        .route("/api/books/{id}/chapter-issues", get(check_book_chapters))
        .route("/api/tasks/crawl", post(trigger_crawl))
        .route("/api/tasks/rebuild-index", post(trigger_rebuild_index))
        .route("/api/tasks/check-updates", post(trigger_check_updates))
        .route("/api/books/{id}/check-update", post(trigger_check_update))
        .route("/api/books/{id}/change-source", post(trigger_change_source))
        .route("/api/tasks/{id}/retry", post(retry_task))
        .route("/api/tasks/{id}/pause", post(pause_task))
        .route("/api/tasks/{id}/resume", post(resume_task))
        .merge(crate::opds::router())
        .fallback(crate::static_files::serve)
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive())
        // API responses must not be cached by browsers or the CDN in front
        // of the service (stale JSON / progress / task state is a real bug
        // source). `if_not_present` leaves the static-file handler's own
        // Cache-Control (sw.js no-cache, hashed assets immutable) untouched.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .with_state(state)
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
}

// ---------------------------------------------------------------------------
// Books
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct BookListQuery {
    pub q: Option<String>,
    pub author: Option<String>,
    pub tag: Option<String>,
    pub sort: Option<String>,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
}

impl_pq!(BookListQuery);

async fn list_books(State(s): State<AppState>, Query(q): Query<BookListQuery>) -> ApiResult<Json<Value>> {
    let (page, page_size) = (q.pq().page(), q.pq().page_size());
    let sort = q.sort.as_deref().unwrap_or("updated");
    // With a `q` filter, match by tantivy (jieba tokens + pinyin on
    // title/author) and fetch those books from SQLite; without `q` it is
    // just a paginated list, which SQLite does directly.
    let (items, total) = match q.q.as_deref().filter(|v| !v.trim().is_empty()) {
        Some(query) => {
            let query = query.to_string();
            let search = s.search.clone();
            let ids = tokio::task::spawn_blocking(move || search.search_book_ids(&query, 10000))
                .await??;
            s.db
                .list_books_by_ids(ids, q.author, q.tag, sort, page, page_size)
                .await?
        }
        None => {
            s.db
                .list_books(None, q.author, q.tag, sort, page, page_size)
                .await?
        }
    };
    Ok(page_envelope(items, total, page, page_size))
}

/// 最近阅读：最近打开的 100 本书（按阅读进度的更新时间倒序）。
async fn list_recent_books(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let items = s.db.recent_books(100).await?;
    Ok(Json(json!({ "items": items })))
}

async fn get_book(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let book = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    // A DB error here is a 500, not "no tags / no progress": the old
    // unwrap_or_default / ok().flatten() made errors indistinguishable
    // from genuinely empty results.
    let tags = s.db.list_tags(&id).await?;
    let progress = s.db.get_progress(&id).await?;
    // BookRow already derives Serialize: build the object from it instead
    // of hand-writing all 16 fields (they drifted apart before).
    let mut v = serde_json::to_value(&book)?;
    if let Some(obj) = v.as_object_mut() {
        // The old hand-built object did not expose source_id; keep the
        // response shape unchanged.
        obj.remove("source_id");
        obj.insert("tags".to_string(), serde_json::json!(tags));
        obj.insert(
            "progress".to_string(),
            progress
                .map(|(c, o)| json!({"chapter_idx": c, "offset": o}))
                .unwrap_or(serde_json::Value::Null),
        );
    }
    Ok(Json(v))
}

async fn list_duplicates(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let groups = s.db.duplicate_groups().await?;
    Ok(Json(json!(groups)))
}

#[derive(Debug, Deserialize)]
pub struct DeleteBookQuery {
    pub delete_file: Option<bool>,
}

async fn delete_book(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<DeleteBookQuery>,
) -> ApiResult<Json<Value>> {
    let book = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    // Disk deletion first: if it fails, the record stays so the user
    // can see and retry instead of an orphaned file.
    if q.delete_file.unwrap_or(false) {
        if let Some(path) = &book.path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(ApiError::bad_request(format!("删除文件失败：{e}")));
                }
            }
        }
    }
    let deleted = s.db.delete_book(&id).await?;
    if deleted {
        // Index + files are best-effort: the DB row is already gone, so
        // a stale index doc or leftover file is harmless and gets
        // rebuilt/cleaned on the next scan. Failures are logged (not
        // swallowed) so a broken index dir or permission problem is visible.
        // A non-numeric id can never be a tantivy book id (ids are FNV
        // u64s): skip the index cleanup instead of silently cleaning up
        // the unrelated book 0.
        match id.parse::<u64>() {
            Ok(id_num) => {
                let search = s.search.clone();
                // spawn_blocking gives Result<Result<()>, JoinError>: flatten both
                // layers so an index failure is logged, not silently dropped.
                let idx_res = tokio::task::spawn_blocking(move || search.delete_book(id_num))
                    .await
                    .map_err(|e| anyhow::anyhow!("join: {e}"))
                    .and_then(|r| r);
                if let Err(e) = idx_res {
                    tracing::warn!(book_id = %id, error = %e, "delete_book: index cleanup failed");
                }
            }
            Err(_) => {
                tracing::warn!(book_id = %id, "delete_book: non-numeric id, skipping index cleanup");
            }
        }
        if let Err(e) = std::fs::remove_dir_all(s.config.data_dir.join("chapters").join(&id)) {
            tracing::warn!(book_id = %id, error = %e, "delete_book: chapter files cleanup failed");
        }
        if let Err(e) = std::fs::remove_file(s.config.data_dir.join("covers").join(&id)) {
            tracing::warn!(book_id = %id, error = %e, "delete_book: cover cleanup failed");
        }
    }
    Ok(Json(json!({ "deleted": deleted })))
}

#[derive(Debug, Deserialize)]
pub struct RenameBookReq {
    pub name: String,
}

/// Rename a local book's file on disk (same directory, extension
/// kept). The book id stays, so progress/bookmarks/tags survive.
async fn rename_book(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RenameBookReq>,
) -> ApiResult<Json<Value>> {
    let book = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    let Some(path) = book.path.clone() else {
        return Err(ApiError::bad_request("只有本地文件可以重命名"));
    };
    let old_path = std::path::PathBuf::from(&path);
    let ext = old_path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    // New name: basename only, no path tricks; extension forced.
    let raw = req.name.trim().rsplit(['/', '\\']).next().unwrap_or("").trim();
    let stem = if !ext.is_empty() && raw.to_ascii_lowercase().ends_with(&format!(".{}", ext.to_ascii_lowercase())) {
        raw[..raw.len() - ext.len() - 1].trim()
    } else {
        raw
    };
    if stem.is_empty() || stem == "." || stem == ".." {
        return Err(ApiError::bad_request("新文件名不能为空"));
    }
    let file_name = if ext.is_empty() { stem.to_string() } else { format!("{stem}.{ext}") };
    let new_path = old_path.with_file_name(&file_name);
    if new_path == old_path {
        return Ok(Json(json!({ "ok": true, "title": book.title, "path": path })));
    }
    if new_path.exists() {
        return Err(ApiError::bad_request(format!("已存在同名文件：{file_name}")));
    }
    std::fs::rename(&old_path, &new_path)
        .map_err(|e| ApiError::bad_request(format!("重命名失败：{e}")))?;
    let new_path_str = new_path.to_string_lossy().into_owned();
    s.db.update_book_path_title(&id, &new_path_str, stem).await?;
    // A watcher scan may have raced us and published the renamed file
    // under a fresh id; drop that duplicate row + its index docs.
    if let Ok(dupes) = s.db.delete_books_by_path_except(&new_path_str, &id).await {
        for dupe in dupes {
            if let Ok(id_num) = dupe.parse::<u64>() {
                let search = s.search.clone();
                let _ = tokio::task::spawn_blocking(move || search.delete_book(id_num)).await;
            }
        }
    }
    Ok(Json(json!({ "ok": true, "title": stem, "path": new_path_str })))
}

async fn list_chapters(State(s): State<AppState>, Path(id): Path<String>, Query(q): Query<PageQuery>) -> ApiResult<Json<Value>> {
    let (items, total) = s.db.list_chapters(&id, q.page(), q.page_size()).await?;
    // Opening the chapter list means the user has seen any new chapters.
    if s.db.get_book(&id).await?.map(|b| b.has_update).unwrap_or(false) {
        let _ = s.db.set_has_update(&id, false).await;
    }
    Ok(page_envelope(items, total, q.page(), q.page_size()))
}

async fn get_chapter(State(s): State<AppState>, Path((id, idx)): Path<(String, i64)>) -> ApiResult<Json<Value>> {
    let book: BookRow = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    if idx < 0 || (book.chapter_count > 0 && idx >= book.chapter_count) {
        return Err(ApiError::not_found(format!("chapter {idx} out of range")));
    }
    let title = s.db.get_chapter_title(&id, idx).await?.unwrap_or_default();
    let img_base = format!("/api/books/{id}/images/");
    // Raw chapter text first; the regex typesetting below is CPU-heavy and
    // must not run on the async runtime thread (it used to run inline here
    // for cached books, blocking the event loop for the whole chapter).
    let (text, reflow): (String, bool) = if book.source == "cached" {
        // Cached network book: per-chapter text file.
        let f = s.config.chapter_file(&id, idx as usize);
        let text = match tokio::fs::read_to_string(&f).await {
            Ok(t) => t,
            // A cached book with a missing chapter file is an empty
            // chapter, not a 500 — but log it instead of swallowing it.
            Err(e) => {
                tracing::warn!(book_id = %id, chapter = idx, "cached chapter file unreadable: {e}");
                String::new()
            }
        };
        // 缓存的网络书是纯文本（可能带硬换行），做断行合并。
        (text, true)
    } else {
        let path = book.path.clone().ok_or_else(|| anyhow!("book has no local path"))?;
        let path = std::path::PathBuf::from(path);
        // epub 行本身就是 HTML block，不做断行合并；txt 才合并硬换行。
        // 注意：要在 move 进 spawn_blocking 之前算好，path 移进去后不能再用。
        let reflow = path.extension().and_then(|e| e.to_str()) != Some("epub");
        let idx_usize = idx as usize;
        // File mtime (unix seconds) is the cache key: a file changed on
        // disk invalidates the entry, so a rescan is not needed to see
        // the new text. Parsing the whole book on every chapter request
        // is the cost this cache removes.
        let mtime = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let texts: Arc<Vec<String>> = match s.chapter_cache.get(&id, mtime) {
            Some(cached) => cached,
            None => {
                let parsed = tokio::task::spawn_blocking(move || parser::parse_book_file(&path)).await??;
                // Arc first, then clone the Arc into the cache: the old
                // code cloned the whole Vec<String> (the full book text)
                // before Arc::new, so every cold chapter read copied
                // the book once for no reason.
                let texts: Arc<Vec<String>> =
                    Arc::new(parsed.chapters.into_iter().map(|c| c.text).collect());
                s.chapter_cache.put(id.clone(), mtime, texts.clone());
                texts
            }
        };
        let ch_text = texts.get(idx_usize).ok_or_else(|| ApiError::not_found(format!("chapter {idx} out of range")))?;
        (ch_text.clone(), reflow)
    };
    let paras: Vec<crate::source::Paragraph> =
        tokio::task::spawn_blocking(move || parser::paragraphs_from_text(&text, &img_base, reflow)).await?;
    Ok(Json(json!({
        "book_id": id, "chapter_idx": idx, "title": title, "paragraphs": paras,
    })))
}

/// Serve an image embedded in an epub: `GET /api/books/{id}/images/*path`,
/// where `path` is the image's path inside the epub (as produced by
/// `parser::paragraphs_from_text`). Only epub books, and `..` is rejected.
async fn get_book_image(
    State(s): State<AppState>,
    Path((id, path)): Path<(String, String)>,
) -> ApiResult<Response> {
    let path = parser::percent_decode(&path);
    if path.split('/').any(|seg| seg == ".." || seg == ".") || path.starts_with('/') {
        return Err(ApiError::bad_request(format!("invalid image path: {path}")));
    }
    let book: BookRow = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    let epub_path = book.path.clone().ok_or_else(|| anyhow!("book has no local path"))?;
    if !epub_path.to_ascii_lowercase().ends_with(".epub") {
        return Err(ApiError::bad_request("book is not an epub"));
    }
    let (bytes, mime) = tokio::task::spawn_blocking(move || -> ApiResult<(Vec<u8>, String)> {
        let mut doc = epub::doc::EpubDoc::new(&epub_path)
            .with_context(|| format!("open epub {epub_path}"))?;
        let bytes = doc
            .get_resource_by_path(&path)
            .ok_or_else(|| ApiError::not_found(format!("image not found in epub: {path}")))?;
        let mime = doc.get_resource_mime_by_path(&path).unwrap_or_else(|| "application/octet-stream".to_string());
        Ok((bytes, mime))
    })
    .await??;
    let mut resp = Response::new(axum::body::Body::from(bytes));
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::header::HeaderValue::from_str(&mime).unwrap_or_else(|_| axum::http::header::HeaderValue::from_static("application/octet-stream")),
    );
    Ok(resp)
}

/// Serve a scanned epub's cover: `GET /api/books/{id}/cover`. Bytes live
/// in data/covers/<id>; the row only stores the MIME.
async fn get_book_cover(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let book: BookRow = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    if book.cover_mime.is_empty() {
        return Err(ApiError::not_found("book has no cover"));
    }
    let path = s.config.data_dir.join("covers").join(&id);
    let bytes = tokio::fs::read(&path).await.map_err(|_| ApiError::not_found(format!("cover file missing for book {id}")))?;
    let mut resp = Response::new(axum::body::Body::from(bytes));
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::header::HeaderValue::from_str(&book.cover_mime).unwrap_or_else(|_| axum::http::header::HeaderValue::from_static("application/octet-stream")),
    );
    Ok(resp)
}

// ---------------------------------------------------------------------------
// Search (tantivy only — never SQLite LIKE)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    pub scope: Option<String>,
    /// Restrict results to one book (takes precedence over `scope`).
    pub book_id: Option<String>,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
}

impl_pq!(SearchQuery);

async fn search(State(s): State<AppState>, Query(q): Query<SearchQuery>) -> ApiResult<Json<Value>> {
    if q.q.trim().is_empty() {
        return Ok(page_envelope(Vec::<Value>::new(), 0, q.pq().page(), q.pq().page_size()));
    }
    let scope = q.scope.as_deref().unwrap_or("all");
    // book_id takes precedence over scope; scope filters by the indexed
    // `source` field, so no SQLite round-trip for the book ids is needed.
    let (ids, source): (Option<Vec<u64>>, Option<&str>) = match &q.book_id {
        Some(bid) => (Some(bid.parse::<u64>().map(|n| vec![n]).unwrap_or_default()), None),
        None => match scope {
            "local" => (None, Some("local")),
            "cached" => (None, Some("cached")),
            _ => (None, None),
        },
    };
    let limit = q.pq().page_size() as usize;
    let offset = ((q.pq().page() - 1) * q.pq().page_size()) as usize;
    let query = q.q.clone();
    let search = s.search.clone();
    let (hits, total) = tokio::task::spawn_blocking(move || search.search(&query, ids.as_deref(), source, limit, offset)).await??;
    Ok(page_envelope(hits, total as i64, q.pq().page(), q.pq().page_size()))
}

/// Semantic search: status of the precomputed embedding store.
async fn semantic_status(State(s): State<AppState>) -> Json<Value> {
    match &s.semantic {
        Some(store) => Json(json!({
            "available": true,
            "dims": store.dims,
            "chunk_count": store.chunk_count(),
            "book_count": store.book_count(),
        })),
        None => Json(json!({ "available": false })),
    }
}

#[derive(Debug, Deserialize)]
struct SemanticSearchBody {
    /// Query embedding, same dims as the store (bge-small-zh-v1.5 = 512),
    /// ideally L2-normalized (the store normalizes defensively anyway).
    vector: Vec<f32>,
    top_k: Option<usize>,
}

/// Semantic search: cosine similarity of the query embedding against the
/// precomputed chunk vectors. The query embedding is produced in the
/// browser (transformers.js, same model/dtype/pooling as the chunks);
/// the server only compares vectors, so no ML runs here.
async fn semantic_search(
    State(s): State<AppState>,
    Json(body): Json<SemanticSearchBody>,
) -> ApiResult<Json<Value>> {
    let Some(store) = s.semantic.clone() else {
        return Err(ApiError::not_found(
            "semantic search is not available (no semantic.json)",
        ));
    };
    if body.vector.len() != store.dims {
        return Err(ApiError::bad_request(format!(
            "vector must have {} dims, got {}",
            store.dims,
            body.vector.len()
        )));
    }
    let top_k = body.top_k.unwrap_or(10);
    let vector = body.vector;
    let hits: Vec<SemanticHit> =
        tokio::task::spawn_blocking(move || store.search(&vector, top_k)).await?;
    let total = hits.len();
    Ok(Json(json!({ "items": hits, "total": total })))
}

/// Flat in-book match list: every literal occurrence of the query in
/// one book, in document order (chapter, then offset), for the reader's
/// numbered match list (tap one to jump to that exact spot).
async fn list_book_matches(State(s): State<AppState>, Path(id): Path<String>, Query(q): Query<SearchQuery>) -> ApiResult<Json<Value>> {
    let term = q.q.trim().to_string();
    if term.is_empty() {
        return Ok(page_envelope(Vec::<Value>::new(), 0, q.pq().page(), q.pq().page_size()));
    }
    let book_id: u64 = match id.parse() {
        Ok(n) => n,
        Err(_) => return Ok(page_envelope(Vec::<Value>::new(), 0, q.pq().page(), q.pq().page_size())),
    };
    let limit = q.pq().page_size() as usize;
    let offset = ((q.pq().page() - 1) * q.pq().page_size()) as usize;
    let search = s.search.clone();
    let (items, total) = tokio::task::spawn_blocking(move || search.list_matches(book_id, &term, limit, offset)).await??;
    Ok(page_envelope(items, total as i64, q.pq().page(), q.pq().page_size()))
}

/// Search suggestions for the search box dropdown: title/author/pinyin
/// matches from tantivy first, then top up from the full-text index
/// (which also covers chapter-content matches).
async fn suggest(State(s): State<AppState>, Query(q): Query<SearchQuery>) -> ApiResult<Json<Value>> {
    let term = q.q.trim().to_string();
    if term.is_empty() {
        return Ok(Json(json!({ "items": [] })));
    }
    // Primary: title/author/pinyin matches via tantivy (jieba + pinyin),
    // in relevance order; then top up from the full-text index (which
    // also covers chapter-content matches). Collect the ids first, fetch
    // the rows in ONE batch query, then restore tantivy order in memory
    // (list_books_by_ids sorts by title/updated, not by relevance).
    let mut ordered_ids: Vec<u64> = vec![];
    let query = term.clone();
    let search = s.search.clone();
    if let Ok(Ok(ids)) =
        tokio::task::spawn_blocking(move || search.search_book_ids(&query, 8)).await
    {
        for id in ids {
            if ordered_ids.len() >= 8 {
                break;
            }
            if !ordered_ids.contains(&id) {
                ordered_ids.push(id);
            }
        }
    }
    if ordered_ids.len() < 8 {
        // Full-text top-up: dedupe by book, keep tantivy title order first.
        let query = term.clone();
        let search = s.search.clone();
        if let Ok(Ok((hits, _))) =
            tokio::task::spawn_blocking(move || search.search(&query, None, None, 20, 0)).await
        {
            for h in hits {
                if ordered_ids.len() >= 8 {
                    break;
                }
                if let Ok(n) = h.book_id.parse::<u64>() {
                    if !ordered_ids.contains(&n) {
                        ordered_ids.push(n);
                    }
                }
            }
        }
    }
    let items: Vec<BookRow> = if ordered_ids.is_empty() {
        vec![]
    } else {
        let (rows, _) = s.db.list_books_by_ids(ordered_ids.clone(), None, None, "title", 1, 8).await?;
        let by_id: std::collections::HashMap<u64, BookRow> = rows
            .into_iter()
            .filter_map(|b| b.id.parse::<u64>().ok().map(|n| (n, b)))
            .collect();
        ordered_ids.iter().filter_map(|id| by_id.get(id)).cloned().collect()
    };
    Ok(Json(json!({
        "items": items.iter().map(|b| json!({
            "id": b.id, "title": b.title, "author": b.author,
        })).collect::<Vec<_>>(),
    })))
}

// ---------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------

async fn list_sources(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    // One query: health + subscription columns are inlined by
    // list_sources_with_meta (the old code issued two extra queries per
    // source).
    let items = s.db.list_sources_with_meta().await?;
    let total = items.len();
    Ok(Json(json!({ "items": items, "total": total })))
}

#[derive(Debug, Deserialize)]
pub struct SubscribeReq {
    pub url: String,
}

/// Queue a rule-subscription import/refresh from a JSON URL (array of
/// sources, or a single source object).
async fn subscribe_sources(State(s): State<AppState>, Json(req): Json<SubscribeReq>) -> ApiResult<Json<Value>> {
    let url = req.url.trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(anyhow!("subscription url must be http(s)").into());
    }
    let payload = serde_json::json!({ "url": url }).to_string();
    let task_id = s.db.enqueue_task("crawl_tasks", "refresh_subscription", &payload).await?;
    Ok(Json(json!({ "id": task_id, "status": "pending" })))
}

/// Queue a health probe for one source.
async fn trigger_health_check(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    if s.db.get_source_raw(&id).await?.is_none() {
        return Err(ApiError::not_found(format!("source not found: {id}")));
    }
    let payload = serde_json::json!({ "source_id": id }).to_string();
    let task_id = s.db.enqueue_task("crawl_tasks", "health_check", &payload).await?;
    Ok(Json(json!({ "id": task_id, "status": "pending" })))
}

/// validate_source runs QuickJS compiles: never on the async runtime.
async fn validate_source_blocking(raw: Value) -> ApiResult<Value> {
    tokio::task::spawn_blocking(move || crate::source::validate_source(&raw).map(|_| raw))
        .await
        .map_err(|e| anyhow!("validate task: {e}"))?
        .map_err(|e| ApiError::bad_request(format!("invalid source: {e}")))
}

async fn create_source(State(s): State<AppState>, Json(raw): Json<Value>) -> ApiResult<Json<Value>> {
    let raw = validate_source_blocking(raw).await?;
    let id = s.db.upsert_source(&raw).await?;
    Ok(Json(json!({ "id": id })))
}

async fn get_source(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let raw = s.db.get_source_raw(&id).await?.ok_or_else(|| ApiError::not_found(format!("source not found: {id}")))?;
    let mut v = serde_json::from_str::<Value>(&raw)?;
    if let Some((health, error, checked)) = s.db.source_health(&id).await? {
        v["health"] = json!(health);
        v["healthError"] = json!(error);
        v["lastCheckTime"] = json!(checked);
    }
    if let Some((sub_url, _)) = s.db.get_source_subscription(&id).await? {
        if !sub_url.is_empty() {
            v["subscriptionUrl"] = json!(sub_url);
        }
    }
    Ok(Json(v))
}

async fn update_source(State(s): State<AppState>, Path(id): Path<String>, Json(raw): Json<Value>) -> ApiResult<Json<Value>> {
    let mut raw = validate_source_blocking(raw).await?;
    // The path id and the body's bookSourceUrl must agree: silently
    // upserting under the body's id would update a *different* source
    // than the URL names (or create a new one under an unrelated id).
    match raw.get("bookSourceUrl").and_then(|v| v.as_str()) {
        Some(u) if !u.is_empty() && u != id => {
            return Err(anyhow!("path id {id} does not match bookSourceUrl {u}").into());
        }
        Some(u) if u.is_empty() => {
            raw["bookSourceUrl"] = json!(id);
        }
        _ => {}
    }
    let saved = s.db.upsert_source(&raw).await?;
    Ok(Json(json!({ "id": saved })))
}

async fn delete_source(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let ok = s.db.delete_source(&id).await?;
    if !ok {
        return Err(ApiError::not_found(format!("source not found: {id}")));
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct ImportReq {
    pub sources: Vec<Value>,
}

async fn import_sources(State(s): State<AppState>, Json(req): Json<ImportReq>) -> ApiResult<Json<Value>> {
    // Validate the whole batch in one blocking task (importing a
    // hundred sources used to run a hundred QuickJS compiles inline
    // on the event loop), then upsert in order.
    let sources = req.sources.clone();
    let verdicts: Vec<Option<String>> = tokio::task::spawn_blocking(move || {
        sources.iter().map(|raw| crate::source::validate_source(raw).err().map(|e| e.to_string())).collect::<Vec<_>>()
    }).await.map_err(|e| anyhow!("import validate task: {e}"))?;
    let mut imported = 0;
    let mut errors = vec![];
    for (raw, verdict) in req.sources.iter().zip(verdicts) {
        match verdict {
            None => match s.db.upsert_source(raw).await {
                Ok(_) => imported += 1,
                Err(e) => errors.push(e.to_string()),
            },
            Some(e) => errors.push(e),
        }
    }
    Ok(Json(json!({ "imported": imported, "errors": errors })))
}

async fn export_sources(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let items = s.db.list_sources().await?;
    Ok(Json(json!(items)))
}

#[derive(Debug, Deserialize)]
pub struct TestReq {
    pub kind: String,
    pub keyword: Option<String>,
    pub book_url: Option<String>,
    pub chapter_url: Option<String>,
    pub force_refresh: Option<bool>,
    /// Search start page (default 1).
    pub page: Option<i64>,
    /// Search pages to fetch, 1..=10 (default 1). Stops early on an empty page.
    pub max_pages: Option<i64>,
}

async fn test_source(State(s): State<AppState>, Path(id): Path<String>, Json(req): Json<TestReq>) -> ApiResult<Json<Value>> {
    let raw = s.db.get_source_raw(&id).await?.ok_or_else(|| ApiError::not_found(format!("source not found: {id}")))?;
    let raw_json: Value = serde_json::from_str(&raw)?;
    let source = SourceDef::from_raw(&raw_json);
    let force = req.force_refresh.unwrap_or(false);
    // High priority: executed directly, never queued behind crawl tasks.
    let res = match req.kind.as_str() {
        "search" => s.engine.run_search_pages(&source, req.keyword.as_deref().unwrap_or(""), req.page.unwrap_or(1), req.max_pages.unwrap_or(1), force).await,
        "explore" => s.engine.run_explore(&source, req.page.unwrap_or(1), force).await,
        "toc" => s.engine.run_toc(&source, req.book_url.as_deref().unwrap_or(""), force).await,
        "content" => s.engine.run_content(&source, req.chapter_url.as_deref().unwrap_or(""), force).await,
        "login" => s.engine.run_login(&source, force).await,
        other => return Err(anyhow!("unknown test kind: {other}").into()),
    };
    Ok(Json(serde_json::to_value(res)?))
}

// ---------------------------------------------------------------------------
// Rule picker: fetch one page raw for the in-app element picker
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct PickerFetchReq {
    pub url: String,
    pub keyword: Option<String>,
    pub headers: Option<std::collections::HashMap<String, String>>,
}

async fn picker_fetch(State(s): State<AppState>, Json(req): Json<PickerFetchReq>) -> ApiResult<Json<Value>> {
    let t0 = std::time::Instant::now();
    let (status, body) = s
        .engine
        .fetch_picker(&req.url, req.keyword.as_deref().unwrap_or(""), req.headers.as_ref())
        .await?;
    Ok(Json(json!({ "ok": true, "status": status, "body": body, "elapsed_ms": t0.elapsed().as_millis() })))
}

// ---------------------------------------------------------------------------
// Link download （解析下载）
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct DownloadPreviewReq {
    pub urls: Vec<String>,
    pub selector: Option<String>,
    pub regex: Option<String>,
}

fn cool18_bbs(url: &str) -> String {
    crate::cool18::parse_cool18_url(url)
        .map(|r| match r {
            crate::cool18::Cool18Ref::Thread { bbs, .. } => bbs,
            crate::cool18::Cool18Ref::Search { bbs, .. } => bbs,
        })
        .unwrap_or_else(|| "bbs4".to_string())
}

fn web_preview_row(url: &str, fetched: crate::download::FetchedPage) -> crate::pixiv::PreviewRow {
    crate::pixiv::PreviewRow {
        url: url.to_string(),
        ok: true,
        title: fetched.page.title.clone(),
        author: String::new(),
        char_count: fetched.page.char_count,
        snippet: crate::download::snippet(&fetched.page.paragraphs),
        paragraphs: fetched.page.paragraphs,
        cached: fetched.cached,
        error: String::new(),
        script: String::new(),
        checked: true,
        pixiv: None,
        pages: Vec::new(),
        page_count: 1,
        cool18: None,
        sis001: None,
    }
}

/// Preview pasted links into file groups (level 1 = file, level 2 =
/// chapters). Pixiv links (series / novel / author page) resolve via
/// the Pixiv plugin into one group per book; plain web links share
/// one group. Duplicate Pixiv chapters across links are dropped.
/// Extraction failures are per-row, not whole-request.
async fn download_preview(
    State(s): State<AppState>,
    Json(req): Json<DownloadPreviewReq>,
) -> ApiResult<Json<Value>> {
    use crate::pixiv::{parse_pixiv_url, PreviewGroup, PreviewRow};
    let urls: Vec<String> = req
        .urls
        .iter()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect();
    if urls.is_empty() || urls.len() > 50 {
        return Err(ApiError::bad_request("urls must contain 1..=50 links"));
    }
    for u in &urls {
        match url::Url::parse(u) {
            Ok(parsed) if parsed.scheme() == "http" || parsed.scheme() == "https" => {}
            _ => return Err(ApiError::bad_request(format!("invalid url: {u}"))),
        }
    }
    let cookie = s
        .db
        .get_setting("pixiv_cookie")
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    crate::scheduler::load_pixiv_interval(&s.db).await;
    let spec = crate::download::ExtractSpec { selector: req.selector, regex: req.regex }.normalized();

    let mut groups: Vec<PreviewGroup> = Vec::new();
    let mut web_urls: Vec<String> = Vec::new();
    for u in &urls {
        if let Some(r) = parse_pixiv_url(u) {
            match crate::pixiv::resolve(&s.engine, &cookie, &r).await {
                Ok(gs) => groups.extend(gs),
                Err(e) => groups.push(PreviewGroup {
                    name: String::new(),
                    rows: vec![PreviewRow::failed(u, e.to_string())],
                }),
            }
        } else if let Some(r) = crate::cool18::parse_cool18_url(u) {
            match crate::cool18::resolve(&s.engine, &r).await {
                Ok(gs) => groups.extend(gs),
                Err(e) => groups.push(PreviewGroup {
                    name: String::new(),
                    rows: vec![PreviewRow::failed(u, e.to_string())],
                }),
            }
        } else if let Some(tid) = crate::sis001::parse_sis001_url(u) {
            match crate::sis001::resolve(&s.engine, &tid).await {
                Ok(gs) => groups.extend(gs),
                Err(e) => groups.push(PreviewGroup {
                    name: String::new(),
                    rows: vec![PreviewRow::failed(u, e.to_string())],
                }),
            }
        } else {
            web_urls.push(u.clone());
        }
    }
    if !web_urls.is_empty() {
        let items: Vec<crate::download::DownloadItem> = web_urls
            .iter()
            .map(|u| crate::download::DownloadItem {
                url: u.clone(),
                title: String::new(),
                pixiv: None,
                cool18: None,
                sis001: None,
            })
            .collect();
        let results =
            crate::download::fetch_many(s.engine.clone(), items, spec, cookie.clone()).await;
        let rows: Vec<PreviewRow> = web_urls
            .iter()
            .zip(results)
            .map(|(url, res)| match res {
                Ok(fetched) => web_preview_row(url, fetched),
                Err(e) => PreviewRow::failed(url, e.to_string()),
            })
            .collect();
        let name = rows
            .iter()
            .find(|r| r.ok && !r.title.is_empty())
            .map(|r| r.title.clone())
            .unwrap_or_default();
        groups.push(PreviewGroup { name, rows });
    }

    // Dedupe Pixiv/cool18 chapters pasted via several links
    // (cross-account 拼书 often overlaps). A duplicate is not just
    // dropped: its checked state merges into the first occurrence,
    // so pasting the same novel with #1 and #2 page hints keeps
    // both pages checked.
    let mut seen: std::collections::HashMap<String, (usize, usize)> = std::collections::HashMap::new();
    let mut dupes = 0usize;
    let mut drop_rows: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
    for gi in 0..groups.len() {
        for ri in 0..groups[gi].rows.len() {
            let key = {
                let r = &groups[gi].rows[ri];
                match (&r.pixiv, &r.cool18, &r.sis001) {
                    (Some(px), _, _) => format!("pixiv:{}", px.novel_id),
                    (None, Some(tid), _) => {
                        format!("cool18:{}:{tid}", cool18_bbs(&r.url))
                    }
                    (None, None, Some(r)) => format!("sis001:{r}"),
                    (None, None, None) => continue,
                }
            };
            match seen.get(&key) {
                None => {
                    seen.insert(key, (gi, ri));
                }
                Some(&(fgi, fri)) => {
                    dupes += 1;
                    drop_rows.insert((gi, ri));
                    let (dup_checked, dup_pages): (bool, Vec<bool>) = {
                        let r = &groups[gi].rows[ri];
                        (r.checked, r.pages.iter().map(|p| p.checked).collect())
                    };
                    let first = &mut groups[fgi].rows[fri];
                    first.checked = first.checked || dup_checked;
                    for (p, dc) in first.pages.iter_mut().zip(dup_pages) {
                        p.checked = p.checked || dc;
                    }
                }
            }
        }
    }
    for (gi, g) in groups.iter_mut().enumerate() {
        let mut ri = 0;
        g.rows.retain(|_| {
            let keep = !drop_rows.contains(&(gi, ri));
            ri += 1;
            keep
        });
    }
    groups.retain(|g| !g.rows.is_empty());
    let mut warnings: Vec<String> = Vec::new();
    if dupes > 0 {
        warnings.push(format!("已去掉 {dupes} 个重复章节"));
    }
    Ok(Json(json!({ "groups": groups, "warnings": warnings })))
}

#[derive(Debug, Deserialize)]
pub struct FetchOneReq {
    pub url: String,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub regex: Option<String>,
    #[serde(default)]
    pub pixiv: Option<crate::pixiv::PixivItem>,
    #[serde(default)]
    pub cool18: Option<String>,
    #[serde(default)]
    pub sis001: Option<String>,
}

/// Lazy-load one preview chapter's full text + page split. Preview
/// lists are metadata-only so they return in seconds; fetching a
/// whole series/author page upfront would run for minutes at the
/// Pixiv throttle pace and die on proxy (Cloudflare) timeouts.
async fn download_fetch_one(
    State(s): State<AppState>,
    Json(req): Json<FetchOneReq>,
) -> ApiResult<Json<Value>> {
    let cookie = s
        .db
        .get_setting("pixiv_cookie")
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    crate::scheduler::load_pixiv_interval(&s.db).await;
    if let Some(px) = &req.pixiv {
        let row = crate::pixiv::fetch_one_row(&s.engine, &cookie, &px.novel_id)
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        return Ok(Json(serde_json::to_value(row).unwrap_or(Value::Null)));
    }
    if let Some(tid) = &req.cool18 {
        let bbs = cool18_bbs(&req.url);
        let row = crate::cool18::fetch_one_row(&s.engine, &bbs, tid)
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        return Ok(Json(serde_json::to_value(row).unwrap_or(Value::Null)));
    }
    if let Some(r) = &req.sis001 {
        let row = crate::sis001::fetch_one_row(&s.engine, r)
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        return Ok(Json(serde_json::to_value(row).unwrap_or(Value::Null)));
    }
    let spec = crate::download::ExtractSpec { selector: req.selector, regex: req.regex }.normalized();
    let item = crate::download::DownloadItem { url: req.url.clone(), title: String::new(), pixiv: None, cool18: None, sis001: None };
    let fetched = crate::download::fetch_and_extract(&s.engine, &item, &spec, &cookie)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let row = web_preview_row(&req.url, fetched);
    Ok(Json(serde_json::to_value(row).unwrap_or(Value::Null)))
}

async fn pixiv_cookie_status(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let configured = s
        .db
        .get_setting("pixiv_cookie")
        .await
        .ok()
        .flatten()
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    crate::scheduler::load_pixiv_interval(&s.db).await;
    let (min_ms, max_ms) = crate::pixiv::interval_ms();
    Ok(Json(json!({
        "configured": configured,
        "interval_min_s": min_ms as f64 / 1000.0,
        "interval_max_s": max_ms as f64 / 1000.0,
    })))
}

#[derive(Debug, Deserialize)]
pub struct PixivCookieReq {
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub interval_min_s: Option<f64>,
    #[serde(default)]
    pub interval_max_s: Option<f64>,
}

/// Store the Pixiv login cookie (PHPSESSID=...) and/or the random
/// request interval range (seconds). Empty cookie clears it; the
/// cookie value is never returned by any endpoint.
async fn pixiv_cookie_set(
    State(s): State<AppState>,
    Json(req): Json<PixivCookieReq>,
) -> ApiResult<Json<Value>> {
    if let Some(cookie) = &req.cookie {
        s.db.set_setting("pixiv_cookie", cookie.trim()).await?;
    }
    if let (Some(min_s), Some(max_s)) = (req.interval_min_s, req.interval_max_s) {
        let min_ms = (min_s.max(0.0) * 1000.0) as u64;
        let max_ms = (max_s.max(0.0) * 1000.0) as u64;
        s.db.set_setting("pixiv_interval_min_ms", &min_ms.to_string()).await?;
        s.db.set_setting("pixiv_interval_max_ms", &max_ms.to_string()).await?;
        crate::pixiv::set_interval(min_ms, max_ms);
    }
    pixiv_cookie_status(State(s)).await
}

/// Queue a download job (crawl queue, type `download`): the worker
/// fetches, writes txt file(s) into the books dir and enqueues scans.
async fn download_create(
    State(s): State<AppState>,
    Json(job): Json<crate::download::DownloadJob>,
) -> ApiResult<Json<Value>> {
    let total = job.total_items();
    if total == 0 || total > 300 {
        return Err(ApiError::bad_request("download must contain 1..=300 chapters"));
    }
    let files = job.normalized_files();
    for item in files.iter().flat_map(|f| f.normalized_sections()).flat_map(|sec| sec.items) {
        match url::Url::parse(item.url.trim()) {
            Ok(parsed) if parsed.scheme() == "http" || parsed.scheme() == "https" => {}
            _ => return Err(ApiError::bad_request(format!("invalid url: {}", item.url))),
        }
    }
    let payload = serde_json::to_string(&job)?;
    let id = s.db.enqueue_task("crawl_tasks", "download", &payload).await?;
    Ok(Json(json!({ "id": id, "status": "pending" })))
}

// ---------------------------------------------------------------------------
// Progress / bookmarks / tags
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ProgressReq {
    pub chapter_idx: i64,
    pub offset: i64,
}

async fn get_progress(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let p = s.db.get_progress(&id).await?;
    Ok(Json(match p {
        Some((c, o)) => json!({ "book_id": id, "chapter_idx": c, "offset": o }),
        None => json!({ "book_id": id, "chapter_idx": 0, "offset": 0 }),
    }))
}

/// Book must exist (no orphan progress/bookmark/tag rows) and the
/// chapter index must be in range.
async fn require_book_chapter(s: &AppState, id: &str, chapter_idx: i64, offset: i64) -> ApiResult<()> {
    let book = s.db.get_book(id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    if chapter_idx < 0 || (book.chapter_count > 0 && chapter_idx >= book.chapter_count) {
        return Err(ApiError::bad_request(format!("chapter_idx {chapter_idx} out of range")));
    }
    if offset < 0 {
        return Err(ApiError::bad_request("offset must be >= 0"));
    }
    Ok(())
}

async fn put_progress(State(s): State<AppState>, Path(id): Path<String>, Json(req): Json<ProgressReq>) -> ApiResult<Json<Value>> {
    require_book_chapter(&s, &id, req.chapter_idx, req.offset).await?;
    s.db.put_progress(&id, req.chapter_idx, req.offset).await?;
    Ok(Json(json!({ "ok": true })))
}

/// Remove a book from 最近阅读: deletes its reading progress row
/// (recent_books joins on reading_progress). The book itself stays in
/// the library; opening it again re-creates progress.
async fn delete_progress(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    s.db.delete_progress(&id).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
pub struct ReadingTimeReq {
    pub seconds: i64,
}

async fn add_reading_time(State(s): State<AppState>, Path(id): Path<String>, Json(req): Json<ReadingTimeReq>) -> ApiResult<Json<Value>> {
    if s.db.get_book(&id).await?.is_none() {
        return Err(ApiError::not_found(format!("book not found: {id}")));
    }
    // Clamp a single report to one hour: a stuck tab must not inflate stats.
    let seconds = req.seconds.clamp(0, 3600);
    s.db.add_reading_seconds(&id, seconds).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn reading_stats(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let stats = s.db.reading_stats().await?;
    Ok(Json(json!(stats)))
}

#[derive(Debug, Deserialize)]
pub struct BookmarkReq {
    pub chapter_idx: i64,
    pub offset: i64,
    pub note: Option<String>,
}

async fn list_bookmarks(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let items = s.db.list_bookmarks(&id).await?;
    Ok(Json(json!({ "items": items, "total": items.len() })))
}

async fn add_bookmark(State(s): State<AppState>, Path(id): Path<String>, Json(req): Json<BookmarkReq>) -> ApiResult<Json<Value>> {
    require_book_chapter(&s, &id, req.chapter_idx, req.offset).await?;
    let note = req.note.as_deref().unwrap_or("");
    if note.chars().count() > 500 {
        return Err(ApiError::bad_request("bookmark note too long (max 500 chars)"));
    }
    let bid = s.db.add_bookmark(&id, req.chapter_idx, req.offset, note).await?;
    Ok(Json(json!({ "id": bid })))
}

async fn delete_bookmark(State(s): State<AppState>, Path((id, bid)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    let ok = s.db.delete_bookmark(&id, &bid).await?;
    Ok(Json(json!({ "ok": ok })))
}

#[derive(Debug, Deserialize)]
pub struct TagReq {
    pub tag: String,
}

async fn list_tags(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let items = s.db.list_tags(&id).await?;
    Ok(Json(json!({ "items": items, "total": items.len() })))
}

async fn add_tag(State(s): State<AppState>, Path(id): Path<String>, Json(req): Json<TagReq>) -> ApiResult<Json<Value>> {
    if s.db.get_book(&id).await?.is_none() {
        return Err(ApiError::not_found(format!("book not found: {id}")));
    }
    let tag = req.tag.trim();
    if tag.is_empty() || tag.chars().count() > 64 {
        return Err(ApiError::bad_request("tag must be 1..=64 chars"));
    }
    s.db.add_tag(&id, tag).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn delete_tag(State(s): State<AppState>, Path((id, tag)): Path<(String, String)>) -> ApiResult<Json<Value>> {
    let ok = s.db.delete_tag(&id, &tag).await?;
    Ok(Json(json!({ "ok": ok })))
}

async fn all_tags(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let items = s.db.all_tags().await?;
    Ok(Json(json!({ "items": items, "total": items.len() })))
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct TaskListQuery {
    #[serde(rename = "type")]
    pub r#type: Option<String>,
    pub status: Option<String>,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
}

impl_pq!(TaskListQuery);

async fn list_tasks(State(s): State<AppState>, Query(q): Query<TaskListQuery>) -> ApiResult<Json<Value>> {
    let (items, total) = match q.r#type.as_deref() {
        Some("scan") => s.db.list_tasks("scan_tasks", q.status.clone(), q.pq().page(), q.pq().page_size()).await?,
        Some("crawl") => s.db.list_tasks("crawl_tasks", q.status.clone(), q.pq().page(), q.pq().page_size()).await?,
        // No type: one UNION ALL query, ordered by created_at and paginated
        // once (db::list_all_tasks). Querying each table with the same page
        // and concatenating returned up to 2*page_size rows on page 1 and
        // each table's own page 2 afterwards.
        _ => s.db.list_all_tasks(q.status.clone(), q.pq().page(), q.pq().page_size()).await?,
    };
    Ok(page_envelope(items, total, q.pq().page(), q.pq().page_size()))
}

#[derive(Debug, Deserialize)]
pub struct ScanReq {
    pub path: Option<String>,
}

async fn trigger_scan(State(s): State<AppState>, body: Option<Json<ScanReq>>) -> ApiResult<Json<Value>> {
    let req = body.map(|Json(r)| r).unwrap_or(ScanReq { path: None });
    // Containment: a scan path must live inside the configured books dir.
    // Without this, POST /api/tasks/scan with an arbitrary path would make
    // the scanner read (and index) any txt/epub file on the host.
    if let Some(p) = &req.path {
        let canon = std::fs::canonicalize(p)
            .map_err(|e| ApiError::not_found(format!("scan path not found or not readable: {p} ({e})")))?;
        let base = std::fs::canonicalize(&s.config.books_dir)
            .map_err(|e| anyhow!("books dir not readable: {} ({e})", s.config.books_dir.display()))?;
        if !canon.starts_with(&base) {
            return Err(anyhow!("scan path must be inside the books dir: {p}").into());
        }
    }
    let payload = serde_json::json!({ "path": req.path }).to_string();
    let id = s.db.enqueue_task("scan_tasks", "scan", &payload).await?;
    Ok(Json(json!({ "id": id, "status": "pending" })))
}

async fn trigger_chapter_check(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let id = s.db.enqueue_task("scan_tasks", "chapter_check", "{}").await?;
    Ok(Json(json!({ "id": id, "status": "pending" })))
}

async fn list_books_with_chapter_issues(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let books = s.db.books_with_chapter_issues().await?;
    Ok(Json(json!({
        "books": books.iter().map(|(id, title, author, n)| json!({
            "id": id, "title": title, "author": author, "issues": n,
        })).collect::<Vec<_>>(),
    })))
}

/// Live per-book check: title-number gaps + empty chapters. The result
/// is stored (so the library-wide list stays current for this book).
async fn check_book_chapters(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let book = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    let titles = s.db.list_chapter_titles(&id).await?;
    let mut issues = crate::chapter_check::detect_gaps(&titles);
    if book.source == "cached" {
        // Sync stat (a few microseconds per file) instead of an async
        // one: the shared helper takes a plain predicate.
        let data_dir = s.config.data_dir.clone();
        let book_id = id.clone();
        issues.extend(crate::chapter_check::empty_file_issues(&titles, |idx| {
            let f = data_dir.join("chapters").join(&book_id).join(format!("{idx}.txt"));
            match std::fs::metadata(&f) {
                Ok(m) => m.len() == 0,
                Err(_) => true, // missing file = missing chapter
            }
        }));
    } else if let Some(path) = book.path.clone() {
        // Local book: parse once, flag chapters with no body text.
        let parsed = tokio::task::spawn_blocking(move || {
            crate::parser::parse_book_file(std::path::Path::new(&path))
        })
        .await??;
        for (i, ch) in parsed.chapters.iter().enumerate() {
            if ch.text.trim().is_empty() {
                let title = titles.get(i).map(|(_, t)| t.clone()).unwrap_or_default();
                issues.push(ChapterIssue {
                    idx: i as i64,
                    title,
                    kind: "empty".into(),
                    detail: "本章没有正文".into(),
                });
            }
        }
    }
    issues.sort_by_key(|i| (i.idx, i.kind.clone()));
    s.db.replace_chapter_issues(&id, &issues).await?;
    Ok(Json(json!({ "issues": issues })))
}

#[derive(Debug, Deserialize)]
pub struct CrawlReq {
    pub source_id: String,
    pub book_url: String,
    pub title: Option<String>,
    pub author: Option<String>,
}

async fn trigger_crawl(State(s): State<AppState>, Json(req): Json<CrawlReq>) -> ApiResult<Json<Value>> {
    let payload = serde_json::json!({
        "source_id": req.source_id, "book_url": req.book_url,
        "title": req.title.unwrap_or_default(), "author": req.author.unwrap_or_default(),
    })
    .to_string();
    let id = s.db.enqueue_task("crawl_tasks", "crawl", &payload).await?;
    Ok(Json(json!({ "id": id, "status": "pending" })))
}

#[derive(Debug, Deserialize)]
pub struct RebuildReq {
    pub pause_crawl: Option<bool>,
    /// Full rebuild: wipe the index and re-index every book. Default
    /// (false) is incremental — only books whose index_version is older
    /// than the current schema are re-indexed.
    pub full: Option<bool>,
}

/// Queue update checks for all due cached books right now (same round the
/// periodic worker runs); returns how many were queued.
async fn trigger_check_updates(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let n = crate::scheduler::enqueue_due_updates(&s.scheduler, s.config.update_check_interval_secs as i64, 50).await?;
    Ok(Json(json!({ "queued": n })))
}

/// Queue an update check for one cached book.
async fn trigger_check_update(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let book = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    if book.source != "cached" {
        return Err(anyhow!("only cached books can be checked for updates").into());
    }
    let payload = serde_json::json!({ "book_id": id }).to_string();
    let task_id = s.db.enqueue_task("crawl_tasks", "check_update", &payload).await?;
    s.db.mark_update_checked(&id).await?;
    Ok(Json(json!({ "id": task_id, "status": "pending" })))
}

#[derive(Debug, Deserialize)]
pub struct ChangeSourceReq {
    pub source_id: String,
    pub book_url: Option<String>,
}

/// Queue a source switch for a cached book. Without book_url the worker
/// searches the new source by title and takes the first hit.
async fn trigger_change_source(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ChangeSourceReq>,
) -> ApiResult<Json<Value>> {
    let book = s.db.get_book(&id).await?.ok_or_else(|| ApiError::not_found(format!("book not found: {id}")))?;
    if book.source != "cached" {
        return Err(anyhow!("only cached books can change source").into());
    }
    if s.db.get_source_raw(&req.source_id).await?.is_none() {
        return Err(ApiError::not_found(format!("source not found: {}", req.source_id)));
    }
    let payload = serde_json::json!({
        "book_id": id, "source_id": req.source_id, "book_url": req.book_url.unwrap_or_default(),
    })
    .to_string();
    let task_id = s.db.enqueue_task("crawl_tasks", "change_source", &payload).await?;
    Ok(Json(json!({ "id": task_id, "status": "pending" })))
}

async fn trigger_rebuild_index(State(s): State<AppState>, body: Option<Json<RebuildReq>>) -> ApiResult<Json<Value>> {
    let req = body.map(|Json(r)| r).unwrap_or(RebuildReq { pause_crawl: None, full: None });
    let pause = req.pause_crawl.unwrap_or(true);
    let full = req.full.unwrap_or(false);
    let payload = serde_json::json!({ "pause_crawl": pause, "full": full }).to_string();
    let id = s.db.enqueue_task("scan_tasks", "rebuild_index", &payload).await?;
    Ok(Json(json!({ "id": id, "status": "pending", "pause_crawl": pause, "full": full })))
}

async fn find_task_table(s: &AppState, id: &str) -> ApiResult<Option<&'static str>> {
    for table in ["scan_tasks", "crawl_tasks"] {
        let id_owned = id.to_string();
        let found: bool = s
            .db
            .call_db(move |c| {
                let n: i64 = c.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE id=?1"),
                    rusqlite::params![id_owned],
                    |r| r.get(0),
                )?;
                Ok(n > 0)
            })
            .await?;
        if found {
            return Ok(Some(table));
        }
    }
    Ok(None)
}

/// Shared body of retry / pause / resume: find the task's table, set the
/// status. (Retry and resume both set "pending" — the bodies were
/// identical except for the status word.)
async fn set_task_status_handler(s: &AppState, id: &str, status: &'static str, allowed_from: &[&str], verb: &str) -> ApiResult<Json<Value>> {
    let table = find_task_table(s, id).await?.ok_or_else(|| ApiError::not_found(format!("task not found: {id}")))?;
    // Guard the transition: pausing/retrying a running task used to
    // be silently overwritten by finish_task (retry lost), and
    // resuming a done task re-ran it. Running => 409.
    let id_owned = id.to_string();
    let current: Option<String> = s.db.call_db(move |c| {
        use rusqlite::OptionalExtension;
        c.query_row(&format!("SELECT status FROM {table} WHERE id=?1"), rusqlite::params![id_owned], |r| r.get(0)).optional()
    }).await?;
    let current = current.ok_or_else(|| ApiError::not_found(format!("task not found: {id}")))?;
    if !allowed_from.contains(&current.as_str()) {
        return Err(ApiError::conflict(format!("cannot {verb} a task in status {current}")));
    }
    s.db.set_task_status(table, id, status).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn retry_task(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    set_task_status_handler(&s, &id, "pending", &["failed", "paused", "done"], "retry").await
}

async fn pause_task(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    set_task_status_handler(&s, &id, "paused", &["pending", "failed"], "pause").await
}

async fn resume_task(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    set_task_status_handler(&s, &id, "pending", &["paused"], "resume").await
}

async fn task_stats(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let scan = s.db.task_counts("scan_tasks").await?;
    let crawl = s.db.task_counts("crawl_tasks").await?;
    let (cache_rows, cache_bytes) = s.db.cache_stats().await?;
    Ok(Json(json!({
        "crawl_paused": s.scheduler.crawl_paused(),
        "scan_tasks": scan,
        "crawl_tasks": crawl,
        "cache": { "rows": cache_rows, "bytes": cache_bytes },
        "breakers": s.engine.breaker.snapshot(),
        "buckets": s.engine.buckets.snapshot(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chapter_cache_hit_miss_and_mtime_invalidation() {
        let cache = ChapterCache::new(2);
        assert!(cache.get("b1", 100).is_none());
        cache.put("b1".to_string(), 100, Arc::new(vec!["c1".to_string(), "c2".to_string()]));
        assert_eq!(cache.get("b1", 100).unwrap().len(), 2);
        // Same book, different mtime (file changed) -> miss, entry dropped.
        assert!(cache.get("b1", 101).is_none());
        assert!(cache.get("b1", 100).is_none());
    }

    #[test]
    fn chapter_cache_evicts_least_recently_used() {
        let cache = ChapterCache::new(2);
        cache.put("b1".to_string(), 1, Arc::new(vec!["x".to_string()]));
        cache.put("b2".to_string(), 1, Arc::new(vec!["x".to_string()]));
        // Touch b1 so b2 becomes the least recently used.
        assert!(cache.get("b1", 1).is_some());
        cache.put("b3".to_string(), 1, Arc::new(vec!["x".to_string()]));
        assert!(cache.get("b1", 1).is_some());
        assert!(cache.get("b2", 1).is_none());
        assert!(cache.get("b3", 1).is_some());
    }
}
