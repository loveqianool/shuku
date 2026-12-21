//! Pixiv download plugin: series / single novel / author page links
//! resolve into file groups (one book per group, chapters as rows),
//! sharing the download preview + queue with plain web links.
//! Needs the user's Pixiv login cookie (PHPSESSID) from settings;
//! without it the AJAX API returns metadata with empty content.

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

use crate::download::ExtractedPage;
use crate::source::Engine;

#[derive(Debug, Clone, PartialEq)]
pub enum PixivRef {
    Novel { id: String, page_hint: Option<usize> },
    Series { id: String },
    User { id: String },
}

/// Download-item marker for a Pixiv chapter (page = 0-based page
/// index for 繁/简 split novels; None = whole novel, all pages).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PixivItem {
    pub novel_id: String,
    #[serde(default)]
    pub page: Option<usize>,
}

/// Level 4 of the preview: one [newpage] page inside a chapter
/// (e.g. traditional page 1 / simplified page 2), checkable alone.
#[derive(Debug, Clone, Serialize)]
pub struct PreviewPage {
    /// "第2页·简体" style label.
    pub label: String,
    pub char_count: usize,
    pub snippet: String,
    pub paragraphs: Vec<String>,
    pub script: String,
    pub checked: bool,
    pub pixiv: Option<PixivItem>,
}

/// One preview row (a chapter), shared by web and Pixiv results.
/// Multi-page Pixiv chapters carry `pages`; single-page chapters
/// carry their text directly in `paragraphs`.
#[derive(Debug, Clone, Serialize)]
pub struct PreviewRow {
    pub url: String,
    pub ok: bool,
    pub title: String,
    pub author: String,
    pub char_count: usize,
    pub snippet: String,
    pub paragraphs: Vec<String>,
    pub cached: bool,
    pub error: String,
    /// "简体" / "繁体" when detected (Pixiv page rows), else empty.
    pub script: String,
    pub checked: bool,
    pub pixiv: Option<PixivItem>,
    pub pages: Vec<PreviewPage>,
}

impl PreviewRow {
    pub fn failed(url: &str, error: String) -> Self {
        PreviewRow {
            url: url.to_string(),
            ok: false,
            title: String::new(),
            author: String::new(),
            char_count: 0,
            snippet: String::new(),
            paragraphs: Vec::new(),
            cached: false,
            error,
            script: String::new(),
            checked: false,
            pixiv: None,
            pages: Vec::new(),
        }
    }
}

/// One output file in the preview: level 1 name, chapter rows under it
/// (the subtitle level is added by the user in the UI).
#[derive(Debug, Clone, Serialize)]
pub struct PreviewGroup {
    pub name: String,
    pub rows: Vec<PreviewRow>,
}

pub fn parse_pixiv_url(url: &str) -> Option<PixivRef> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?;
    if host != "pixiv.net" && !host.ends_with(".pixiv.net") {
        return None;
    }
    let path = parsed.path();
    let digits = |s: &str| -> Option<String> {
        let d: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        if d.is_empty() { None } else { Some(d) }
    };
    if path == "/novel/show.php" {
        let id = parsed
            .query_pairs()
            .find(|(k, _)| k == "id")
            .and_then(|(_, v)| digits(&v))?;
        // #2 means "page 2" (1-based in the URL).
        let page_hint = parsed
            .fragment()
            .and_then(|f| f.parse::<usize>().ok())
            .filter(|n| *n >= 1)
            .map(|n| n - 1);
        return Some(PixivRef::Novel { id, page_hint });
    }
    if let Some(rest) = path.strip_prefix("/novel/series/") {
        return digits(rest).map(|id| PixivRef::Series { id });
    }
    if let Some(rest) = path.strip_prefix("/users/") {
        return digits(rest).map(|id| PixivRef::User { id });
    }
    None
}

fn headers(cookie: &str) -> HashMap<String, String> {
    let mut h = HashMap::new();
    if !cookie.trim().is_empty() {
        h.insert("Cookie".to_string(), cookie.trim().to_string());
    }
    h.insert("Referer".to_string(), "https://www.pixiv.net/".to_string());
    h.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36".to_string(),
    );
    h.insert("x-requested-with".to_string(), "XMLHttpRequest".to_string());
    h.insert("Accept-Language".to_string(), "zh-CN,zh;q=0.9".to_string());
    h
}

/// Pixiv requests are serialized with a random interval (default
/// 3-5s, configurable in settings): the generic engine bucket (2/s,
/// burst 5) is too fast for a logged-in account downloading whole
/// series — that invites rate-limit bans. A fixed interval is itself
/// a bot signature, hence random. Cache hits never reach here, so
/// re-preview/re-download stay fast.
static INTERVAL_MS: std::sync::Mutex<(u64, u64)> = std::sync::Mutex::new((3000, 5000));

pub fn set_interval(min_ms: u64, max_ms: u64) {
    let min = min_ms.min(60_000);
    let max = max_ms.min(60_000).max(min);
    *INTERVAL_MS.lock().unwrap_or_else(|e| e.into_inner()) = (min, max);
}

pub fn interval_ms() -> (u64, u64) {
    *INTERVAL_MS.lock().unwrap_or_else(|e| e.into_inner())
}

fn random_interval() -> std::time::Duration {
    let (min, max) = interval_ms();
    if max <= min {
        return std::time::Duration::from_millis(min);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    std::time::Duration::from_millis(min + nanos % (max - min + 1))
}

async fn throttle() {
    static NEXT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let wait = {
        let mut next = NEXT.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        let slot = match *next {
            Some(t) if t > now => t,
            _ => now,
        };
        *next = Some(slot + random_interval());
        slot.duration_since(now)
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
}

async fn api_get(engine: &Engine, cookie: &str, path: &str) -> Result<Value> {
    throttle().await;
    let url = format!("https://www.pixiv.net{path}");
    let (status, body) = engine.fetch_url(&url, Some(&headers(cookie))).await?;
    if status == 401 || status == 403 {
        return Err(anyhow!(
            "Pixiv 拒绝访问（HTTP {status}）：Cookie 未设置或已过期，请在下载页更新 Pixiv Cookie"
        ));
    }
    let v: Value = serde_json::from_str(&body)
        .map_err(|_| anyhow!("Pixiv 接口返回异常（HTTP {status}），可能被拦截或 Cookie 已过期"))?;
    if v.get("error").and_then(|e| e.as_bool()) == Some(true) {
        let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
        return Err(anyhow!("Pixiv 接口错误：{msg}"));
    }
    Ok(v.get("body").cloned().unwrap_or(Value::Null))
}

pub struct NovelData {
    pub id: String,
    pub title: String,
    pub user_name: String,
    pub content: String,
    pub series_title: Option<String>,
}

pub async fn fetch_novel(engine: &Engine, cookie: &str, id: &str) -> Result<NovelData> {
    let b = api_get(engine, cookie, &format!("/ajax/novel/{id}")).await?;
    let content = b.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string();
    if content.is_empty() {
        return Err(anyhow!(
            "Pixiv 正文为空：Cookie 未设置或已过期，请在下载页更新 Pixiv Cookie"
        ));
    }
    Ok(NovelData {
        id: id.to_string(),
        title: b.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string(),
        user_name: b.get("userName").and_then(|t| t.as_str()).unwrap_or("").to_string(),
        content,
        series_title: b
            .get("seriesNavData")
            .and_then(|n| n.get("title"))
            .and_then(|t| t.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
    })
}

/// Split Pixiv content into pages on [newpage], each page converted
/// to plain paragraphs (markup stripped, line breaks preserved).
pub fn content_pages(novel: &NovelData) -> Vec<Vec<String>> {
    novel
        .content
        .split("[newpage]")
        .map(|page| markup_to_paragraphs(page, &novel.title))
        .collect()
}

fn markup_to_paragraphs(text: &str, title: &str) -> Vec<String> {
    // Order matters: ruby/jumpuri keep their label, images/captions go.
    let mut s = text.to_string();
    s = replace_markup(&s, "[[rb:", "]]", |inner| {
        inner.split('>').next().unwrap_or("").trim().to_string()
    });
    s = replace_markup(&s, "[jumpuri:", "]", |inner| {
        inner.split('>').next().unwrap_or("").trim().to_string()
    });
    s = replace_markup(&s, "[chapter:", "]", |inner| {
        format!("\n{}\n", inner.trim())
    });
    for tag in ["[uploadedimage:", "[pixivimage:", "[caption:", "[[jump:"] {
        let close = if tag.starts_with("[[") { "]]" } else { "]" };
        s = replace_markup(&s, tag, close, |_| String::new());
    }
    let mut paras: Vec<String> = s
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    // The leading [chapter:...] line usually repeats the title.
    if paras.first().map(|p| p == title).unwrap_or(false) {
        paras.remove(0);
    }
    paras
}

fn replace_markup<F: Fn(&str) -> String>(s: &str, open: &str, close: &str, f: F) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let after = &rest[start + open.len()..];
        match after.find(close) {
            Some(end) => {
                out.push_str(&f(&after[..end]));
                rest = &after[end + close.len()..];
            }
            None => {
                out.push_str(&rest[start..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Detect 简体 vs 繁体 by counting distinctive characters.
pub fn detect_script(text: &str) -> &'static str {
    const TRAD: &str = "們這裡麼國時會說過還進遠運邊達選適遺鄰醫釋鐘鐵錢門問間開關聞聲聽職聰聯肅寫實將專屬層屬歲島嶺巖幫幹幾庫應廣廈廳廠廢張強彈彌彎錄徹徵德總憐應懷懼戀戰戲戶拋擔據擋擁擇擊擠擬擴擺擾攏攔攜攝敵數斂斃斷舊書晝曆曉曬會術條來楊構槍樂樁橋機橫檔檢歡權歐歎歡歲歷歸殘殼毀氣沒沖況決況沒淚淨涼減湊湯灣濕滿滾滯漸漁潑潔潛潤潰澆澤濁濃濕濟濤澇淵漁";
    const SIMP: &str = "们这里么国时会说过还进远运边达选适遗邻医释钟铁钱门问间开关闻声听职聪联肃写实将专属层属岁岛岭岩帮干几库应广厦厅厂废张强弹弥弯录彻征德总怜应怀惧恋战戏户抛担据挡拥择击挤拟扩摆扰拢拦携摄敌数敛毙断旧书昼历晓晒会术条来杨构枪乐桩桥机横档检欢权欧叹欢岁历归残壳毁气没冲况决泪净凉减凑汤湾湿满滚滞渐渔泼洁潜润溃浇泽浊浓济涛涝渊";
    let mut trad = 0usize;
    let mut simp = 0usize;
    for c in text.chars() {
        if TRAD.contains(c) {
            trad += 1;
        } else if SIMP.contains(c) {
            simp += 1;
        }
    }
    if trad >= 5 && trad > simp * 2 {
        "繁体"
    } else if simp >= 5 && simp > trad * 2 {
        "简体"
    } else {
        ""
    }
}

fn novel_row(novel: &NovelData, page_hint: Option<usize>) -> PreviewRow {
    let pages = content_pages(novel);
    let multi = pages.len() > 1;
    let mut total = 0usize;
    let page_rows: Vec<PreviewPage> = if multi {
        pages
            .iter()
            .enumerate()
            .map(|(i, paras)| {
                let text: String = paras.concat();
                let script = detect_script(&text).to_string();
                let char_count = paras.iter().map(|p| p.chars().count()).sum();
                total += char_count;
                let label = if script.is_empty() {
                    format!("第{}页", i + 1)
                } else {
                    format!("第{}页·{}", i + 1, script)
                };
                PreviewPage {
                    label,
                    char_count,
                    snippet: crate::download::snippet(paras),
                    paragraphs: paras.clone(),
                    script,
                    checked: page_hint.map(|h| h == i).unwrap_or(true),
                    pixiv: Some(PixivItem { novel_id: novel.id.clone(), page: Some(i) }),
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let (paragraphs, char_count, script) = if multi {
        (Vec::new(), total, String::new())
    } else {
        let paras = pages.into_iter().next().unwrap_or_default();
        let text: String = paras.concat();
        let script = detect_script(&text).to_string();
        let char_count = paras.iter().map(|p| p.chars().count()).sum();
        (paras, char_count, script)
    };
    PreviewRow {
        url: format!("https://www.pixiv.net/novel/show.php?id={}", novel.id),
        ok: true,
        title: novel.title.clone(),
        author: novel.user_name.clone(),
        char_count,
        snippet: if multi {
            format!("共 {} 页", page_rows.len())
        } else {
            crate::download::snippet(&paragraphs)
        },
        paragraphs,
        cached: false,
        error: String::new(),
        script,
        checked: true,
        pixiv: Some(PixivItem {
            novel_id: novel.id.clone(),
            page: if multi { None } else { Some(0) },
        }),
        pages: page_rows,
    }
}

const SERIES_CONTENT_LIMIT: usize = 60;
const PREVIEW_ROW_LIMIT: usize = 300;

/// Resolve one Pixiv link into preview groups. Author pages yield one
/// group per book (series merged, standalone novels separate).
pub async fn resolve(
    engine: &std::sync::Arc<Engine>,
    cookie: &str,
    r: &PixivRef,
) -> Result<Vec<PreviewGroup>> {
    match r {
        PixivRef::Novel { id, page_hint } => {
            let novel = fetch_novel(engine, cookie, id).await?;
            let name = novel
                .series_title
                .clone()
                .unwrap_or_else(|| novel.title.clone());
            Ok(vec![PreviewGroup { name, rows: vec![novel_row(&novel, *page_hint)] }])
        }
        PixivRef::Series { id } => resolve_series(engine, cookie, id).await,
        PixivRef::User { id } => resolve_user(engine, cookie, id).await,
    }
}

async fn resolve_series(
    engine: &std::sync::Arc<Engine>,
    cookie: &str,
    id: &str,
) -> Result<Vec<PreviewGroup>> {
    let detail = api_get(engine, cookie, &format!("/ajax/novel/series/{id}")).await?;
    let name = detail
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let author = detail
        .get("userName")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    let titles = api_get(
        engine,
        cookie,
        &format!("/ajax/novel/series/{id}/content_titles"),
    )
    .await?;
    let chapters: Vec<(String, String)> = titles
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let cid = c.get("id")?.as_str()?.to_string();
                    let title = c.get("title")?.as_str()?.to_string();
                    Some((cid, title))
                })
                .collect()
        })
        .unwrap_or_default();
    if chapters.is_empty() {
        return Err(anyhow!("系列里没有章节（或 Cookie 已过期）"));
    }
    if chapters.len() > SERIES_CONTENT_LIMIT {
        // Big series: metadata rows only, content fetched at download.
        let rows = chapters
            .into_iter()
            .map(|(cid, title)| PreviewRow {
                url: format!("https://www.pixiv.net/novel/show.php?id={cid}"),
                ok: true,
                title,
                author: author.clone(),
                char_count: 0,
                snippet: "大系列：下载时抓取正文".to_string(),
                paragraphs: Vec::new(),
                cached: false,
                error: String::new(),
                script: String::new(),
                checked: true,
                pixiv: Some(PixivItem { novel_id: cid, page: None }),
                pages: Vec::new(),
            })
            .collect();
        return Ok(vec![PreviewGroup { name, rows }]);
    }
    // Fetch chapter contents with bounded concurrency for page rows.
    let mut rows: Vec<PreviewRow> = Vec::new();
    for chunk in chapters.chunks(4) {
        let mut handles = Vec::new();
        for (cid, _title) in chunk {
            let engine = engine.clone();
            let cookie = cookie.to_string();
            let cid = cid.clone();
            handles.push(tokio::spawn(async move {
                fetch_novel(&engine, &cookie, &cid).await
            }));
        }
        for ((cid, title), h) in chunk.iter().zip(handles) {
            match h.await {
                Ok(Ok(novel)) => rows.push(novel_row(&novel, None)),
                Ok(Err(e)) => {
                    let mut row = PreviewRow::failed(
                        &format!("https://www.pixiv.net/novel/show.php?id={cid}"),
                        e.to_string(),
                    );
                    row.title = title.clone();
                    row.author = author.clone();
                    row.pixiv = Some(PixivItem { novel_id: cid.clone(), page: None });
                    rows.push(row);
                }
                Err(e) => rows.push(PreviewRow::failed(
                    &format!("https://www.pixiv.net/novel/show.php?id={cid}"),
                    format!("抓取任务失败：{e}"),
                )),
            }
        }
    }
    Ok(vec![PreviewGroup { name, rows }])
}

async fn resolve_user(
    engine: &std::sync::Arc<Engine>,
    cookie: &str,
    uid: &str,
) -> Result<Vec<PreviewGroup>> {
    let all = api_get(engine, cookie, &format!("/ajax/user/{uid}/profile/all")).await?;
    let mut novel_ids: Vec<String> = all
        .get("novels")
        .and_then(|n| n.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    novel_ids.sort_by_key(|id| id.parse::<u64>().unwrap_or(0));
    if novel_ids.is_empty() {
        return Err(anyhow!(
            "作者页没有小说（或 Cookie 已过期 / R-18 显示未开）"
        ));
    }
    if novel_ids.len() > PREVIEW_ROW_LIMIT {
        novel_ids.truncate(PREVIEW_ROW_LIMIT);
    }
    // Batch metadata: title / series grouping / order / text count.
    let mut metas: Vec<Value> = Vec::new();
    for chunk in novel_ids.chunks(50) {
        let qs: Vec<String> = chunk.iter().map(|id| format!("ids[]={id}")).collect();
        let body = api_get(
            engine,
            cookie,
            &format!("/ajax/user/{uid}/novels?{}", qs.join("&")),
        )
        .await?;
        if let Some(obj) = body.as_object() {
            metas.extend(obj.values().cloned());
        }
    }
    let author = metas
        .first()
        .and_then(|m| m.get("userName"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    // Series order as listed on the author page.
    let series_order: Vec<String> = all
        .get("novelSeries")
        .and_then(|s| s.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.get("id")?.as_str().map(|x| x.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut series_groups: HashMap<String, PreviewGroup> = HashMap::new();
    let mut standalone: Vec<PreviewGroup> = Vec::new();
    let mut sorted = metas;
    sorted.sort_by_key(|m| {
        (
            m.get("seriesId").and_then(|s| s.as_str()).unwrap_or("").to_string(),
            m.get("seriesContentOrder").and_then(|o| o.as_u64()).unwrap_or(0),
            m.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string(),
        )
    });
    // Fetch chapter contents (pages + full text in preview) unless
    // the author has too many novels; then metadata rows only.
    let fetch_content = sorted.len() <= SERIES_CONTENT_LIMIT;
    let mut fetched: HashMap<String, PreviewRow> = HashMap::new();
    if fetch_content {
        let ids: Vec<String> = sorted
            .iter()
            .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(|x| x.to_string()))
            .collect();
        for chunk in ids.chunks(4) {
            let mut handles = Vec::new();
            for cid in chunk {
                let engine = engine.clone();
                let cookie = cookie.to_string();
                let cid = cid.clone();
                handles.push(tokio::spawn(async move {
                    let r = fetch_novel(&engine, &cookie, &cid).await;
                    (cid, r)
                }));
            }
            for h in handles {
                if let Ok((cid, Ok(novel))) = h.await {
                    fetched.insert(cid, novel_row(&novel, None));
                }
            }
        }
    }
    for m in sorted {
        let nid = m.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
        let title = m.get("title").and_then(|t| t.as_str()).unwrap_or("").to_string();
        let row = match fetched.remove(&nid) {
            Some(row) => row,
            None => PreviewRow {
                url: format!("https://www.pixiv.net/novel/show.php?id={nid}"),
                ok: true,
                title: title.clone(),
                author: author.clone(),
                char_count: m.get("textCount").and_then(|c| c.as_u64()).unwrap_or(0) as usize,
                snippet: "作者作品太多：下载时抓取正文".to_string(),
                paragraphs: Vec::new(),
                cached: false,
                error: String::new(),
                script: String::new(),
                checked: true,
                pixiv: Some(PixivItem { novel_id: nid, page: None }),
                pages: Vec::new(),
            },
        };
        match m.get("seriesId").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
            Some(sid) => {
                let sname = m
                    .get("seriesTitle")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                series_groups
                    .entry(sid.to_string())
                    .or_insert_with(|| PreviewGroup { name: sname, rows: Vec::new() })
                    .rows
                    .push(row);
            }
            None => standalone.push(PreviewGroup { name: title, rows: vec![row] }),
        }
    }
    let mut groups: Vec<PreviewGroup> = Vec::new();
    for sid in &series_order {
        if let Some(g) = series_groups.remove(sid) {
            groups.push(g);
        }
    }
    groups.extend(series_groups.into_values());
    groups.extend(standalone);
    Ok(groups)
}

/// Fetch one Pixiv chapter page for the download queue.
pub async fn fetch_item(
    engine: &Engine,
    cookie: &str,
    item: &PixivItem,
) -> Result<ExtractedPage> {
    let novel = fetch_novel(engine, cookie, &item.novel_id).await?;
    let pages = content_pages(&novel);
    let paragraphs: Vec<String> = match item.page {
        Some(i) => pages
            .into_iter()
            .nth(i)
            .ok_or_else(|| anyhow!("Pixiv 章节没有第 {} 页", i + 1))?,
        None => pages.into_iter().flatten().collect(),
    };
    if paragraphs.is_empty() {
        return Err(anyhow!("Pixiv 章节正文为空"));
    }
    let char_count = paragraphs.iter().map(|p| p.chars().count()).sum();
    Ok(ExtractedPage { title: novel.title, paragraphs, char_count })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_urls() {
        assert_eq!(
            parse_pixiv_url("https://www.pixiv.net/novel/show.php?id=29840097#2"),
            Some(PixivRef::Novel { id: "29840097".into(), page_hint: Some(1) })
        );
        assert_eq!(
            parse_pixiv_url("https://www.pixiv.net/novel/series/13011277"),
            Some(PixivRef::Series { id: "13011277".into() })
        );
        assert_eq!(
            parse_pixiv_url("https://www.pixiv.net/users/19546624/novels"),
            Some(PixivRef::User { id: "19546624".into() })
        );
        assert_eq!(parse_pixiv_url("https://www.1006sd.com/article.php?id=1"), None);
        assert_eq!(parse_pixiv_url("https://www.pixiv.net/artworks/123"), None);
    }

    #[test]
    fn markup_and_pages() {
        let novel = NovelData {
            id: "1".into(),
            title: "第一章".into(),
            user_name: "a".into(),
            content: "[chapter:第一章]\n\n她說：「好。」[[rb:漢字 > かんじ]]\n[uploadedimage:123]\n第一頁完。\n[newpage]\n她说：「好。」这是简体页面，们这里么国时会说。".into(),
            series_title: None,
        };
        let pages = content_pages(&novel);
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0], vec!["她說：「好。」漢字", "第一頁完。"]);
        assert_eq!(detect_script(&pages[1].concat()), "简体");
    }
}
