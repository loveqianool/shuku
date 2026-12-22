//! SQLite layer (tokio-rusqlite, single background connection).
//! Stores metadata / tasks / sources / cache / progress only — never body text.

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio_rusqlite::Connection;
use tracing::warn;

use crate::chapter_check::ChapterIssue;

pub const MIGRATION_SQL: &str = include_str!("../../migrations/001_init.sql");

/// Drop redundant indexes (see 002_drop_redundant_indexes.sql). Runs on
/// every migrate: 001 used to create them, and deleting the lines from
/// 001 alone would not remove them from databases that already have them.
pub const MIGRATION_002_SQL: &str = include_str!("../../migrations/002_drop_redundant_indexes.sql");

/// Full books column list, in row_book order.
const BOOK_COLS: &str = "id,title,author,path,source_url,source,mtime,size,index_version,status,chapter_count,created_at,updated_at,source_id,has_update,last_update_check,cover_mime";

/// Shared upsert for a book row (18 columns: the 17 in BOOK_COLS plus
/// title_pinyin). `upsert_book` and `upsert_books_batch` must stay in sync
/// — a column added in one place and missed in the other silently
/// misaligns the params.
const UPSERT_BOOK_SQL: &str = "INSERT INTO books(id,title,author,path,source_url,source,mtime,size,index_version,status,chapter_count,created_at,updated_at,source_id,has_update,last_update_check,cover_mime,title_pinyin) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18) ON CONFLICT(id) DO UPDATE SET title=excluded.title,author=excluded.author,path=excluded.path,source_url=excluded.source_url,source=excluded.source,mtime=excluded.mtime,size=excluded.size,index_version=excluded.index_version,status=excluded.status,chapter_count=excluded.chapter_count,updated_at=excluded.updated_at,source_id=excluded.source_id,has_update=excluded.has_update,last_update_check=excluded.last_update_check,cover_mime=excluded.cover_mime,title_pinyin=excluded.title_pinyin";

#[derive(Debug, Clone)]
pub struct Database {
    conn: Connection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub title: String,
    pub author: String,
    pub books: Vec<BookRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadingStats {
    pub total_books: i64,
    pub reading_books: i64,
    pub finished_books: i64,
    pub total_seconds: i64,
    pub active_days: i64,
    /// (month "YYYY-MM", finished count), newest first, up to 12 months.
    pub finished_by_month: Vec<(String, i64)>,
    /// (id, title, author, finished_at unix ts), newest first.
    pub recent_finished: Vec<(String, String, String, i64)>,
    /// (id, title, author, seconds), most time first.
    pub top_books_by_time: Vec<(String, String, String, i64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookRow {
    pub id: String,
    pub title: String,
    pub author: String,
    pub path: Option<String>,
    pub source_url: Option<String>,
    pub source: String,
    pub mtime: i64,
    pub size: i64,
    pub index_version: i64,
    pub status: String,
    pub chapter_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    /// Book-source id (bookSourceUrl) the cached book was crawled from.
    /// Empty for local books. Needed to re-fetch the TOC for update checks.
    #[serde(default)]
    pub source_id: String,
    /// True when an update check found new chapters the user has not seen
    /// yet (cleared when the chapter list is opened).
    #[serde(default)]
    pub has_update: bool,
    /// Unix seconds of the last update check (cached books only).
    #[serde(default)]
    pub last_update_check: i64,
    /// Cover image MIME type ("" = none). Bytes live in data/covers/<id>.
    #[serde(default)]
    pub cover_mime: String,
}

impl BookRow {
    /// A freshly scanned local book (defaults: source "local", status
    /// "ok", no source id / update flag / cover).
    #[allow(clippy::too_many_arguments)]
    pub fn local(
        id: String,
        title: String,
        author: String,
        path: String,
        mtime: i64,
        size: i64,
        index_version: i64,
        chapter_count: i64,
        now: i64,
        cover_mime: String,
    ) -> Self {
        Self {
            id,
            title,
            author,
            path: Some(path),
            source_url: None,
            source: "local".into(),
            mtime,
            size,
            index_version,
            status: "ok".into(),
            chapter_count,
            created_at: now,
            updated_at: now,
            source_id: String::new(),
            has_update: false,
            last_update_check: 0,
            cover_mime,
        }
    }

    /// A book whose file failed to parse: kept as a visible "broken" row
    /// so the next scan can retry it, never indexed (index_version 0).
    pub fn broken(id: String, title: String, path: String, mtime: i64, size: i64, now: i64) -> Self {
        Self {
            id,
            title,
            author: String::new(),
            path: Some(path),
            source_url: None,
            source: "local".into(),
            mtime,
            size,
            index_version: 0,
            status: "broken".into(),
            chapter_count: 0,
            created_at: now,
            updated_at: now,
            source_id: String::new(),
            has_update: false,
            last_update_check: 0,
            cover_mime: String::new(),
        }
    }
}

/// A book with its last-read position, for the 最近阅读 list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentBook {
    #[serde(flatten)]
    pub book: BookRow,
    /// Unix seconds of the last open (reading_progress.updated_at).
    pub last_read_at: i64,
    /// 0-based chapter index last read.
    pub last_chapter_idx: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChapterRow {
    pub book_id: String,
    pub idx: i64,
    pub title: String,
    /// Chapter text length in chars (0 = unknown); weights the
    /// reader's whole-book progress slider.
    #[serde(default)]
    pub char_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRow {
    pub id: String,
    pub r#type: String,
    pub status: String,
    pub payload: String,
    pub attempts: i64,
    pub next_retry_at: i64,
    pub error: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Success summary (e.g. "scan done: 3 new/updated"); empty until done.
    pub result: String,
}

impl Database {
    pub async fn open(path: &Path) -> Result<Self> {
        // Rename 2026-11-11 (legado-server -> shuku): the database file was
        // legado.db. On first open, move it to shuku.db so existing
        // deployments keep their data; a fresh install just creates shuku.db.
        if path.file_name().map(|n| n == "shuku.db").unwrap_or(false) {
            let old = path.with_file_name("legado.db");
            if !path.exists() && old.exists() {
                std::fs::rename(&old, path)?;
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .await
            .with_context(|| format!("open sqlite {}", path.display()))?;
        let db = Self { conn };
        db.migrate().await?;
        Ok(db)
    }

    #[cfg(test)]
    pub async fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().await?;
        let db = Self { conn };
        db.migrate().await?;
        Ok(db)
    }

    async fn migrate(&self) -> Result<()> {
        let sql = MIGRATION_SQL.to_string();
        self.call_db(move |c| {
                c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-64000; PRAGMA busy_timeout=5000; PRAGMA temp_store=MEMORY;")?;
                c.execute_batch(&sql)?;
                // A task still 'running' at open belonged to a worker
                // that died with the previous process; claim_task never
                // reclaims 'running', so reset to pending or it is a
                // permanent zombie in the tasks UI.
                c.execute_batch(
                    "UPDATE scan_tasks SET status='pending', next_retry_at=0 WHERE status='running';\
                     UPDATE crawl_tasks SET status='pending', next_retry_at=0 WHERE status='running'",
                )?;
                // 002: drop indexes that duplicate UNIQUE constraints.
                c.execute_batch(MIGRATION_002_SQL)?;
                // Indexes for hot paths (idempotent; old DBs pick them up).
                // Task claim: both workers poll every 3s on (status,
                // next_retry_at, created_at); without these it is a full
                // table scan + sort each time, and history rows are never
                // deleted so the cost grows with uptime.
                c.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_scan_tasks_claim ON scan_tasks(status, next_retry_at, created_at)",
                )?;
                c.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_crawl_tasks_claim ON crawl_tasks(status, next_retry_at, created_at)",
                )?;
                c.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_sources_order ON sources(custom_order, name)",
                )?;
                // Cache prune deletes oldest-first by fetched_at.
                c.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_source_cache_fetched ON source_cache(fetched_at)",
                )?;
                // Reading time accumulated by the reader (seconds per book).
                c.execute_batch(
                    "CREATE TABLE IF NOT EXISTS reading_seconds (
                        book_id    TEXT PRIMARY KEY REFERENCES books(id) ON DELETE CASCADE,
                        seconds    INTEGER NOT NULL DEFAULT 0,
                        updated_at INTEGER NOT NULL DEFAULT 0
                    )",
                )?;
                // Chapter-issue scan results (missing / scrambled chapters).
                c.execute_batch(
                    "CREATE TABLE IF NOT EXISTS chapter_issues (
                        book_id    TEXT NOT NULL REFERENCES books(id) ON DELETE CASCADE,
                        idx        INTEGER NOT NULL,
                        kind       TEXT NOT NULL,
                        detail     TEXT NOT NULL DEFAULT '',
                        checked_at INTEGER NOT NULL DEFAULT 0,
                        PRIMARY KEY (book_id, idx, kind)
                    )",
                )?;
                c.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_chapter_issues_book ON chapter_issues(book_id)",
                )?;
                // Key-value settings (e.g. Pixiv login cookie).
                c.execute_batch(
                    "CREATE TABLE IF NOT EXISTS settings (
                        key   TEXT PRIMARY KEY,
                        value TEXT NOT NULL
                    )",
                )?;
                // Rename books.cover -> books.cover_mime (keeps the MIME
                // type data). Idempotent: only when the old column exists
                // and the new one does not; runs before the ALTER loop
                // below so a fresh DB gets cover_mime directly.
                // One pragma read for both columns (was two COUNT queries).
                let mut stmt = c.prepare(
                    "SELECT name FROM pragma_table_info('books') WHERE name IN ('cover', 'cover_mime')",
                )?;
                let cols: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);
                let has_cover = cols.iter().any(|n| n == "cover");
                let has_cover_mime = cols.iter().any(|n| n == "cover_mime");
                if has_cover && !has_cover_mime {
                    c.execute_batch("ALTER TABLE books RENAME COLUMN cover TO cover_mime")?;
                }
                // v2 columns (idempotent: only ADD when missing, so old
                // databases pick them up without a version table).
                for (table, col, ddl) in [
                    ("books", "source_id", "TEXT NOT NULL DEFAULT ''"),
                    ("books", "has_update", "INTEGER NOT NULL DEFAULT 0"),
                    ("books", "last_update_check", "INTEGER NOT NULL DEFAULT 0"),
                    ("books", "cover_mime", "TEXT NOT NULL DEFAULT ''"),
                    ("books", "title_pinyin", "TEXT NOT NULL DEFAULT ''"),
                    ("sources", "health", "TEXT NOT NULL DEFAULT 'unknown'"),
                    ("sources", "health_error", "TEXT NOT NULL DEFAULT ''"),
                    ("sources", "subscription_url", "TEXT NOT NULL DEFAULT ''"),
                    ("sources", "subscription_updated_at", "INTEGER NOT NULL DEFAULT 0"),
                    ("scan_tasks", "result", "TEXT NOT NULL DEFAULT ''"),
                    ("crawl_tasks", "result", "TEXT NOT NULL DEFAULT ''"),
                    ("chapters", "char_count", "INTEGER NOT NULL DEFAULT 0"),
                ] {
                    let exists: bool = c
                        .query_row(
                            &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name='{col}'"),
                            [],
                            |r| r.get::<_, i64>(0),
                        )
                        .map(|n| n > 0)?;
                    if !exists {
                        c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {ddl}"))?;
                    }
                }
                // Update/health checks filter on source + last_update_check.
                // Must run AFTER the ALTER loop above: last_update_check is
                // added there, so creating this index earlier fails on a
                // fresh DB with "no such column".
                c.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_books_source_lastcheck ON books(source, last_update_check)",
                )?;
                // Backfill title_pinyin for any rows missing it. Runs on
                // every migrate (not only when the column is first added):
                // a previous backfill that failed mid-way would otherwise
                // leave the column present with rows permanently missing
                // pinyin. In batches of 1000 rows per transaction: the old
                // code loaded every missing row into one Vec and computed
                // pinyin inside a single write transaction, so a big
                // library upgrade held the write lock for the whole
                // backfill. Each batch re-queries — updated rows drop out
                // of the WHERE clause — so the loop ends when none remain.
                // Pinyin is computed before the transaction opens.
                //
                // Only IS NULL rows are selected, never `title_pinyin = ''`:
                // a non-Chinese title legitimately has empty pinyin, so
                // `= ''` re-selects those rows forever — the UPDATE writes
                // '' back and the loop never ends (bricked startup on the
                // deployed box: migrate spun at 100% CPU, server never
                // listened). The column is NOT NULL DEFAULT '', so in
                // practice this matches nothing — upsert already fills
                // pinyin — but the guard stays for any NULL that slips in.
                const BACKFILL_BATCH: i64 = 1000;
                loop {
                    let rows: Vec<(String, String)> = {
                        let mut stmt = c.prepare(
                            "SELECT id, title FROM books WHERE title_pinyin IS NULL LIMIT ?1",
                        )?;
                        let rows = stmt
                            .query_map(params![BACKFILL_BATCH], |r| {
                                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                            })?
                            .collect::<Result<Vec<_>, _>>()?;
                        rows
                    };
                    if rows.is_empty() {
                        break;
                    }
                    let filled: Vec<(String, String)> = rows
                        .into_iter()
                        .map(|(id, title)| (id, crate::search::pinyin_text(&title)))
                        .collect();
                    let tx = c.transaction()?;
                    for (id, py) in &filled {
                        tx.execute(
                            "UPDATE books SET title_pinyin = ?1 WHERE id = ?2",
                            params![py, id],
                        )?;
                    }
                    tx.commit()?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Run a blocking closure on the DB thread, converting tokio-rusqlite
    /// errors to anyhow.
    pub async fn call_db<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut rusqlite::Connection) -> rusqlite::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.conn.call(f).await.map_err(|e| anyhow!("db: {e}"))
    }

    // ---------- books ----------
    pub async fn get_book(&self, id: &str) -> Result<Option<BookRow>> {
        let id = id.to_string();
        self.call_db(move |c| {
                let row = c
                    .query_row(
                    &format!("SELECT {BOOK_COLS} FROM books WHERE id=?1"),
                        params![id],
                        row_book,
                    )
                    .optional()?;
                Ok(row)
            })
            .await
    }

    #[cfg(test)]
    pub async fn get_book_by_path(&self, path: &str) -> Result<Option<BookRow>> {
        let path = path.to_string();
        self.call_db(move |c| {
                let row = c
                    .query_row(
                    &format!("SELECT {BOOK_COLS} FROM books WHERE path=?1"),
                        params![path],
                        row_book,
                    )
                    .optional()?;
                Ok(row)
            })
            .await
    }

    pub async fn list_books(
        &self,
        q: Option<String>,
        author: Option<String>,
        tag: Option<String>,
        sort: &str,
        page: i64,
        page_size: i64,
    ) -> Result<(Vec<BookRow>, i64)> {
        let order = book_list_order(sort);
        let (q, author, tag) = (q.unwrap_or_default(), author.unwrap_or_default(), tag.unwrap_or_default());
        let offset = (page.max(1) - 1) * page_size.max(1);
        let limit = page_size.max(1);
        self.call_db(move |c| {
                let (where_sql, args) = book_list_filter(&q, &[], &author, &tag);
                book_list_query(c, &where_sql, &args, &order, limit, offset)
            })
            .await
    }

    /// Books whose ids are in `ids` (from a tantivy `search_book_ids`
    /// call), with the same author / tag filters, sort and pagination as
    /// `list_books`. Used when the library list has a `q` filter: matching
    /// is done by tantivy (jieba + pinyin), not by SQLite `instr`.
    pub async fn list_books_by_ids(
        &self,
        ids: Vec<u64>,
        author: Option<String>,
        tag: Option<String>,
        sort: &str,
        page: i64,
        page_size: i64,
    ) -> Result<(Vec<BookRow>, i64)> {
        let order = book_list_order(sort);
        let (author, tag) = (author.unwrap_or_default(), tag.unwrap_or_default());
        let offset = (page.max(1) - 1) * page_size.max(1);
        let limit = page_size.max(1);
        // Book ids are TEXT in SQLite; bind them as strings.
        let id_strs: Vec<String> = ids.iter().map(|n| n.to_string()).collect();
        self.call_db(move |c| {
                if id_strs.is_empty() {
                    return Ok((vec![], 0));
                }
                let (where_sql, args) = book_list_filter("", &id_strs, &author, &tag);
                book_list_query(c, &where_sql, &args, &order, limit, offset)
            })
            .await
    }

    pub async fn upsert_book(&self, b: &BookRow) -> Result<()> {
        let b = b.clone();
        self.call_db(move |c| exec_upsert_book(c, &b)).await
    }

    /// Publish a whole scan batch in ONE SQLite transaction: one commit
    /// instead of one per book. With WAL (synchronous=NORMAL) every
    /// commit is an fsync, and a 200-book scan was spending most of its
    /// wall time on 400 fsyncs (upsert + chapters each), not on parsing
    /// or indexing. `chapters` is (book_id, titles) per book.
    pub async fn upsert_books_batch(
        &self,
        books: Vec<BookRow>,
        chapters: Vec<(String, Vec<(String, i64)>)>,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
            let tx = c.transaction()?;
            for b in &books {
                exec_upsert_book(&tx, b)?;
            }
            for (book_id, titles) in &chapters {
                replace_chapters_tx(&tx, book_id, titles, now)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn mark_book_status(&self, id: &str, status: &str) -> Result<()> {
        let (id, status) = (id.to_string(), status.to_string());
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute("UPDATE books SET status=?1, updated_at=?2 WHERE id=?3", params![status, now, id])?;
                Ok(())
            })
            .await
    }

    /// Bump one book's `index_version` (after re-indexing it, so the next
    /// incremental rebuild skips it).
    pub async fn set_book_index_version(&self, id: &str, version: i64) -> Result<()> {
        let id = id.to_string();
        self.call_db(move |c| {
                c.execute("UPDATE books SET index_version=?1 WHERE id=?2", params![version, id])?;
                Ok(())
            })
            .await
    }

    /// Cached books whose update check is due (last check older than
    /// `older_than`, oldest first). Only books that remember their source.
    pub async fn due_update_books(&self, older_than: i64, limit: i64) -> Result<Vec<BookRow>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare(&format!(
                    "SELECT {BOOK_COLS} FROM books WHERE source='cached' AND source_id<>'' AND source_url IS NOT NULL AND last_update_check<?1 ORDER BY last_update_check ASC LIMIT ?2"
                ))?;
                let rows = stmt
                    .query_map(params![older_than, limit], row_book)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Record that an update check was (or is being) run for this book, so
    /// the periodic worker does not enqueue it again until the next round.
    pub async fn mark_update_checked(&self, id: &str) -> Result<()> {
        let id = id.to_string();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute("UPDATE books SET last_update_check=?1 WHERE id=?2", params![now, id])?;
                Ok(())
            })
            .await
    }

    /// Set/clear the "has unseen new chapters" flag.
    pub async fn set_has_update(&self, id: &str, has: bool) -> Result<()> {
        let id = id.to_string();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute("UPDATE books SET has_update=?1, updated_at=?2 WHERE id=?3", params![has, now, id])?;
                Ok(())
            })
            .await
    }

    /// (id, path, mtime, size, index_version, status), newest first so
    /// the scanner keeps the freshest row when a path has duplicates.
    pub async fn all_book_paths(&self) -> Result<Vec<(String, String, i64, i64, i64, String)>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT id, path, mtime, size, index_version, status FROM books WHERE source='local' AND path IS NOT NULL ORDER BY updated_at DESC")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?, r.get::<_, String>(5)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// All cached (network) books, for re-indexing from chapter files.
    pub async fn cached_books(&self) -> Result<Vec<(String, String, String, i64)>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT id, title, author, index_version FROM books WHERE source='cached'")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Reset index_version for local books (used by rebuild-index so the
    /// incremental scanner picks them up again).
    pub async fn reset_index_versions(&self) -> Result<()> {
        self.call_db(move |c| {
                c.execute("UPDATE books SET index_version=0 WHERE source='local'", [])?;
                Ok(())
            })
            .await
    }

    // ---------- chapters ----------
    pub async fn replace_chapters(&self, book_id: &str, titles: &[(String, i64)]) -> Result<()> {
        let book_id = book_id.to_string();
        let titles = titles.to_vec();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                let tx = c.transaction()?;
                replace_chapters_tx(&tx, &book_id, &titles, now)?;
                tx.commit()?;
                Ok(())
            })
            .await
    }

    pub async fn list_chapters(&self, book_id: &str, page: i64, page_size: i64) -> Result<(Vec<ChapterRow>, i64)> {
        let book_id = book_id.to_string();
        let offset = (page.max(1) - 1) * page_size.max(1);
        let limit = page_size.max(1);
        self.call_db(move |c| {
                let total: i64 = c.query_row("SELECT COUNT(*) FROM chapters WHERE book_id=?1", params![book_id], |r| r.get(0))?;
                let mut stmt = c.prepare("SELECT book_id, idx, title, char_count FROM chapters WHERE book_id=?1 ORDER BY idx LIMIT ?2 OFFSET ?3")?;
                let rows = stmt
                    .query_map(params![book_id, limit, offset], |r| {
                        Ok(ChapterRow { book_id: r.get(0)?, idx: r.get(1)?, title: r.get(2)?, char_count: r.get(3)? })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((rows, total))
            })
            .await
    }

    pub async fn get_chapter_title(&self, book_id: &str, idx: i64) -> Result<Option<String>> {
        let book_id = book_id.to_string();
        self.call_db(move |c| {
                let row = c
                    .query_row("SELECT title FROM chapters WHERE book_id=?1 AND idx=?2", params![book_id, idx], |r| r.get::<_, String>(0))
                    .optional()?;
                Ok(row)
            })
            .await
    }

    // ---------- sources ----------
    pub async fn list_sources(&self) -> Result<Vec<serde_json::Value>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT raw_json FROM sources ORDER BY custom_order ASC, name ASC")?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = vec![];
                for raw in rows {
                    match serde_json::from_str::<serde_json::Value>(&raw) {
                        Ok(v) => out.push(v),
                        // A corrupt row must not kill the whole list, but
                        // it must not silently become an empty source either.
                        Err(e) => {
                            warn!("list_sources: bad raw_json, using empty object: {e}");
                            out.push(serde_json::json!({}));
                        }
                    }
                }
                Ok(out)
            })
            .await
    }

    /// Sources with their health + subscription columns inlined (one
    /// SELECT): the API list used to issue two extra queries per source
    /// (`source_health` + `get_source_subscription`), but those five
    /// columns live on the sources row already. The raw_json values are
    /// the source definitions; the extra columns are the live state the
    /// list UI shows.
    pub async fn list_sources_with_meta(&self) -> Result<Vec<serde_json::Value>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare(
                    "SELECT raw_json, health, health_error, last_check_time, subscription_url, subscription_updated_at FROM sources ORDER BY custom_order ASC, name ASC",
                )?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = vec![];
                for (raw, health, error, checked, sub_url, _sub_updated) in rows {
                    let mut v: serde_json::Value = match serde_json::from_str(&raw) {
                        Ok(v) => v,
                        Err(e) => {
                            warn!("list_sources: bad raw_json, using empty object: {e}");
                            serde_json::json!({})
                        }
                    };
                    v["health"] = serde_json::json!(health);
                    v["healthError"] = serde_json::json!(error);
                    v["lastCheckTime"] = serde_json::json!(checked);
                    if !sub_url.is_empty() {
                        v["subscriptionUrl"] = serde_json::json!(sub_url);
                    }
                    out.push(v);
                }
                Ok(out)
            })
            .await
    }

    pub async fn get_source_raw(&self, id: &str) -> Result<Option<String>> {
        let id = id.to_string();
        self.call_db(move |c| {
                let row = c
                    .query_row("SELECT raw_json FROM sources WHERE id=?1", params![id], |r| r.get::<_, String>(0))
                    .optional()?;
                Ok(row)
            })
            .await
    }

    pub async fn upsert_source(&self, raw: &serde_json::Value) -> Result<String> {
        let raw = raw.clone();
        self.call_db(move |c| {
                let id = raw
                    .get("bookSourceUrl")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let get_s = |k: &str| raw.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                let get_i = |k: &str| raw.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
                let get_rule = |k: &str| match raw.get(k) {
                    Some(v) if v.is_string() => v.as_str().unwrap().to_string(),
                    Some(v) => serde_json::to_string(v).unwrap_or_default(),
                    None => String::new(),
                };
                let now = chrono::Utc::now().timestamp();
                c.execute(
                    "INSERT INTO sources(id,name,url,group_name,source_type,search_url,explore_url,book_url_pattern,rule_search,rule_explore,rule_book_info,rule_toc,rule_content,js_lib,enabled,weight,last_check_time,custom_order,raw_json,created_at,updated_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                     ON CONFLICT(id) DO UPDATE SET name=excluded.name,url=excluded.url,group_name=excluded.group_name,source_type=excluded.source_type,search_url=excluded.search_url,explore_url=excluded.explore_url,book_url_pattern=excluded.book_url_pattern,rule_search=excluded.rule_search,rule_explore=excluded.rule_explore,rule_book_info=excluded.rule_book_info,rule_toc=excluded.rule_toc,rule_content=excluded.rule_content,js_lib=excluded.js_lib,enabled=excluded.enabled,weight=excluded.weight,last_check_time=excluded.last_check_time,custom_order=excluded.custom_order,raw_json=excluded.raw_json,updated_at=excluded.updated_at",
                    params![
                        id,
                        get_s("bookSourceName"),
                        get_s("bookSourceUrl"),
                        get_s("bookSourceGroup"),
                        get_i("bookSourceType"),
                        get_s("searchUrl"),
                        get_s("exploreUrl"),
                        get_s("bookUrlPattern"),
                        get_rule("ruleSearch"),
                        get_rule("ruleExplore"),
                        get_rule("ruleBookInfo"),
                        get_rule("ruleToc"),
                        get_rule("ruleContent"),
                        get_s("jsLib"),
                        if raw.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true) { 1 } else { 0 },
                        get_i("weight"),
                        get_i("lastCheckTime"),
                        get_i("customOrder"),
                        serde_json::to_string(&raw).unwrap_or_default(),
                        now,
                        now,
                    ],
                )?;
                Ok(id)
            })
            .await
    }

    pub async fn delete_source(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.call_db(move |c| {
                let n = c.execute("DELETE FROM sources WHERE id=?1", params![id])?;
                Ok(n > 0)
            })
            .await
    }


    /// (idx, title) for one book, in chapter order.
    pub async fn list_chapter_titles(&self, book_id: &str) -> Result<Vec<(i64, String)>> {
        let book_id = book_id.to_string();
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT idx, title FROM chapters WHERE book_id=?1 ORDER BY idx")?;
                let rows = stmt
                    .query_map(params![book_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Replace a book's stored chapter issues with a fresh check result.
    pub async fn replace_chapter_issues(&self, book_id: &str, issues: &[ChapterIssue]) -> Result<()> {
        let book_id = book_id.to_string();
        let issues = issues.to_vec();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                // Single transaction (like replace_chapters): a DELETE
                // followed by per-row INSERTs without one would lose the
                // old issue records if an INSERT failed midway.
                let tx = c.transaction()?;
                tx.execute("DELETE FROM chapter_issues WHERE book_id=?1", params![book_id])?;
                for iss in &issues {
                    tx.execute(
                        "INSERT INTO chapter_issues(book_id,idx,kind,detail,checked_at) VALUES(?1,?2,?3,?4,?5)",
                        params![book_id, iss.idx, iss.kind, iss.detail, now],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await
    }

    /// A book's stored chapter issues (from the last check).
    /// Test-only read-back for the replace round-trip test; production
    /// lists books via `books_with_chapter_issues` and checks live.
    #[cfg(test)]
    pub async fn list_chapter_issues(&self, book_id: &str) -> Result<Vec<ChapterIssue>> {
        let book_id = book_id.to_string();
        self.call_db(move |c| {
                let mut stmt = c.prepare(
                    "SELECT idx, kind, detail FROM chapter_issues WHERE book_id=?1 ORDER BY idx",
                )?;
                let rows = stmt
                    .query_map(params![book_id], |r| {
                        Ok(ChapterIssue {
                            idx: r.get::<_, i64>(0)?,
                            title: String::new(),
                            kind: r.get::<_, String>(1)?,
                            detail: r.get::<_, String>(2)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Books with stored issues: (id, title, author, issue count).
    pub async fn books_with_chapter_issues(&self) -> Result<Vec<(String, String, String, i64)>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare(
                    "SELECT b.id, b.title, b.author, COUNT(*) FROM chapter_issues i \
                     JOIN books b ON b.id = i.book_id \
                     GROUP BY b.id ORDER BY COUNT(*) DESC, b.title ASC",
                )?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Search suggestions: books whose title or author contains `q`
    /// (substring, not full-text). Title matches rank before author
    /// matches. Used by the search box dropdown; the full search is
    /// still tantivy (and covers pinyin).
    /// (author, book count), most books first. Empty authors are skipped.
    pub async fn list_authors(&self) -> Result<Vec<(String, i64)>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare(
                    "SELECT author, COUNT(*) FROM books WHERE author <> '' GROUP BY author ORDER BY COUNT(*) DESC, author ASC",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Books by one author (exact match), title order.
    pub async fn books_by_author(&self, author: &str) -> Result<Vec<BookRow>> {
        let author = author.to_string();
        self.call_db(move |c| {
                let mut stmt = c.prepare(&format!(
                    "SELECT {BOOK_COLS} FROM books WHERE author=?1 ORDER BY title ASC"
                ))?;
                let rows = stmt
                    .query_map(params![author], row_book)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Delete a book. Chapters/bookmarks/progress/tags go with it via
    /// `ON DELETE CASCADE` (foreign_keys is ON). Files and the search
    /// index are the caller's job.
    pub async fn delete_book(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.call_db(move |c| {
                let n = c.execute("DELETE FROM books WHERE id=?1", params![id])?;
                Ok(n > 0)
            })
            .await
    }

    /// Point a book row at a renamed file (id stays: progress,
    /// bookmarks and tags keep working; the scanner matches by path).
    pub async fn update_book_path_title(&self, id: &str, path: &str, title: &str) -> Result<()> {
        let (id, path, title) = (id.to_string(), path.to_string(), title.to_string());
        let pinyin = crate::search::pinyin_text(&title);
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
            c.execute(
                "UPDATE books SET path=?1, title=?2, title_pinyin=?3, updated_at=?4 WHERE id=?5",
                params![path, title, pinyin, now, id],
            )?;
            Ok(())
        })
        .await
    }

    /// Delete other rows pointing at the same path (a watcher scan can
    /// race a rename and publish the renamed file under a fresh id).
    /// Returns the deleted ids for index cleanup.
    pub async fn delete_books_by_path_except(&self, path: &str, keep_id: &str) -> Result<Vec<String>> {
        let (path, keep_id) = (path.to_string(), keep_id.to_string());
        self.call_db(move |c| {
            let mut stmt = c.prepare("SELECT id FROM books WHERE path=?1 AND id<>?2")?;
            let ids: Vec<String> = stmt
                .query_map(params![path, keep_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for id in &ids {
                c.execute("DELETE FROM books WHERE id=?1", params![id])?;
            }
            Ok(ids)
        })
        .await
    }

    /// Groups of books sharing the exact same title + author, each with
    /// more than one book. Groups are ordered by title; within a group
    /// the most complete copy (most chapters, then largest size) comes
    /// first, so the frontend can default-keep it.
    pub async fn duplicate_groups(&self) -> Result<Vec<DuplicateGroup>> {
        self.call_db(move |c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {BOOK_COLS} FROM books WHERE (title, author) IN \
                 (SELECT title, author FROM books GROUP BY title, author HAVING COUNT(*) > 1) \
                 ORDER BY title ASC, author ASC, chapter_count DESC, size DESC, id ASC"
            ))?;
            let rows = stmt
                .query_map([], row_book)?
                .collect::<Result<Vec<_>, _>>()?;
            let mut groups: Vec<DuplicateGroup> = Vec::new();
            for b in rows {
                match groups.last_mut() {
                    Some(g) if g.title == b.title && g.author == b.author => g.books.push(b),
                    _ => groups.push(DuplicateGroup { title: b.title.clone(), author: b.author.clone(), books: vec![b] }),
                }
            }
            Ok(groups)
        })
        .await
    }

    /// (id, raw_json, enabled) for every source, for the health worker.
    pub async fn list_sources_full(&self) -> Result<Vec<(String, String, bool)>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT id, raw_json, enabled FROM sources ORDER BY custom_order ASC, name ASC")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Health probe result for one source (health, error, last_check_time).
    pub async fn source_health(&self, id: &str) -> Result<Option<(String, String, i64)>> {
        let id = id.to_string();
        self.call_db(move |c| {
                let row = c
                    .query_row(
                        "SELECT health, health_error, last_check_time FROM sources WHERE id=?1",
                        params![id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
                    )
                    .optional()?;
                Ok(row)
            })
            .await
    }

    /// Record a health probe result (also refreshes last_check_time).
    pub async fn set_source_health(&self, id: &str, health: &str, error: &str) -> Result<()> {
        let (id, health, error) = (id.to_string(), health.to_string(), error.to_string());
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute(
                    "UPDATE sources SET health=?1, health_error=?2, last_check_time=?3 WHERE id=?4",
                    params![health, error, now, id],
                )?;
                Ok(())
            })
            .await
    }

    /// Distinct subscription URLs across all sources (for periodic refresh).
    pub async fn list_subscriptions(&self) -> Result<Vec<String>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT DISTINCT subscription_url FROM sources WHERE subscription_url<>''")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Record that a source came from (or was refreshed by) a subscription URL.
    pub async fn set_source_subscription(&self, id: &str, url: &str) -> Result<()> {
        let (id, url) = (id.to_string(), url.to_string());
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute(
                    "UPDATE sources SET subscription_url=?1, subscription_updated_at=?2 WHERE id=?3",
                    params![url, now, id],
                )?;
                Ok(())
            })
            .await
    }

    /// (subscription_url, subscription_updated_at) for one source.
    pub async fn get_source_subscription(&self, id: &str) -> Result<Option<(String, i64)>> {
        let id = id.to_string();
        self.call_db(move |c| {
                let row = c
                    .query_row(
                        "SELECT subscription_url, subscription_updated_at FROM sources WHERE id=?1",
                        params![id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                    )
                    .optional()?;
                Ok(row)
            })
            .await
    }

    // ---------- source_cache ----------
    #[cfg(test)]
    pub async fn cache_get(&self, url_hash: &str, now: i64) -> Result<Option<(String, String)>> {
        let url_hash = url_hash.to_string();
        self.call_db(move |c| {
                let row = c
                    .query_row(
                        "SELECT url, body FROM source_cache WHERE url_hash=?1 AND fetched_at + ttl_seconds > ?2",
                        params![url_hash, now],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()?;
                Ok(row)
            })
            .await
    }

    pub async fn cache_put(&self, url_hash: &str, url: &str, kind: &str, body: &str, ttl_seconds: i64) -> Result<()> {
        let (url_hash, url, kind, body) = (url_hash.to_string(), url.to_string(), kind.to_string(), body.to_string());
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute(
                    "INSERT INTO source_cache(url_hash,url,kind,body,fetched_at,ttl_seconds) VALUES(?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(url_hash) DO UPDATE SET url=excluded.url,kind=excluded.kind,body=excluded.body,fetched_at=excluded.fetched_at,ttl_seconds=excluded.ttl_seconds",
                    params![url_hash, url, kind, body, now, ttl_seconds],
                )?;
                Ok(())
            })
            .await
    }

    /// (rows, total body bytes) currently in source_cache.
    pub async fn cache_stats(&self) -> Result<(i64, i64)> {
        self.call_db(move |c| {
                c.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(body AS BLOB))), 0) FROM source_cache",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )
            })
            .await
    }

    /// Delete expired rows, then enforce the row/byte caps by dropping
    /// the oldest rows first. Returns (deleted_expired, deleted_overflow).
    pub async fn prune_source_cache(&self, max_rows: i64, max_bytes: i64) -> Result<(i64, i64)> {
        self.call_db(move |c| {
                let now = chrono::Utc::now().timestamp();
                let expired = c.execute(
                    "DELETE FROM source_cache WHERE fetched_at + ttl_seconds <= ?1",
                    params![now],
                )? as i64;
                let cache_size = |c: &rusqlite::Connection| -> rusqlite::Result<(i64, i64)> {
                    c.query_row(
                        "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(body AS BLOB))), 0) FROM source_cache",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                };
                let overflow = prune_until_below_cap(
                    c,
                    |c| {
                        let (rows, bytes) = cache_size(c)?;
                        Ok(rows > max_rows || bytes > max_bytes)
                    },
                    |c| {
                        let (rows, bytes) = cache_size(c)?;
                        // Delete only the excess rows. When only the byte
                        // cap is over, estimate the count from the average
                        // body size (the loop re-checks and corrects).
                        let n = if rows > max_rows {
                            rows - max_rows
                        } else {
                            let avg = (bytes / rows).max(1);
                            ((bytes - max_bytes) / avg).max(1)
                        };
                        Ok(c.execute(
                            "DELETE FROM source_cache WHERE id IN \
                             (SELECT id FROM source_cache ORDER BY fetched_at ASC, id ASC LIMIT ?1)",
                            params![n],
                        )? as i64)
                    },
                )?;
                Ok((expired, overflow))
            })
            .await
    }

    /// Delete old task history (scan_tasks + crawl_tasks), oldest first.
    /// Only terminal tasks (`done`/`failed`) are ever deleted: `pending` and
    /// `running` tasks are kept even when old or over the cap, so a stuck
    /// queue is never silently "fixed" by deleting live work.
    /// 1. Time-based: delete terminal tasks older than `retention_days`.
    /// 2. Count-based: while the total across both tables exceeds `max_rows`,
    ///    delete the oldest terminal tasks in batches.
    /// Returns (expired_by_age, deleted_over_cap).
    pub async fn prune_tasks(&self, retention_days: i64, max_rows: i64) -> Result<(i64, i64)> {
        self.call_db(move |c| {
                let now = chrono::Utc::now().timestamp();
                let cutoff = now - retention_days.max(0) * 86_400;
                let mut expired = 0i64;
                for table in ["scan_tasks", "crawl_tasks"] {
                    expired += c.execute(
                        &format!("DELETE FROM {table} WHERE status IN ('done','failed') AND created_at < ?1"),
                        params![cutoff],
                    )? as i64;
                }
                let overflow = prune_until_below_cap(
                    c,
                    |c| {
                        let total: i64 = c.query_row(
                            "SELECT (SELECT COUNT(*) FROM scan_tasks) + (SELECT COUNT(*) FROM crawl_tasks)",
                            [],
                            |r| r.get(0),
                        )?;
                        Ok(total > max_rows)
                    },
                    |c| {
                        // Find which table holds the oldest terminal task, and
                        // delete a batch from it (oldest first). The loop
                        // re-checks, so the split across tables stays fair.
                        let oldest: Option<(String, i64)> = c
                            .query_row(
                                "SELECT t, m FROM (\
                                   SELECT 'scan_tasks' AS t, MIN(created_at) AS m FROM scan_tasks WHERE status IN ('done','failed') \
                                   UNION ALL \
                                   SELECT 'crawl_tasks', MIN(created_at) FROM crawl_tasks WHERE status IN ('done','failed')) \
                                 WHERE m IS NOT NULL ORDER BY m ASC LIMIT 1",
                                [],
                                |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?)),
                            )
                            .ok()
                            .and_then(|(t, m)| m.map(|v| (t, v)));
                        let Some((table, _)) = oldest else {
                            return Ok(0); // No terminal tasks left to prune.
                        };
                        Ok(c.execute(
                            &format!(
                                "DELETE FROM {table} WHERE id IN \
                                 (SELECT id FROM {table} WHERE status IN ('done','failed') \
                                  ORDER BY created_at ASC, id ASC LIMIT 500)"
                            ),
                            [],
                        )? as i64)
                    },
                )?;
                Ok((expired, overflow))
            })
            .await
    }

    // ---------- settings ----------

    pub async fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let key = key.to_string();
        self.call_db(move |c| {
            Ok(c.query_row("SELECT value FROM settings WHERE key=?1", params![key], |r| r.get(0))
                .optional()?)
        })
        .await
    }

    /// Empty value deletes the setting.
    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let (key, value) = (key.to_string(), value.to_string());
        self.call_db(move |c| {
            if value.trim().is_empty() {
                c.execute("DELETE FROM settings WHERE key=?1", params![key])?;
            } else {
                c.execute(
                    "INSERT INTO settings(key,value) VALUES(?1,?2)
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![key, value],
                )?;
            }
            Ok(())
        })
        .await
    }

    // ---------- tasks ----------
    pub async fn enqueue_task(&self, table: &str, r#type: &str, payload: &str) -> Result<String> {
        let (table, r#type, payload) = (table.to_string(), r#type.to_string(), payload.to_string());
        let id = uuid::Uuid::new_v4().to_string();
        let id2 = id.clone();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                let sql = format!(
                    "INSERT INTO {table}(id,type,status,payload,attempts,next_retry_at,error,created_at,updated_at) VALUES(?1,?2,'pending',?3,0,0,'',?4,?5)"
                );
                c.execute(&sql, params![id2, r#type, payload, now, now])?;
                Ok(())
            })
            .await?;
        Ok(id)
    }

    /// Atomically claim one pending task whose retry time has come.
    /// Also claims `failed` tasks whose backoff has expired: `finish_task`
    /// leaves failures as `failed` (so the UI can show them), and the
    /// backoff in `next_retry_at` is the retry schedule — without this,
    /// a failed task could never be picked up again.
    pub async fn claim_task(&self, table: &str) -> Result<Option<TaskRow>> {
        let table = table.to_string();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                let row: Option<TaskRow> = c
                    .query_row(
                        &format!("SELECT id,type,status,payload,attempts,next_retry_at,error,created_at,updated_at,result FROM {table} WHERE status IN ('pending','failed') AND next_retry_at<=?1 ORDER BY created_at ASC LIMIT 1"),
                        params![now],
                        row_task,
                    )
                    .optional()?;
                if let Some(t) = &row {
                    // The UPDATE is guarded by the same status set the
                    // SELECT used; if another worker claimed the row first
                    // it affects 0 rows — report "nothing claimed" instead
                    // of returning a row we do not own.
                    let n = c.execute(
                        &format!("UPDATE {table} SET status='running', updated_at=?1 WHERE id=?2 AND status IN ('pending','failed')"),
                        params![now, t.id],
                    )?;
                    if n != 1 {
                        return Ok(None);
                    }
                }
                Ok(row)
            })
            .await
    }

    /// Finish a task: on success `msg` is the human summary stored in
    /// Live progress note for a running task (shown in the tasks UI).
    pub async fn set_task_progress(&self, table: &str, id: &str, msg: &str) -> Result<()> {
        let (table, id, msg) = (table.to_string(), id.to_string(), msg.to_string());
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
            c.execute(
                &format!("UPDATE {table} SET result=?1, updated_at=?2 WHERE id=?3"),
                params![msg, now, id],
            )?;
            Ok(())
        })
        .await
    }

    /// `result` (shown in the tasks UI); on failure it is the error.
    pub async fn finish_task(&self, table: &str, id: &str, ok: bool, msg: &str) -> Result<()> {
        let (table, id, msg) = (table.to_string(), id.to_string(), msg.to_string());
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                if ok {
                    c.execute(
                        &format!("UPDATE {table} SET status='done', error='', result=?1, updated_at=?2 WHERE id=?3"),
                        params![msg, now, id],
                    )?;
                } else {
                    // A missing row has no attempts (backoff 60s); a real
                    // DB error must propagate instead of silently picking
                    // the same default.
                    let attempts: i64 = c
                        .query_row(&format!("SELECT attempts FROM {table} WHERE id=?1"), params![id], |r| r.get(0))
                        .optional()?
                        .unwrap_or(0);
                    // Cap retries: a poison task (permanently failing
                    // source) must not loop forever. Past the cap it
                    // stays 'failed' with a retry time that never
                    // arrives; manual retry resets attempts (below).
                    const MAX_ATTEMPTS: i64 = 10;
                    let backoff = if attempts + 1 >= MAX_ATTEMPTS {
                        i64::MAX / 2
                    } else {
                        60 * 2_i64.pow(attempts.min(6) as u32)
                    };
                    c.execute(
                        &format!("UPDATE {table} SET status='failed', attempts=attempts+1, next_retry_at=?1, error=?2, updated_at=?3 WHERE id=?4"),
                        params![now.saturating_add(backoff), msg, now, id],
                    )?;
                }
                Ok(())
            })
            .await
    }

    pub async fn set_task_status(&self, table: &str, id: &str, status: &str) -> Result<bool> {
        let (table, id, status) = (table.to_string(), id.to_string(), status.to_string());
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                // Resetting to `pending` (manual retry / resume) also clears
                // the backoff: otherwise the task would sit until
                // `next_retry_at` (up to 64 min) even though the user just
                // asked for an immediate retry.
                let n = if status == "pending" {
                    c.execute(
                        &format!("UPDATE {table} SET status=?1, next_retry_at=0, attempts=0, updated_at=?2 WHERE id=?3"),
                        params![status, now, id],
                    )?
                } else {
                    c.execute(
                        &format!("UPDATE {table} SET status=?1, updated_at=?2 WHERE id=?3"),
                        params![status, now, id],
                    )?
                };
                Ok(n > 0)
            })
            .await
    }

    pub async fn list_tasks(&self, table: &str, status: Option<String>, page: i64, page_size: i64) -> Result<(Vec<TaskRow>, i64)> {
        let table = table.to_string();
        let offset = (page.max(1) - 1) * page_size.max(1);
        let limit = page_size.max(1);
        self.call_db(move |c| {
                let (where_sql, args): (String, Vec<String>) = match &status {
                    Some(s) if !s.is_empty() => ("WHERE status=?1".to_string(), vec![s.clone()]),
                    _ => ("".to_string(), vec![]),
                };
                let total: i64 = c.query_row(
                    &format!("SELECT COUNT(*) FROM {table} {where_sql}"),
                    rusqlite::params_from_iter(args.iter()),
                    |r| r.get(0),
                )?;
                let mut stmt = c.prepare(&format!(
                    "SELECT id,type,status,payload,attempts,next_retry_at,error,created_at,updated_at,result FROM {table} {where_sql} ORDER BY created_at DESC LIMIT {limit} OFFSET {offset}"
                ))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), row_task)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((rows, total))
            })
            .await
    }

    /// Both task tables merged, ordered by created_at, paginated once.
    /// The old API path queried each table with the same page and
    /// concatenated the results, so page 1 could return up to 2*page_size
    /// rows and page 2 was each table's own page 2 (wrong order, wrong
    /// total). A single UNION ALL with an outer LIMIT/OFFSET is the fix.
    pub async fn list_all_tasks(&self, status: Option<String>, page: i64, page_size: i64) -> Result<(Vec<TaskRow>, i64)> {
        let offset = (page.max(1) - 1) * page_size.max(1);
        let limit = page_size.max(1);
        self.call_db(move |c| {
                let (where_sql, args): (String, Vec<String>) = match &status {
                    Some(s) if !s.is_empty() => ("WHERE status=?1".to_string(), vec![s.clone()]),
                    _ => ("".to_string(), vec![]),
                };
                let total: i64 = c.query_row(
                    &format!(
                        "SELECT (SELECT COUNT(*) FROM scan_tasks {where_sql}) + (SELECT COUNT(*) FROM crawl_tasks {where_sql})"
                    ),
                    rusqlite::params_from_iter(args.iter()),
                    |r| r.get(0),
                )?;
                let mut stmt = c.prepare(&format!(
                    "SELECT id,type,status,payload,attempts,next_retry_at,error,created_at,updated_at,result FROM (SELECT id,type,status,payload,attempts,next_retry_at,error,created_at,updated_at,result FROM scan_tasks {where_sql} UNION ALL SELECT id,type,status,payload,attempts,next_retry_at,error,created_at,updated_at,result FROM crawl_tasks {where_sql}) ORDER BY created_at DESC LIMIT {limit} OFFSET {offset}"
                ))?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), row_task)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((rows, total))
            })
            .await
    }

    pub async fn task_counts(&self, table: &str) -> Result<Vec<(String, i64)>> {
        let table = table.to_string();
        self.call_db(move |c| {
                let mut stmt = c.prepare(&format!("SELECT status, COUNT(*) FROM {table} GROUP BY status"))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    // ---------- progress / bookmarks / tags ----------
    pub async fn get_progress(&self, book_id: &str) -> Result<Option<(i64, i64)>> {
        let book_id = book_id.to_string();
        self.call_db(move |c| {
                let row = c
                    .query_row(
                        "SELECT chapter_idx, offset FROM reading_progress WHERE book_id=?1",
                        params![book_id],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                    )
                    .optional()?;
                Ok(row)
            })
            .await
    }

    pub async fn put_progress(&self, book_id: &str, chapter_idx: i64, offset: i64) -> Result<()> {
        let book_id = book_id.to_string();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute(
                    "INSERT INTO reading_progress(book_id,chapter_idx,offset,updated_at) VALUES(?1,?2,?3,?4)
                     ON CONFLICT(book_id) DO UPDATE SET chapter_idx=excluded.chapter_idx,offset=excluded.offset,updated_at=excluded.updated_at",
                    params![book_id, chapter_idx, offset, now],
                )?;
                Ok(())
            })
            .await
    }

    /// Delete a book's reading progress. That is what removes it from
    /// the 最近阅读 list (recent_books joins on reading_progress), and
    /// it also forgets the reading position; the book itself stays in
    /// the library, and opening it again re-creates progress.
    pub async fn delete_progress(&self, book_id: &str) -> Result<()> {
        let book_id = book_id.to_string();
        self.call_db(move |c| {
                c.execute("DELETE FROM reading_progress WHERE book_id=?1", params![book_id])?;
                Ok(())
            })
            .await
    }

    /// The most recently opened books, for the 最近阅读 list: one row
    /// per book (reading_progress has book_id as PRIMARY KEY), newest
    /// first. Opening a book writes progress (see Reader loadChapter),
    /// so updated_at is the last-opened time.
    pub async fn recent_books(&self, limit: i64) -> Result<Vec<RecentBook>> {
        let limit = limit.clamp(1, 200);
        self.call_db(move |c| {
                let cols = BOOK_COLS
                    .split(',')
                    .map(|col| format!("b.{col}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "SELECT {cols}, rp.updated_at, rp.chapter_idx FROM books b \
                     JOIN reading_progress rp ON rp.book_id = b.id \
                     ORDER BY rp.updated_at DESC LIMIT ?1"
                );
                let mut stmt = c.prepare(&sql)?;
                // The two appended columns sit right after the BOOK_COLS
                // columns: derive the offset instead of hard-coding 17/18
                // (adding a column to BOOK_COLS used to silently shift them).
                let base = BOOK_COLS.split(',').count();
                let rows = stmt
                    .query_map(params![limit], |r| {
                        let book = row_book(r)?;
                        Ok(RecentBook {
                            book,
                            last_read_at: r.get(base)?,
                            last_chapter_idx: r.get(base + 1)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Add seconds to a book's accumulated reading time (called by the
    /// reader with small deltas). Non-positive deltas are ignored.
    pub async fn add_reading_seconds(&self, book_id: &str, seconds: i64) -> Result<()> {
        if seconds <= 0 {
            return Ok(());
        }
        let book_id = book_id.to_string();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute(
                    "INSERT INTO reading_seconds(book_id,seconds,updated_at) VALUES(?1,?2,?3)
                     ON CONFLICT(book_id) DO UPDATE SET seconds=reading_seconds.seconds+excluded.seconds,updated_at=excluded.updated_at",
                    params![book_id, seconds, now],
                )?;
                Ok(())
            })
            .await
    }

    /// Aggregate reading stats. "Finished" = progress reached the last
    /// chapter (chapter_idx >= chapter_count - 1); its updated_at is the
    /// finish time. Reading time only exists for sessions the reader
    /// actually reported, so total_seconds is a lower bound.
    pub async fn reading_stats(&self) -> Result<ReadingStats> {
        self.call_db(move |c| {
            let total_books: i64 = c.query_row("SELECT COUNT(*) FROM books", [], |r| r.get(0))?;
            let reading_books: i64 = c.query_row("SELECT COUNT(*) FROM reading_progress", [], |r| r.get(0))?;
            let finished_sql = "FROM reading_progress p JOIN books b ON b.id = p.book_id \
                                WHERE b.chapter_count > 0 AND p.chapter_idx >= b.chapter_count - 1";
            let finished_books: i64 = c.query_row(&format!("SELECT COUNT(*) {finished_sql}"), [], |r| r.get(0))?;
            let total_seconds: i64 = c.query_row("SELECT COALESCE(SUM(seconds), 0) FROM reading_seconds", [], |r| r.get(0))?;
            let active_days: i64 = c.query_row(
                "SELECT COUNT(DISTINCT date(updated_at, 'unixepoch')) FROM reading_progress",
                [], |r| r.get(0),
            )?;
            let mut stmt = c.prepare(&format!(
                "SELECT strftime('%Y-%m', p.updated_at, 'unixepoch'), COUNT(*) {finished_sql} \
                 GROUP BY 1 ORDER BY 1 DESC LIMIT 12"
            ))?;
            let finished_by_month = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut stmt = c.prepare(&format!(
                "SELECT b.id, b.title, b.author, p.updated_at {finished_sql} \
                 ORDER BY p.updated_at DESC LIMIT 10"
            ))?;
            let recent_finished = stmt.query_map([], |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?,
            )))?.collect::<Result<Vec<_>, _>>()?;
            let mut stmt = c.prepare(
                "SELECT b.id, b.title, b.author, s.seconds FROM reading_seconds s \
                 JOIN books b ON b.id = s.book_id ORDER BY s.seconds DESC LIMIT 10",
            )?;
            let top_books_by_time = stmt.query_map([], |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?,
            )))?.collect::<Result<Vec<_>, _>>()?;
            Ok(ReadingStats {
                total_books, reading_books, finished_books, total_seconds, active_days,
                finished_by_month, recent_finished, top_books_by_time,
            })
        })
        .await
    }

    pub async fn list_bookmarks(&self, book_id: &str) -> Result<Vec<serde_json::Value>> {
        let book_id = book_id.to_string();
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT id, chapter_idx, offset, note, created_at FROM bookmarks WHERE book_id=?1 ORDER BY chapter_idx, offset")?;
                let rows = stmt
                    .query_map(params![book_id], |r| {
                        Ok(serde_json::json!({
                            "id": r.get::<_, String>(0)?,
                            "book_id": book_id,
                            "chapter_idx": r.get::<_, i64>(1)?,
                            "offset": r.get::<_, i64>(2)?,
                            "note": r.get::<_, String>(3)?,
                            "created_at": r.get::<_, i64>(4)?,
                        }))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    pub async fn add_bookmark(&self, book_id: &str, chapter_idx: i64, offset: i64, note: &str) -> Result<String> {
        let (book_id, note) = (book_id.to_string(), note.to_string());
        let id = uuid::Uuid::new_v4().to_string();
        let id2 = id.clone();
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute(
                    "INSERT INTO bookmarks(id,book_id,chapter_idx,offset,note,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![id2, book_id, chapter_idx, offset, note, now],
                )?;
                Ok(())
            })
            .await?;
        Ok(id)
    }

    pub async fn delete_bookmark(&self, book_id: &str, id: &str) -> Result<bool> {
        let (book_id, id) = (book_id.to_string(), id.to_string());
        self.call_db(move |c| {
                // Scoped to the book from the route: the old code ignored
                // the book id and deleted by bookmark id alone.
                let n = c.execute("DELETE FROM bookmarks WHERE id=?1 AND book_id=?2", params![id, book_id])?;
                Ok(n > 0)
            })
            .await
    }

    pub async fn list_tags(&self, book_id: &str) -> Result<Vec<String>> {
        let book_id = book_id.to_string();
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT tag FROM tags WHERE book_id=?1 ORDER BY tag")?;
                let rows = stmt
                    .query_map(params![book_id], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    pub async fn add_tag(&self, book_id: &str, tag: &str) -> Result<()> {
        let (book_id, tag) = (book_id.to_string(), tag.to_string());
        let now = chrono::Utc::now().timestamp();
        self.call_db(move |c| {
                c.execute(
                    "INSERT OR IGNORE INTO tags(book_id,tag,created_at) VALUES(?1,?2,?3)",
                    params![book_id, tag, now],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn delete_tag(&self, book_id: &str, tag: &str) -> Result<bool> {
        let (book_id, tag) = (book_id.to_string(), tag.to_string());
        self.call_db(move |c| {
                let n = c.execute("DELETE FROM tags WHERE book_id=?1 AND tag=?2", params![book_id, tag])?;
                Ok(n > 0)
            })
            .await
    }

    pub async fn all_tags(&self) -> Result<Vec<String>> {
        self.call_db(move |c| {
                let mut stmt = c.prepare("SELECT DISTINCT tag FROM tags ORDER BY tag")?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }
}

fn book_list_order(sort: &str) -> String {
    match sort {
        "title" => "title COLLATE NOCASE ASC",
        "author" => "author COLLATE NOCASE ASC",
        _ => "updated_at DESC",
    }
    .to_string()
}

/// Shared WHERE builder for `list_books` / `list_books_by_ids`, in arg
/// order: id filter, then q, author, tag. `ids` is the tantivy id filter
/// (empty = no id filter); `q` is the SQLite instr/pinyin filter.
fn book_list_filter(q: &str, ids: &[String], author: &str, tag: &str) -> (String, Vec<String>) {
    let mut where_sql = String::from("1=1");
    let mut args: Vec<String> = vec![];
    if !ids.is_empty() {
        let placeholders: Vec<String> = (1..=ids.len()).map(|i| format!("?{i}")).collect();
        where_sql.push_str(&format!(" AND id IN ({})", placeholders.join(",")));
        args.extend(ids.iter().cloned());
    }
    if !q.is_empty() {
        // NOTE: title/author filtering here is metadata filtering, NOT
        // full-text search (full-text search is tantivy only).
        // Exact-substring metadata filter on title, plus pinyin: the
        // title's pinyin (syllables + concatenated + initials prefixes,
        // see search::pinyin_text) lets "wlcl" match 武林沉沦. Use
        // `instr` (not LIKE) to stay out of the LIKE-search ban;
        // `lower()` makes pinyin matching case-insensitive.
        let n = args.len() + 1;
        where_sql.push_str(&format!(" AND (instr(title, ?{n}) > 0 OR instr(title_pinyin, lower(?{n})) > 0)"));
        args.push(q.to_string());
    }
    if !author.is_empty() {
        where_sql.push_str(&format!(" AND instr(author, ?{}) > 0", args.len() + 1));
        args.push(author.to_string());
    }
    if !tag.is_empty() {
        // Parameterised like q/author: the old code interpolated the tag
        // with manual ''-escaping, which was correct but is the only user
        // input spliced into SQL in the whole codebase — one place to
        // keep in sync.
        let n = args.len() + 1;
        args.push(tag.to_string());
        where_sql.push_str(&format!(" AND id IN (SELECT book_id FROM tags WHERE tag = ?{n})"));
    }
    (where_sql, args)
}

/// Shared count + paged list for `list_books` / `list_books_by_ids`.
fn book_list_query(
    c: &rusqlite::Connection,
    where_sql: &str,
    args: &[String],
    order: &str,
    limit: i64,
    offset: i64,
) -> rusqlite::Result<(Vec<BookRow>, i64)> {
    let total_sql = format!("SELECT COUNT(*) FROM books WHERE {where_sql}");
    let total: i64 = c.query_row(&total_sql, rusqlite::params_from_iter(args.iter()), |r| r.get(0))?;
    let list_sql = format!(
        "SELECT {BOOK_COLS} FROM books WHERE {where_sql} ORDER BY {order} LIMIT {limit} OFFSET {offset}"
    );
    let mut stmt = c.prepare(&list_sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args.iter()), row_book)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok((rows, total))
}

/// Execute the shared 18-column upsert for one row (used by
/// `upsert_book` and `upsert_books_batch` so the column list and the
/// params can never drift apart — the old code repeated the 18 params
/// verbatim in both places).
fn exec_upsert_book(c: &rusqlite::Connection, b: &BookRow) -> rusqlite::Result<()> {
    c.execute(
        UPSERT_BOOK_SQL,
        params![b.id, b.title, b.author, b.path, b.source_url, b.source, b.mtime, b.size, b.index_version, b.status, b.chapter_count, b.created_at, b.updated_at, b.source_id, b.has_update, b.last_update_check, b.cover_mime, crate::search::pinyin_text(&b.title)],
    )?;
    Ok(())
}

/// Delete + re-insert one book's chapter titles inside `tx` (shared by
/// `replace_chapters` and `upsert_books_batch`).
fn replace_chapters_tx(
    tx: &rusqlite::Transaction,
    book_id: &str,
    titles: &[(String, i64)],
    now: i64,
) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM chapters WHERE book_id=?1", params![book_id])?;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO chapters(book_id, idx, title, char_count, created_at) VALUES(?1,?2,?3,?4,?5)",
    )?;
    for (i, (t, chars)) in titles.iter().enumerate() {
        stmt.execute(params![book_id, i as i64, t, chars, now])?;
    }
    Ok(())
}

/// Run `delete_batch` repeatedly until `over_cap` is false (or a batch
/// deletes nothing). Shared by `prune_source_cache` and `prune_tasks`:
/// both are "delete the oldest rows in batches until below the cap".
/// Returns the total rows deleted.
fn prune_until_below_cap(
    c: &rusqlite::Connection,
    over_cap: impl Fn(&rusqlite::Connection) -> rusqlite::Result<bool>,
    delete_batch: impl Fn(&rusqlite::Connection) -> rusqlite::Result<i64>,
) -> rusqlite::Result<i64> {
    let mut deleted = 0i64;
    loop {
        if !over_cap(c)? {
            break;
        }
        let n = delete_batch(c)?;
        deleted += n;
        if n == 0 {
            break;
        }
    }
    Ok(deleted)
}

fn row_book(r: &rusqlite::Row) -> rusqlite::Result<BookRow> {
    Ok(BookRow {
        id: r.get(0)?,
        title: r.get(1)?,
        author: r.get(2)?,
        path: r.get(3)?,
        source_url: r.get(4)?,
        source: r.get(5)?,
        mtime: r.get(6)?,
        size: r.get(7)?,
        index_version: r.get(8)?,
        status: r.get(9)?,
        chapter_count: r.get(10)?,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        source_id: r.get(13)?,
        has_update: r.get(14)?,
        last_update_check: r.get(15)?,
        cover_mime: r.get(16)?,
    })
}

fn row_task(r: &rusqlite::Row) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        id: r.get(0)?,
        r#type: r.get(1)?,
        status: r.get(2)?,
        payload: r.get(3)?,
        attempts: r.get(4)?,
        next_retry_at: r.get(5)?,
        error: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
        result: r.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_create_nine_tables() {
        let db = Database::open_in_memory().await.unwrap();
        let tables: Vec<String> = db
            .call_db(|c| {
                let mut stmt = c.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .unwrap();
        for t in ["books", "chapters", "sources", "source_cache", "scan_tasks", "crawl_tasks", "bookmarks", "reading_progress", "tags"] {
            assert!(tables.iter().any(|x| x == t), "missing table {t}");
        }
    }

    #[tokio::test]
    async fn prune_tasks_works_when_one_table_has_no_terminal_tasks() {
        let db = Database::open_in_memory().await.unwrap();
        // scan_tasks: no terminal rows (MIN is NULL); crawl_tasks: 600
        // done rows over a cap of 10. The NULL must not stop pruning.
        let now = chrono::Utc::now().timestamp();
        db.call_db(move |c| {
            for i in 0..600 {
                c.execute(
                    "INSERT INTO crawl_tasks(id,type,status,payload,attempts,next_retry_at,error,created_at,updated_at) VALUES(?1,'crawl','done','{}',0,0,'',?2,?2)",
                    params![format!("t{i}"), now - 600 + i],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
        let (_, overflow) = db.prune_tasks(3650, 10).await.unwrap();
        assert!(overflow >= 590, "overflow={overflow}");
    }

    #[tokio::test]
    async fn failed_task_stops_retrying_after_max_attempts() {
        let db = Database::open_in_memory().await.unwrap();
        let id = db.enqueue_task("crawl_tasks", "crawl", "{}").await.unwrap();
        for _ in 0..12 {
            let claimed = db.claim_task("crawl_tasks").await.unwrap();
            if claimed.is_none() {
                break;
            }
            db.finish_task("crawl_tasks", &id, false, "boom").await.unwrap();
            // Fast-forward the backoff so the next claim can happen.
            db.call_db(|c| {
                c.execute("UPDATE crawl_tasks SET next_retry_at=0 WHERE next_retry_at < 100000000000", [])?;
                Ok(())
            })
            .await
            .unwrap();
        }
        assert!(db.claim_task("crawl_tasks").await.unwrap().is_none(), "poison task must stop");
        // Manual retry revives it with attempts reset.
        db.set_task_status("crawl_tasks", &id, "pending").await.unwrap();
        assert!(db.claim_task("crawl_tasks").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn migrate_resets_zombie_running_tasks() {
        let db = Database::open_in_memory().await.unwrap();
        let id = db.enqueue_task("scan_tasks", "scan", "{}").await.unwrap();
        db.set_task_status("scan_tasks", &id, "running").await.unwrap();
        db.migrate().await.unwrap();
        let claimed = db.claim_task("scan_tasks").await.unwrap();
        assert_eq!(claimed.map(|t| t.id), Some(id));
    }

    #[tokio::test]
    async fn migrate_drops_redundant_indexes() {
        let db = Database::open_in_memory().await.unwrap();
        // Simulate an old database: recreate the two indexes that
        // duplicate UNIQUE constraints, run the 002 drop, check they
        // are gone while the UNIQUEs still work.
        db.call_db(|c| {
            c.execute_batch("CREATE INDEX idx_cache_hash ON source_cache(url_hash)")?;
            c.execute_batch("CREATE INDEX idx_chapters_book ON chapters(book_id, idx)")?;
            Ok(())
        })
        .await
        .unwrap();
        db.call_db(|c| {
            c.execute_batch(MIGRATION_002_SQL)?;
            Ok(())
        })
        .await
        .unwrap();
        let names: Vec<String> = db
            .call_db(|c| {
                let mut stmt = c.prepare(
                    "SELECT name FROM sqlite_master WHERE type='index' AND name IN ('idx_cache_hash','idx_chapters_book')",
                )?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .unwrap();
        assert!(names.is_empty(), "redundant indexes must be gone: {names:?}");
        db.cache_put("h1", "https://a/1", "search", "body", 3600).await.unwrap();
        let now = chrono::Utc::now().timestamp();
        assert!(db.cache_get("h1", now).await.unwrap().is_some(), "UNIQUE(url_hash) still indexes lookups");
    }

    #[tokio::test]
    async fn migrate_backfill_terminates_on_empty_pinyin() {
        // Regression (2026-11-14): the batched title_pinyin backfill
        // selected `title_pinyin = '' OR title_pinyin IS NULL`. A
        // non-Chinese title legitimately has empty pinyin, so the UPDATE
        // wrote '' back and the row was re-selected forever — migrate spun
        // at 100% CPU and the server never started. Only IS NULL rows may
        // be selected.
        let db = Database::open_in_memory().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        let mk = |id: &str, title: &str| BookRow {
            id: id.into(), title: title.into(), author: "".into(), path: None,
            source_url: None, source: "local".into(),
            mtime: now, size: 0, index_version: 1, status: "ok".into(), chapter_count: 1,
            created_at: now, updated_at: now, source_id: String::new(),
            has_update: false, last_update_check: 0, cover_mime: String::new(),
        };
        db.upsert_book(&mk("en", "Hello World")).await.unwrap();
        db.upsert_book(&mk("zh", "武林沉沦")).await.unwrap();
        // A second migrate must return promptly (old code looped forever).
        db.migrate().await.unwrap();
        let py: String = db
            .call_db(|c| c.query_row("SELECT title_pinyin FROM books WHERE id='en'", [], |r| r.get::<_, String>(0)))
            .await
            .unwrap();
        assert_eq!(py, "");
        let py: String = db
            .call_db(|c| c.query_row("SELECT title_pinyin FROM books WHERE id='zh'", [], |r| r.get::<_, String>(0)))
            .await
            .unwrap();
        assert!(py.contains("wulin"), "chinese title keeps its pinyin: {py}");
    }

    #[tokio::test]
    async fn list_books_matches_pinyin_initials() {
        let db = Database::open_in_memory().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        let mk = |id: &str, title: &str| BookRow {
            id: id.into(), title: title.into(), author: "".into(), path: None,
            source_url: None, source: "local".into(),
            mtime: now, size: 0, index_version: 1, status: "ok".into(), chapter_count: 1,
            created_at: now, updated_at: now, source_id: String::new(),
            has_update: false, last_update_check: 0, cover_mime: String::new(),
        };
        db.upsert_book(&mk("1", "武林沉沦")).await.unwrap();
        db.upsert_book(&mk("2", "修仙传")).await.unwrap();
        db.upsert_book(&mk("3", "另一本")).await.unwrap();
        // Full pinyin initials: wlcl = 武林沉沦.
        let (items, total) = db.list_books(Some("wlcl".into()), None, None, "title", 1, 50).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(items[0].id, "1");
        // Partial initials prefix.
        let (_, total) = db.list_books(Some("wl".into()), None, None, "title", 1, 50).await.unwrap();
        assert_eq!(total, 1);
        // Concatenated pinyin.
        let (_, total) = db.list_books(Some("wulin".into()), None, None, "title", 1, 50).await.unwrap();
        assert_eq!(total, 1);
        // Uppercase initials (case-insensitive pinyin match).
        let (_, total) = db.list_books(Some("WLCL".into()), None, None, "title", 1, 50).await.unwrap();
        assert_eq!(total, 1);
        // Literal title still works.
        let (_, total) = db.list_books(Some("武林".into()), None, None, "title", 1, 50).await.unwrap();
        assert_eq!(total, 1);
        // Unrelated pinyin matches nothing.
        let (_, total) = db.list_books(Some("zz".into()), None, None, "title", 1, 50).await.unwrap();
        assert_eq!(total, 0);
    }

    #[tokio::test]
    async fn recent_books_orders_by_last_opened() {
        let db = Database::open_in_memory().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        let mk = |id: &str, title: &str| BookRow {
            id: id.into(), title: title.into(), author: "".into(), path: None,
            source_url: None, source: "local".into(),
            mtime: now, size: 0, index_version: 1, status: "ok".into(), chapter_count: 5,
            created_at: now, updated_at: now, source_id: String::new(),
            has_update: false, last_update_check: 0, cover_mime: String::new(),
        };
        db.upsert_book(&mk("1", "第一本")).await.unwrap();
        db.upsert_book(&mk("2", "第二本")).await.unwrap();
        db.upsert_book(&mk("3", "第三本")).await.unwrap();
        db.put_progress("1", 0, 0).await.unwrap();
        db.put_progress("2", 3, 0).await.unwrap();
        // Pin distinct timestamps so the order is deterministic
        // (put_progress stamps seconds; two fast calls can tie).
        db.call_db(|c| {
            c.execute("UPDATE reading_progress SET updated_at = 1000 WHERE book_id = '1'", [])?;
            c.execute("UPDATE reading_progress SET updated_at = 2000 WHERE book_id = '2'", [])?;
            Ok(())
        })
        .await
        .unwrap();
        // Book 3 was never opened: excluded.
        let got = db.recent_books(100).await.unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].book.id, "2");
        assert_eq!(got[0].last_chapter_idx, 3);
        assert_eq!(got[0].last_read_at, 2000);
        assert_eq!(got[1].book.id, "1");
        // Limit applies.
        let got = db.recent_books(1).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].book.id, "2");
    }

    #[tokio::test]
    async fn delete_progress_removes_from_recent() {
        let db = Database::open_in_memory().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        let mk = |id: &str, title: &str| BookRow {
            id: id.into(), title: title.into(), author: "".into(), path: None,
            source_url: None, source: "local".into(),
            mtime: now, size: 0, index_version: 1, status: "ok".into(), chapter_count: 5,
            created_at: now, updated_at: now, source_id: String::new(),
            has_update: false, last_update_check: 0, cover_mime: String::new(),
        };
        db.upsert_book(&mk("1", "第一本")).await.unwrap();
        db.upsert_book(&mk("2", "第二本")).await.unwrap();
        db.put_progress("1", 2, 0).await.unwrap();
        db.put_progress("2", 0, 0).await.unwrap();
        assert_eq!(db.recent_books(100).await.unwrap().len(), 2);
        db.delete_progress("1").await.unwrap();
        // Progress gone (so the reader restarts at chapter 0) and the
        // book is out of the recent list; the other book is untouched.
        assert_eq!(db.get_progress("1").await.unwrap(), None);
        let got = db.recent_books(100).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].book.id, "2");
        // Deleting a book with no progress is a no-op, not an error.
        db.delete_progress("1").await.unwrap();
    }

    #[tokio::test]
    async fn chapter_issues_round_trip() {
        let db = Database::open_in_memory().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        db.upsert_book(&BookRow {
            id: "1".into(), title: "书".into(), author: "".into(), path: None,
            source_url: None, source: "local".into(),
            mtime: now, size: 0, index_version: 1, status: "ok".into(), chapter_count: 5,
            created_at: now, updated_at: now, source_id: String::new(),
            has_update: false, last_update_check: 0, cover_mime: String::new(),
        })
        .await
        .unwrap();
        let issues = vec![ChapterIssue {
            idx: 4,
            title: "第五章".into(),
            kind: "gap".into(),
            detail: "缺第 3–4 章".into(),
        }];
        db.replace_chapter_issues("1", &issues).await.unwrap();
        let got = db.list_chapter_issues("1").await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, "gap");
        assert_eq!(got[0].detail, "缺第 3–4 章");
        let books = db.books_with_chapter_issues().await.unwrap();
        assert_eq!(books.len(), 1);
        assert_eq!(books[0].3, 1);
        db.replace_chapter_issues("1", &[]).await.unwrap();
        assert!(db.books_with_chapter_issues().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn prune_source_cache_drops_expired_and_oldest_over_cap() {
        let db = Database::open_in_memory().await.unwrap();
        db.cache_put("h1", "https://a/1", "search", "fresh-body", 3600).await.unwrap();
        db.cache_put("h2", "https://a/2", "search", "old-body", 3600).await.unwrap();
        // Backdate h2 past its TTL.
        db.call_db(|c| {
                c.execute("UPDATE source_cache SET fetched_at = fetched_at - 100000 WHERE url_hash='h2'", [])?;
                Ok(())
            })
            .await
            .unwrap();
        let (expired, overflow) = db.prune_source_cache(100, 1_000_000).await.unwrap();
        assert_eq!(expired, 1, "expired row must go");
        assert_eq!(overflow, 0);
        let now = chrono::Utc::now().timestamp();
        assert!(db.cache_get("h1", now).await.unwrap().is_some());
        assert!(db.cache_get("h2", now).await.unwrap().is_none());
        // Row cap: 5 rows, cap 3 -> oldest 2 go.
        for i in 0..4 {
            db.cache_put(&format!("hx{i}"), &format!("https://a/x{i}"), "search", "0123456789", 3600)
                .await
                .unwrap();
        }
        let (rows, _) = db.cache_stats().await.unwrap();
        assert_eq!(rows, 5);
        let (_, overflow) = db.prune_source_cache(3, 1_000_000).await.unwrap();
        assert_eq!(overflow, 2, "oldest rows over the cap must go");
        let (rows, bytes) = db.cache_stats().await.unwrap();
        assert_eq!(rows, 3);
        assert_eq!(bytes, 30, "3 rows x 10 bytes");
        // Byte cap: 30 bytes, cap 25 -> oldest row goes.
        let (_, overflow) = db.prune_source_cache(100, 25).await.unwrap();
        assert_eq!(overflow, 1);
        let (_, bytes) = db.cache_stats().await.unwrap();
        assert!(bytes <= 25, "bytes must be under cap: {bytes}");
    }

    #[tokio::test]
    async fn prune_tasks_drops_old_terminal_and_oldest_over_cap() {
        let db = Database::open_in_memory().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        let day = 86_400i64;
        // scan_tasks: done-old, done-5d, pending-old.
        // crawl_tasks: failed-old, done-recent, running-old.
        let s1 = db.enqueue_task("scan_tasks", "rebuild_index", "{}").await.unwrap();
        let s2 = db.enqueue_task("scan_tasks", "rebuild_index", "{}").await.unwrap();
        let s3 = db.enqueue_task("scan_tasks", "rebuild_index", "{}").await.unwrap();
        let c1 = db.enqueue_task("crawl_tasks", "check_update", "{}").await.unwrap();
        let c2 = db.enqueue_task("crawl_tasks", "check_update", "{}").await.unwrap();
        let c3 = db.enqueue_task("crawl_tasks", "check_update", "{}").await.unwrap();
        db.call_db(move |c| {
            c.execute("UPDATE scan_tasks SET status='done', created_at=?1 WHERE id=?2", params![now - 40 * day, s1])?;
            c.execute("UPDATE scan_tasks SET status='done', created_at=?1 WHERE id=?2", params![now - 5 * day, s2])?;
            c.execute("UPDATE scan_tasks SET status='pending', created_at=?1 WHERE id=?2", params![now - 40 * day, s3])?;
            c.execute("UPDATE crawl_tasks SET status='failed', created_at=?1 WHERE id=?2", params![now - 40 * day, c1])?;
            c.execute("UPDATE crawl_tasks SET status='done', created_at=?1 WHERE id=?2", params![now, c2])?;
            c.execute("UPDATE crawl_tasks SET status='running', created_at=?1 WHERE id=?2", params![now - 40 * day, c3])?;
            Ok(())
        })
        .await
        .unwrap();
        // Time-based (30d): the two 40-day-old terminal tasks go;
        // recent done tasks and old pending/running tasks stay.
        let (expired, overflow) = db.prune_tasks(30, 10_000).await.unwrap();
        assert_eq!(expired, 2, "old done + old failed must go");
        assert_eq!(overflow, 0);
        let (tasks, total) = db.list_all_tasks(None, 1, 100).await.unwrap();
        assert_eq!(total, 4);
        let statuses: Vec<&str> = tasks.iter().map(|t| t.status.as_str()).collect();
        assert!(statuses.contains(&"done"));
        assert!(statuses.contains(&"pending"));
        assert!(statuses.contains(&"running"));
        assert!(!statuses.contains(&"failed"), "old failed must be gone");
        // Count cap: 4 tasks, cap 3 -> the oldest terminal task (s2, 5d done) goes;
        // pending/running are never deleted for the cap.
        let (_, overflow) = db.prune_tasks(30, 3).await.unwrap();
        assert_eq!(overflow, 1, "oldest terminal task over the cap must go");
        let (_, total) = db.list_all_tasks(None, 1, 100).await.unwrap();
        assert_eq!(total, 3);
        let (tasks, _) = db.list_all_tasks(None, 1, 100).await.unwrap();
        let statuses: Vec<&str> = tasks.iter().map(|t| t.status.as_str()).collect();
        assert!(statuses.contains(&"pending"));
        assert!(statuses.contains(&"running"));
        assert_eq!(statuses.iter().filter(|s| **s == "done").count(), 1, "only the recent done task stays");
    }

    #[tokio::test]
    async fn reading_stats_counts_finished_and_time() {
        let db = Database::open_in_memory().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        let mk = |id: &str, title: &str, chapters: i64| BookRow {
            id: id.into(), title: title.into(), author: "".into(), path: None,
            source_url: None, source: "local".into(),
            mtime: now, size: 0, index_version: 1, status: "ok".into(), chapter_count: chapters,
            created_at: now, updated_at: now, source_id: String::new(),
            has_update: false, last_update_check: 0, cover_mime: String::new(),
        };
        db.upsert_book(&mk("1", "读完的书", 5)).await.unwrap();
        db.upsert_book(&mk("2", "在读的书", 10)).await.unwrap();
        db.upsert_book(&mk("3", "没读的书", 3)).await.unwrap();
        db.put_progress("1", 4, 0).await.unwrap(); // last chapter -> finished
        db.put_progress("2", 2, 0).await.unwrap(); // not finished
        db.add_reading_seconds("1", 3600).await.unwrap();
        db.add_reading_seconds("2", 600).await.unwrap();
        db.add_reading_seconds("1", 60).await.unwrap();
        db.add_reading_seconds("3", -5).await.unwrap(); // ignored
        let st = db.reading_stats().await.unwrap();
        assert_eq!(st.total_books, 3);
        assert_eq!(st.reading_books, 2);
        assert_eq!(st.finished_books, 1);
        assert_eq!(st.total_seconds, 4260);
        assert_eq!(st.active_days, 1);
        assert_eq!(st.recent_finished.len(), 1);
        assert_eq!(st.recent_finished[0].1, "读完的书");
        assert_eq!(st.top_books_by_time[0].1, "读完的书");
        assert_eq!(st.top_books_by_time[0].3, 3660);
        assert!(!st.finished_by_month.is_empty(), "finished month must be listed");
    }

    #[tokio::test]
    async fn duplicate_groups_and_delete_book() {
        let db = Database::open_in_memory().await.unwrap();
        let now = chrono::Utc::now().timestamp();
        let mk = |id: &str, title: &str, author: &str, chapters: i64| BookRow {
            id: id.into(), title: title.into(), author: author.into(), path: None,
            source_url: None, source: "local".into(),
            mtime: now, size: chapters * 100, index_version: 1, status: "ok".into(), chapter_count: chapters,
            created_at: now, updated_at: now, source_id: String::new(),
            has_update: false, last_update_check: 0, cover_mime: String::new(),
        };
        for (id, t, a, n) in [
            ("1", "修仙传", "忘语", 10),
            ("2", "修仙传", "忘语", 4),
            ("3", "修仙传", "别人", 7),
            ("4", "另一本", "忘语", 2),
        ] {
            db.upsert_book(&mk(id, t, a, n)).await.unwrap();
        }
        // Chapters + a bookmark on book 1, to prove the cascade.
        db.replace_chapters("1", &[("第一章".to_string(), 100)]).await.unwrap();
        db.add_bookmark("1", 0, 0, "").await.unwrap();
        let groups = db.duplicate_groups().await.unwrap();
        assert_eq!(groups.len(), 1, "only 修仙传/忘语 is duplicated");
        assert_eq!(groups[0].title, "修仙传");
        assert_eq!(groups[0].books.len(), 2);
        // Most chapters first, so the frontend can default-keep it.
        assert_eq!(groups[0].books[0].id, "1");
        assert_eq!(groups[0].books[1].id, "2");

        assert!(db.delete_book("2").await.unwrap());
        assert!(db.get_book("2").await.unwrap().is_none());
        assert!(db.duplicate_groups().await.unwrap().is_empty(), "group is gone after deleting the extra copy");
        assert!(!db.delete_book("2").await.unwrap(), "deleting twice returns false");

        assert!(db.delete_book("1").await.unwrap());
        assert!(db.list_chapters("1", 1, 10).await.unwrap().0.is_empty(), "chapters cascade");
        assert!(db.list_bookmarks("1").await.unwrap().is_empty(), "bookmarks cascade");
        assert!(db.get_book("3").await.unwrap().is_some(), "other books untouched");
    }

    #[tokio::test]
    async fn v2_columns_and_update_due() {
        let db = Database::open_in_memory().await.unwrap();
        // v2 columns exist on a fresh migrate.
        let cols: Vec<String> = db
            .call_db(|c| {
                let mut stmt = c.prepare("SELECT name FROM pragma_table_info('books')")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .unwrap();
        for col in ["source_id", "has_update", "last_update_check"] {
            assert!(cols.iter().any(|x| x == col), "missing column {col}");
        }
        let scols: Vec<String> = db
            .call_db(|c| {
                let mut stmt = c.prepare("SELECT name FROM pragma_table_info('sources')")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .unwrap();
        for col in ["health", "health_error"] {
            assert!(scols.iter().any(|x| x == col), "missing column {col}");
        }
        let now = chrono::Utc::now().timestamp();
        db.upsert_book(&BookRow {
            id: "1".into(), title: "缓存书".into(), author: "".into(), path: None,
            source_url: Some("https://example.com/book/1".into()), source: "cached".into(),
            mtime: now, size: 0, index_version: 1, status: "ok".into(), chapter_count: 3,
            created_at: now, updated_at: now, source_id: "https://example.com".into(),
            has_update: false, last_update_check: 0, cover_mime: String::new(),
        })
        .await
        .unwrap();
        let due = db.due_update_books(now - 3600, 10).await.unwrap();
        assert_eq!(due.len(), 1, "last_update_check=0 must be due");
        assert_eq!(due[0].source_id, "https://example.com");
        db.mark_update_checked("1").await.unwrap();
        assert!(db.due_update_books(now - 3600, 10).await.unwrap().is_empty());
        db.set_has_update("1", true).await.unwrap();
        assert!(db.get_book("1").await.unwrap().unwrap().has_update);
        db.set_has_update("1", false).await.unwrap();
        assert!(!db.get_book("1").await.unwrap().unwrap().has_update);
    }
}
