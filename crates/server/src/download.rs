//! Link download （解析下载）: paste URLs, extract novel text, save a txt
//! into the books dir. Phase 1 is the one-off path — extraction by
//! selector rule, regex, or generic main-block detection — with a
//! chapter-list preview before anything is written. Site plugins
//! (Pixiv,...) build on the same preview -> task -> file pipeline.
//!
//! Extraction reuses the book-source engine: a selector here is a full
//! rule string (CSS chain / XPath / `@regex:` / `js:`), evaluated by
//! `source::extract_content` so paragraph structure survives.

use anyhow::{anyhow, Result};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use url::Url;

/// How to pull the text out of a page. Selector wins over regex; both
/// empty means generic main-block detection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regex: Option<String>,
}

impl ExtractSpec {
    pub fn normalized(self) -> Self {
        let clean = |s: Option<String>| s.map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
        Self {
            selector: clean(self.selector),
            regex: clean(self.regex),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExtractedPage {
    pub title: String,
    pub paragraphs: Vec<String>,
    pub char_count: usize,
}

pub fn paragraphs_char_count(paragraphs: &[String]) -> usize {
    paragraphs.iter().map(|p| p.chars().count()).sum()
}

impl ExtractedPage {
    pub fn new(title: String, paragraphs: Vec<String>) -> Self {
        let char_count = paragraphs_char_count(&paragraphs);
        Self { title, paragraphs, char_count }
    }
}

/// Serialized request throttle shared by the site plugins. The guard
/// is held for the whole request: waiting callers have not reserved a
/// future slot, so cancelling one does not make later requests queue
/// behind a slot nobody used. The next slot is set only once this
/// request actually starts.
pub(crate) struct Throttle {
    state: std::sync::OnceLock<tokio::sync::Mutex<Option<std::time::Instant>>>,
}

impl Throttle {
    pub(crate) const fn new() -> Self {
        Self { state: std::sync::OnceLock::new() }
    }

    pub(crate) async fn wait<F: FnOnce() -> std::time::Duration>(
        &self,
        interval: F,
    ) -> tokio::sync::MutexGuard<'_, Option<std::time::Instant>> {
        let mut guard = self.state.get_or_init(|| tokio::sync::Mutex::new(None)).lock().await;
        if let Some(next) = *guard {
            let now = std::time::Instant::now();
            if next > now {
                tokio::time::sleep(next - now).await;
            }
        }
        *guard = Some(std::time::Instant::now() + interval());
        guard
    }
}

/// Extract title / author / cleaned paragraphs from one fetched page.
/// Blocking (HTML parse): call from spawn_blocking.
pub fn extract_page(html: &str, base: &Url, spec: &ExtractSpec) -> Result<ExtractedPage> {
    let doc = Html::parse_document(html);
    let raw_paras: Vec<String> = if let Some(sel) = &spec.selector {
        let rule = serde_json::Value::String(sel.clone());
        let (paras, _next, _js) = crate::source::extract_content_page(html, &rule, base, "")?;
        paras.into_iter().filter_map(|p| p.text).collect()
    } else if let Some(rx) = &spec.regex {
        regex_paragraphs(html, rx, base)?
    } else {
        generic_paragraphs(&doc, base)
    };
    let mut paragraphs = clean_paragraphs(raw_paras);
    let title = guess_title(&doc);
    // The heading is written separately in the txt; strip it from a
    // first paragraph that repeats it (h2 inside the content block,
    // sometimes glued to the author line by wrapped-line merging).
    if !title.is_empty() {
        if let Some(first) = paragraphs.first_mut() {
            if let Some(rest) = first.strip_prefix(&title) {
                *first = rest.trim().to_string();
            }
        }
        paragraphs.retain(|p| !p.is_empty());
    }
    // Check after stripping the repeated title: a page whose only
    // extracted text was its heading has no body to download.
    if paragraphs.is_empty() {
        return Err(anyhow!(
            "no text extracted (selector/regex matched nothing, or page has no readable block)"
        ));
    }
    Ok(ExtractedPage::new(title, paragraphs))
}

/// Regex mode: match against the raw HTML, take capture group 1 (or the
/// whole match) of every match as an HTML fragment, then read its
/// paragraphs. Lets a user carve content out of pages whose markup a
/// selector cannot reach.
fn regex_paragraphs(html: &str, pattern: &str, base: &Url) -> Result<Vec<String>> {
    let re = crate::source::get_regex(pattern)?;
    let mut frag = String::new();
    for cap in re.captures_iter(html) {
        let m = cap
            .get(1)
            .or_else(|| cap.get(0))
            .map(|m| m.as_str())
            .unwrap_or("");
        frag.push_str(m);
        frag.push('\n');
    }
    if frag.trim().is_empty() {
        return Err(anyhow!("regex matched nothing"));
    }
    let doc = Html::parse_document(&frag);
    Ok(crate::source::paragraphs_in_block(doc.root_element(), base)
        .into_iter()
        .filter_map(|p| p.text)
        .collect())
}

/// Generic mode: pick the block that most likely holds the story —
/// long text, low link density, not a nav/sidebar/comment container —
/// preferring the tightest such block over the whole page wrapper.
fn generic_paragraphs(doc: &Html, base: &Url) -> Vec<String> {
    let Ok(block_sel) = Selector::parse("article, main, section, div, td, blockquote") else {
        return Vec::new();
    };
    const SKIP_HINTS: &[&str] = &[
        "nav", "menu", "sidebar", "side-bar", "footer", "header", "comment", "share",
        "related", "recommend", "breadcrumb", "pagination", "toolbar",
    ];
    // One post-order pass computing (text_len, link_len) per node.
    // Collecting el.text() for every candidate re-walks nested blocks
    // and is quadratic on deep pages. Descendants are preorder, so
    // reverse order visits children before their parents.
    let nodes: Vec<_> = doc.tree.root().descendants().collect();
    let mut totals: std::collections::HashMap<_, (usize, usize)> =
        std::collections::HashMap::with_capacity(nodes.len());
    for node in nodes.iter().rev() {
        let mut total = totals.get(&node.id()).copied().unwrap_or((0, 0));
        if let Some(text) = node.value().as_text() {
            total.0 += text.chars().filter(|c| !c.is_whitespace()).count();
        } else if node.value().as_element().is_some_and(|el| el.name() == "a") {
            total.1 = total.0;
        }
        totals.insert(node.id(), total);
        if let Some(parent) = node.parent() {
            let entry = totals.entry(parent.id()).or_insert((0, 0));
            entry.0 += total.0;
            entry.1 += total.1;
        }
    }
    struct Cand<'a> {
        el: scraper::ElementRef<'a>,
        score: f64,
        text_len: usize,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for el in doc.select(&block_sel) {
        let v = el.value();
        let hint = format!(
            "{} {}",
            v.id().unwrap_or(""),
            v.classes().collect::<Vec<_>>().join(" ")
        )
        .to_ascii_lowercase();
        if SKIP_HINTS.iter().any(|h| hint.contains(h)) {
            continue;
        }
        let (text_len, link_len) = totals.get(&el.id()).copied().unwrap_or((0, 0));
        if text_len < 200 {
            continue;
        }
        let density = link_len as f64 / text_len as f64;
        if density > 0.5 {
            continue;
        }
        let mut score = text_len as f64 * (1.0 - density);
        if matches!(v.name(), "article" | "main") {
            score *= 1.5;
        }
        cands.push(Cand { el, score, text_len });
    }
    if cands.is_empty() {
        // Nothing block-like: fall back to the whole body text lines.
        return crate::source::paragraphs_in_block(doc.root_element(), base)
            .into_iter()
            .filter_map(|p| p.text)
            .collect();
    }
    let best = cands.iter().map(|c| c.score).fold(0.0f64, f64::max);
    // Tightest block that still holds most of the best score: avoids
    // picking the page wrapper (story + sidebar) over the story block.
    let Some(pick) = cands
        .iter()
        .filter(|c| c.score >= best * 0.8)
        .min_by_key(|c| c.text_len)
    else {
        return Vec::new();
    };
    crate::source::paragraphs_in_block(pick.el, base)
        .into_iter()
        .filter_map(|p| p.text)
        .collect()
}

/// Title guess: first h1/h2, else the <title> with site suffixes cut
/// (`（一）_乱文_星星小说` -> `（一）`).
fn guess_title(doc: &Html) -> String {
    for tag in ["h1", "h2"] {
        if let Ok(sel) = Selector::parse(tag) {
            for el in doc.select(&sel) {
                let t = el.text().collect::<String>();
                let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
                if !t.is_empty() && t.chars().count() <= 120 {
                    return t;
                }
            }
        }
    }
    if let Ok(sel) = Selector::parse("title") {
        if let Some(el) = doc.select(&sel).next() {
            let t = el.text().collect::<String>();
            let first = t.split(['_', '|']).next().unwrap_or("").trim();
            let first = first.split_whitespace().collect::<Vec<_>>().join(" ");
            if !first.is_empty() {
                return first;
            }
        }
    }
    String::new()
}

/// Collapse markup whitespace junk inside a line (the tabs/newlines
/// between HTML elements that the block walker accumulates): tabs and
/// CRs become spaces, ASCII space runs collapse to one. Full-width
/// spaces (paragraph indent in some novels) are preserved.
fn normalize_ws(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    let mut last_space = false;
    for c in p.chars() {
        match c {
            '\t' | '\r' | ' ' => {
                if !last_space && !out.is_empty() {
                    out.push(' ');
                }
                last_space = true;
            }
            _ => {
                out.push(c);
                last_space = false;
            }
        }
    }
    out.trim().to_string()
}

/// Drop nav/ad lines, keep the page's own line breaks untouched.
/// Downloading is faithful capture: hard-wrapped lines stay separate
/// in the preview and in the txt; the reader reflows at read time.
pub fn clean_paragraphs(raw: Vec<String>) -> Vec<String> {
    const NAV_HINTS: &[&str] = &[
        "上一章",
        "下一章",
        "上一页",
        "下一页",
        "返回目录",
        "章节目录",
        "加入书签",
        "加入书架",
        "推荐阅读",
        "相关阅读",
        "点击收藏",
    ];
    raw.into_iter()
        .flat_map(|p| {
            p.split('\n')
                .map(normalize_ws)
                .collect::<Vec<_>>()
        })
        .filter(|p| !p.is_empty())
        .filter(|p| !(p.chars().count() < 30 && NAV_HINTS.iter().any(|h| p.contains(h))))
        .collect()
}

/// Make a user-supplied name safe to write inside the books dir:
/// no path components, no illegal chars, always `.txt`.
pub fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    // Drop a trailing extension the user typed; content is always txt.
    for ext in [".txt", ".epub", ".md"] {
        if s.to_ascii_lowercase().ends_with(ext) {
            s.truncate(s.len() - ext.len());
            break;
        }
    }
    let s = s.trim().trim_matches('.').trim().to_string();
    // Cap by bytes as well as chars: 120 Chinese chars are 360 bytes,
    // over the 255-byte filename limit. 200 leaves room for ".txt"
    // plus unique_path's " (n)" suffix.
    let mut s: String = s.chars().take(120).collect();
    while s.len() > 200 {
        s.pop();
    }
    let s = s.trim().to_string();
    if s.is_empty() {
        "未命名下载.txt".to_string()
    } else {
        format!("{s}.txt")
    }
}

/// First free path for `filename` in `dir`: never overwrite an existing
/// book; collisions get ` (2)`, ` (3)`,... suffixes.
pub fn unique_path(dir: &std::path::Path, filename: &str) -> std::path::PathBuf {
    let first = dir.join(filename);
    if !first.exists() {
        return first;
    }
    let mut stem = filename.strip_suffix(".txt").unwrap_or(filename).to_string();
    while stem.len() > 220 {
        stem.pop();
    }
    let stem = stem.as_str();
    for n in 2..1000 {
        let cand = dir.join(format!("{stem} ({n}).txt"));
        if !cand.exists() {
            return cand;
        }
    }
    // Practically unreachable; fall back to a timestamped name.
    let ts = chrono::Utc::now().timestamp();
    dir.join(format!("{stem} ({ts}).txt"))
}

/// Assemble the merged txt from sections: a section's subtitle (when
/// set) is written as its own heading line, then each chapter gets
/// its title as a heading line (so the library chapter splitter can
/// re-split it), paragraphs one per line, blank line between parts.
pub fn assemble_txt(sections: &[(String, Vec<(String, Vec<String>)>)]) -> String {
    let mut out = String::new();
    let mut first = true;
    for (subtitle, parts) in sections {
        let subtitle = subtitle.trim();
        // A subtitle heading already ends with a blank line, so the
        // first chapter under it needs no extra separator.
        let mut after_subtitle = false;
        if !subtitle.is_empty() {
            if !first {
                out.push('\n');
            }
            out.push_str(subtitle);
            out.push_str("\n\n");
            first = false;
            after_subtitle = true;
        }
        for (title, paras) in parts {
            if !first && !after_subtitle {
                out.push('\n');
            }
            first = false;
            after_subtitle = false;
            let title = title.trim();
            if !title.is_empty() {
                out.push_str(title);
                out.push_str("\n\n");
            }
            for p in paras {
                out.push_str(p);
                out.push('\n');
            }
        }
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// First ~200 chars of the text, for the preview list.
pub fn snippet(paragraphs: &[String]) -> String {
    let mut s = String::new();
    let mut count = 0usize;
    for (i, p) in paragraphs.iter().enumerate() {
        if i > 0 {
            if count >= 200 {
                s.push('…');
                return s;
            }
            s.push(' ');
            count += 1;
        }
        for c in p.chars() {
            if count >= 200 {
                s.push('…');
                return s;
            }
            s.push(c);
            count += 1;
        }
    }
    s
}

/// One link in a download job. `title` is the heading written into the
/// txt (user-edited in preview); empty means use the extracted title.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadItem {
    pub url: String,
    #[serde(default)]
    pub title: String,
    /// Set for Pixiv chapters: fetch via the Pixiv plugin instead of
    /// HTML extraction (selector/regex do not apply).
    #[serde(default)]
    pub pixiv: Option<crate::pixiv::PixivItem>,
    /// Set for cool18 chapters: thread id (bbs taken from the URL).
    #[serde(default)]
    pub cool18: Option<String>,
    /// Set for sis001 chapters: "tid:page:pid".
    #[serde(default)]
    pub sis001: Option<String>,
}

/// One subtitle section inside a file: an optional subtitle heading
/// over its chapters (e.g. one volume of a tetralogy merged into a
/// single file).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadSection {
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub items: Vec<DownloadItem>,
}

/// One output file in a download job: subtitle sections of chapters,
/// written under `filename` (always .txt; sanitized at write time).
/// The flat `items` shape (no sections) is one unnamed section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadFile {
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub items: Vec<DownloadItem>,
    #[serde(default)]
    pub sections: Vec<DownloadSection>,
}

impl DownloadFile {
    pub fn normalized_sections(&self) -> Vec<DownloadSection> {
        if self.sections.is_empty() {
            return vec![DownloadSection { subtitle: String::new(), items: self.items.clone() }];
        }
        if self.items.is_empty() {
            return self.sections.clone();
        }
        // Both shapes present: keep the flat items as a leading
        // unnamed section instead of silently dropping them.
        let mut sections = vec![DownloadSection {
            subtitle: String::new(),
            items: self.items.clone(),
        }];
        sections.extend(self.sections.iter().cloned());
        sections
    }

    pub fn item_count(&self) -> usize {
        self.items.len() + self.sections.iter().map(|s| s.items.len()).sum::<usize>()
    }
}

/// A queued download, grouped by output file: level 1 is the file,
/// level 2 the chapter titles inside it. The legacy flat shape
/// (`items` + `filename` + `merge`) is still accepted so old queued
/// tasks retry cleanly; `normalized_files` folds it into `files`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJob {
    #[serde(default)]
    pub files: Vec<DownloadFile>,
    #[serde(default)]
    pub items: Vec<DownloadItem>,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub regex: Option<String>,
    #[serde(default)]
    pub filename: String,
    #[serde(default = "default_true")]
    pub merge: bool,
}

fn default_true() -> bool {
    true
}

impl DownloadJob {
    /// The effective file grouping, whatever shape the job arrived in.
    pub fn normalized_files(&self) -> Vec<DownloadFile> {
        if !self.files.is_empty() {
            return self.files.clone();
        }
        if self.merge {
            return vec![DownloadFile {
                filename: self.filename.clone(),
                items: self.items.clone(),
                sections: Vec::new(),
            }];
        }
        self.items
            .iter()
            .map(|i| DownloadFile {
                filename: i.title.clone(),
                items: vec![i.clone()],
                sections: Vec::new(),
            })
            .collect()
    }

    pub fn total_items(&self) -> usize {
        if !self.files.is_empty() {
            self.files.iter().map(|f| f.item_count()).sum()
        } else {
            self.items.len()
        }
    }
}

/// One fetched+extracted page; `cached` says it came from the
/// extraction cache instead of the network.
#[derive(Debug, Clone)]
pub struct FetchedPage {
    pub page: ExtractedPage,
    pub cached: bool,
}

// Extraction cache: same URL + same selector/regex yields the same
// content, so re-previewing and the preview -> download step reuse it
// instead of fetching again (and download writes exactly what was
// previewed). In-memory only, 30-minute TTL, bounded by entry count
// and total chars; failures are never cached.
const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const CACHE_MAX_ENTRIES: usize = 100;
const CACHE_MAX_CHARS: usize = 20_000_000;

struct CacheInner {
    map: std::collections::HashMap<String, (std::time::Instant, ExtractedPage)>,
    order: std::collections::VecDeque<String>,
    total_chars: usize,
}

fn extract_cache() -> &'static std::sync::Mutex<CacheInner> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<CacheInner>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::Mutex::new(CacheInner {
            map: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
            total_chars: 0,
        })
    })
}

pub(crate) fn pixiv_cache_key(cookie: &str, novel_id: &str, page: Option<usize>) -> String {
    // Fingerprint, not the cookie itself: switching accounts must not
    // serve the previous account's cached content.
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cookie.trim().hash(&mut h);
    format!(
        "pixiv:{:x}:{novel_id}:{}",
        h.finish(),
        page.map(|p| p.to_string()).unwrap_or_else(|| "all".into())
    )
}

pub(crate) fn cool18_cache_key(bbs: &str, tid: &str) -> String {
    format!("cool18:{bbs}:{tid}")
}

pub(crate) fn sis001_cache_key(r: &str) -> String {
    format!("sis001:{r}")
}

fn cache_key(url: &str, spec: &ExtractSpec) -> String {
    format!(
        "{url}\0{}\0{}",
        spec.selector.as_deref().unwrap_or(""),
        spec.regex.as_deref().unwrap_or("")
    )
}

fn cache_get(key: &str) -> Option<ExtractedPage> {
    let mut inner = extract_cache().lock().ok()?;
    let (at, page) = inner.map.get(key)?;
    if at.elapsed() > CACHE_TTL {
        let (_, old) = inner.map.remove(key).unwrap();
        inner.total_chars = inner.total_chars.saturating_sub(old.char_count);
        inner.order.retain(|k| k != key);
        return None;
    }
    Some(page.clone())
}

pub(crate) fn cache_put(key: String, page: &ExtractedPage) {
    if page.char_count > CACHE_MAX_CHARS {
        return;
    }
    let Ok(mut inner) = extract_cache().lock() else { return };
    if let Some((_, old)) = inner.map.remove(&key) {
        inner.total_chars = inner.total_chars.saturating_sub(old.char_count);
        inner.order.retain(|k| k != &key);
    }
    inner.total_chars += page.char_count;
    inner.map.insert(key.clone(), (std::time::Instant::now(), page.clone()));
    inner.order.push_back(key);
    while inner.map.len() > CACHE_MAX_ENTRIES || inner.total_chars > CACHE_MAX_CHARS {
        let Some(oldest) = inner.order.pop_front() else { break };
        if let Some((_, old)) = inner.map.remove(&oldest) {
            inner.total_chars = inner.total_chars.saturating_sub(old.char_count);
        }
    }
}

/// Fetch one URL through the engine (rate limit / breaker / charset)
/// and extract its text. Extraction runs on a blocking thread.
/// Cache hit (same URL + selector/regex within TTL) skips the network.
pub async fn fetch_and_extract(
    engine: &crate::source::Engine,
    item: &DownloadItem,
    spec: &ExtractSpec,
    pixiv_cookie: &str,
) -> Result<FetchedPage> {
    let url = &item.url;
    let key = match (&item.pixiv, &item.cool18, &item.sis001) {
        (Some(px), _, _) => pixiv_cache_key(pixiv_cookie, &px.novel_id, px.page),
        (None, Some(tid), _) => cool18_cache_key(&crate::cool18::bbs_of(url), tid),
        (None, None, Some(r)) => sis001_cache_key(r),
        (None, None, None) => cache_key(url, spec),
    };
    if let Some(page) = cache_get(&key) {
        return Ok(FetchedPage { page, cached: true });
    }
    let page = match (&item.pixiv, &item.cool18, &item.sis001) {
        (Some(px), _, _) => crate::pixiv::fetch_item(engine, pixiv_cookie, px).await?,
        (None, Some(tid), _) => {
            crate::cool18::fetch_item(engine, &crate::cool18::bbs_of(url), tid).await?
        }
        (None, None, Some(r)) => crate::sis001::fetch_item(engine, r).await?,
        (None, None, None) => {
            let (status, html) = engine.fetch_url(url, None).await?;
            if !(200..300).contains(&status) {
                return Err(anyhow!("链接返回 HTTP {status}，不是可下载的正文页"));
            }
            let base = Url::parse(url).map_err(|_| anyhow!("invalid url {url:?}"))?;
            let spec_owned = spec.clone();
            tokio::task::spawn_blocking(move || extract_page(&html, &base, &spec_owned))
                .await
                .map_err(|e| anyhow!("extract task failed: {e}"))??
        }
    };
    cache_put(key, &page);
    Ok(FetchedPage { page, cached: false })
}

/// Fetch+extract many URLs with bounded concurrency, preserving input
/// order. The engine's per-domain bucket still applies underneath, so
/// same-site batches stay polite. Identical items are fetched once.
pub async fn fetch_many(
    engine: std::sync::Arc<crate::source::Engine>,
    items: Vec<DownloadItem>,
    spec: ExtractSpec,
    pixiv_cookie: String,
) -> Vec<Result<FetchedPage>> {
    const CONCURRENCY: usize = 4;
    // Dedupe identical items (same URL / plugin marker) up front.
    let mut uniq_index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut uniq: Vec<DownloadItem> = Vec::new();
    let mut mapping: Vec<usize> = Vec::with_capacity(items.len());
    for item in &items {
        let key = match (&item.pixiv, &item.cool18, &item.sis001) {
            (Some(px), _, _) => format!("pixiv:{}:{:?}", px.novel_id, px.page),
            (None, Some(tid), _) => format!("cool18:{}:{tid}", crate::cool18::bbs_of(&item.url)),
            (None, None, Some(r)) => format!("sis001:{r}"),
            (None, None, None) => item.url.clone(),
        };
        let idx = *uniq_index.entry(key).or_insert_with(|| {
            uniq.push(item.clone());
            uniq.len() - 1
        });
        mapping.push(idx);
    }
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
    let mut set = tokio::task::JoinSet::new();
    for (idx, item) in uniq.into_iter().enumerate() {
        let engine = engine.clone();
        let spec = spec.clone();
        let cookie = pixiv_cookie.clone();
        let sem = sem.clone();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await;
            (idx, fetch_and_extract(&engine, &item, &spec, &cookie).await)
        });
    }
    let mut results: Vec<Option<Result<FetchedPage>>> = Vec::new();
    results.resize_with(mapping.iter().max().map(|m| m + 1).unwrap_or(0), || None);
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((idx, r)) => results[idx] = Some(r),
            Err(e) => {
                // A panicked task loses its index; fill the first hole.
                if let Some(slot) = results.iter_mut().find(|r| r.is_none()) {
                    *slot = Some(Err(anyhow!("download task failed: {e}")));
                }
            }
        }
    }
    mapping
        .iter()
        .map(|&idx| match &results[idx] {
            Some(Ok(page)) => Ok(page.clone()),
            Some(Err(e)) => Err(anyhow!("{e}")),
            None => Err(anyhow!("download task failed")),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE_1006: &str = r#"<!DOCTYPE html><html><head>
<title>（一）_乱文_**小说_星星小说</title></head><body>
<nav><a href="/">首页</a><a href="/list">乱文</a></nav>
<div class="side"><ul><li><a href="/a1">排行榜第一名很长的标题啊啊啊</a></li></ul></div>
<article class="text-body"><h2>（一）</h2>
作者：Allen<br />2010年发表<br /><br />
苏雨，本文猪脚<br />天气不错，有一点点风，吹在脸上，痒痒的。抬起头，眯起眼睛，感受夏天<br />
阳光的味道，心情慢慢的好起来。我慢慢的向停车场挪去。<br /><br />
听见开门声，一个女人抬起头看过来，脸上浮起笑意。<br />
</article>
<div class="comment">精彩评论 用户甲说写得不错啊啊啊啊啊啊啊啊啊啊啊啊啊啊啊</div>
</body></html>"#;

    fn base() -> Url {
        Url::parse("https://www.1006sd.com/article.php?id=2093").unwrap()
    }

    #[test]
    fn selector_extracts_and_keeps_line_breaks() {
        let spec = ExtractSpec {
            selector: Some("article.text-body".into()),
            regex: None,
        };
        let page = extract_page(PAGE_1006, &base(), &spec).unwrap();
        assert_eq!(page.title, "（一）");
        // Original <br> line breaks are preserved, never merged:
        // "作者：Allen" and "2010年发表" stay separate lines, and a
        // sentence hard-wrapped mid-way stays two lines.
        assert!(
            page.paragraphs.iter().any(|p| p == "作者：Allen"),
            "paragraphs: {:?}",
            page.paragraphs
        );
        assert!(
            page.paragraphs
                .iter()
                .any(|p| p.ends_with("感受夏天"))
                && page
                    .paragraphs
                    .iter()
                    .any(|p| p.starts_with("阳光的味道")),
            "paragraphs: {:?}",
            page.paragraphs
        );
        assert!(page.char_count > 50);
    }

    #[test]
    fn generic_extracts_main_block() {
        let spec = ExtractSpec::default();
        // Pad the story so the generic block clears the 200-char floor.
        let filler =
            "这是一个很长的故事段落，讲述主人公的日常与心情变化，文字绵延不断。".repeat(10);
        let html = PAGE_1006.replace("听见开门声", &format!("{filler}<br />听见开门声"));
        let page = extract_page(&html, &base(), &spec).unwrap();
        assert!(
            page.paragraphs.iter().any(|p| p.contains("苏雨，本文猪脚")),
            "{:?}",
            page.paragraphs
        );
        assert!(
            !page.paragraphs.iter().any(|p| p.contains("排行榜")),
            "sidebar leaked: {:?}",
            page.paragraphs
        );
    }

    #[test]
    fn regex_extracts_capture_group() {
        let spec = ExtractSpec {
            selector: None,
            regex: Some(r#"(?s)<article class="text-body">(.*?)</article>"#.into()),
        };
        let page = extract_page(PAGE_1006, &base(), &spec).unwrap();
        assert!(page.paragraphs.iter().any(|p| p.contains("苏雨，本文猪脚")));
        let bad = ExtractSpec {
            selector: None,
            regex: Some("不存在的标记XYZ".into()),
        };
        assert!(extract_page(PAGE_1006, &base(), &bad).is_err());
    }

    #[test]
    fn sanitize_and_unique() {
        assert_eq!(
            sanitize_filename("苏雨的丝恋人生 1-2 作者：Allen.txt"),
            "苏雨的丝恋人生 1-2 作者：Allen.txt"
        );
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd.txt");
        assert_eq!(sanitize_filename("a/b:c*d?e"), "b c d e.txt");
        assert_eq!(sanitize_filename(" "), "未命名下载.txt");
        assert_eq!(sanitize_filename("书名.epub"), "书名.txt");
        // Long Chinese names are capped by bytes, not just chars.
        let long = sanitize_filename(&"长".repeat(120));
        assert!(long.len() <= 205, "{}", long.len());
        let dir = std::env::temp_dir().join(format!("shuku-dl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("书.txt"), "x").unwrap();
        assert_eq!(
            unique_path(&dir, "书.txt").file_name().unwrap(),
            "书 (2).txt"
        );
        assert_eq!(
            unique_path(&dir, "新书.txt").file_name().unwrap(),
            "新书.txt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn assemble_and_clean() {
        let txt = assemble_txt(&[
            (
                "第一部".into(),
                vec![(
                    "第一章 开始".into(),
                    vec!["正文一。".into(), "正文二。".into()],
                )],
            ),
            (
                "第二部".into(),
                vec![("第二章 继续".into(), vec!["正文三。".into()])],
            ),
        ]);
        assert_eq!(
            txt,
            "第一部\n\n第一章 开始\n\n正文一。\n正文二。\n\n第二部\n\n第二章 继续\n\n正文三。\n"
        );
        // Nav lines dropped; line breaks preserved as-is.
        let cleaned = clean_paragraphs(vec![
            "第一章 开始".into(),
            "上一章 下一章 返回目录".into(),
            "他走进房间".into(),
            "看见了她。".into(),
        ]);
        assert_eq!(cleaned, vec!["第一章 开始", "他走进房间", "看见了她。"]);
    }

    #[test]
    fn title_only_page_is_empty_and_snippet_caps() {
        let html = "<html><head><title>只有标题</title></head><body><article class=\"text-body\"><h2>只有标题</h2></article></body></html>";
        let spec = ExtractSpec { selector: Some("article.text-body".into()), regex: None };
        assert!(extract_page(html, &base(), &spec).is_err());
        let paras = vec!["长".repeat(300), "尾".to_string()];
        let snip = snippet(&paras);
        assert_eq!(snip.chars().count(), 201);
        assert!(snip.ends_with('…'));
        assert_eq!(snippet(&["短".into()]), "短");
    }

    #[test]
    fn flat_items_not_dropped_when_sections_present() {
        let item = |url: &str| DownloadItem {
            url: url.into(),
            title: String::new(),
            pixiv: None,
            cool18: None,
            sis001: None,
        };
        let file = DownloadFile {
            filename: "书".into(),
            items: vec![item("https://a/1")],
            sections: vec![DownloadSection {
                subtitle: "卷一".into(),
                items: vec![item("https://a/2")],
            }],
        };
        assert_eq!(file.item_count(), 2);
        let sections = file.normalized_sections();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].items[0].url, "https://a/1");
        assert_eq!(sections[1].subtitle, "卷一");
    }
}

