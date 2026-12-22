//! Cool18 （禁忌书屋） plugin: search pages and thread pages.
//!
//! A search URL resolves to one metadata row per result thread
//! (oldest first). A thread URL resolves to the main post plus its
//! chapter follow-ups （跟帖续章）: the achildlist API lists replies,
//! where chapter posts are long (size well above comment size 0).
//! Content loads lazily per chapter, like Pixiv.

use crate::download::{clean_paragraphs, ExtractedPage};
use crate::pixiv::{PreviewGroup, PreviewRow};
use crate::source::Engine;
use anyhow::{anyhow, Result};
use scraper::{Html, Selector};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub enum Cool18Ref {
    Search { bbs: String, keywords: String },
    Thread { bbs: String, tid: String },
}

pub fn parse_cool18_url(url: &str) -> Option<Cool18Ref> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?;
    if host != "cool18.com" && !host.ends_with(".cool18.com") {
        return None;
    }
    let bbs = parsed
        .path_segments()
        .and_then(|mut s| s.next())
        .filter(|s| s.starts_with("bbs"))
        .unwrap_or("bbs4")
        .to_string();
    let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    match params.get("act").map(|s| s.as_str()) {
        Some("threadview") => params
            .get("tid")
            .filter(|t| !t.is_empty())
            .map(|tid| Cool18Ref::Thread { bbs, tid: tid.clone() }),
        Some("threadsearch") => params
            .get("keywords")
            .filter(|k| !k.is_empty())
            .map(|keywords| Cool18Ref::Search { bbs, keywords: keywords.clone() }),
        _ => None,
    }
}

/// Board segment of a cool18 URL ("bbs4" default), for cache keys
/// and fetch calls that only carry the thread id.
pub fn bbs_of(url: &str) -> String {
    match parse_cool18_url(url) {
        Some(Cool18Ref::Thread { bbs, .. }) => bbs,
        Some(Cool18Ref::Search { bbs, .. }) => bbs,
        None => "bbs4".to_string(),
    }
}

/// Serialized requests with a random 1-2s interval, same spirit as
/// the Pixiv throttle (no login here, but stay polite).
static THROTTLE: crate::download::Throttle = crate::download::Throttle::new();

async fn throttle() -> tokio::sync::MutexGuard<'static, Option<std::time::Instant>> {
    THROTTLE
        .wait(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0);
            std::time::Duration::from_millis(1000 + nanos % 1001)
        })
        .await
}

async fn fetch_html(engine: &Engine, url: &str) -> Result<String> {
    let _guard = throttle().await;
    let mut headers = HashMap::new();
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
    );
    headers.insert("Accept-Language".to_string(), "zh-CN,zh;q=0.9".to_string());
    let (status, body) = engine.fetch_url(url, Some(&headers)).await?;
    if status != 200 {
        return Err(anyhow!("cool18 返回 HTTP {status}"));
    }
    Ok(body)
}

fn thread_url(bbs: &str, tid: &str) -> String {
    format!("https://www.cool18.com/{bbs}/index.php?app=forum&act=threadview&tid={tid}")
}

struct SearchHit {
    tid: String,
    title: String,
    poster: String,
}

fn parse_search(html: &str) -> Vec<SearchHit> {
    let doc = Html::parse_document(html);
    let li_sel = Selector::parse("ul.thread-list li.l-m1").unwrap();
    let a_sel = Selector::parse("a").unwrap();
    let font_sel = Selector::parse("font").unwrap();
    let mut hits = Vec::new();
    for li in doc.select(&li_sel) {
        let Some(a) = li.select(&a_sel).next() else { continue };
        let Some(href) = a.value().attr("href") else { continue };
        let Some(tid) = href
            .split("tid=")
            .nth(1)
            .map(|s| s.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        let title: String = a.text().collect::<String>().trim().to_string();
        let poster = li
            .select(&font_sel)
            .next()
            .map(|f| f.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        if !title.is_empty() {
            hits.push(SearchHit { tid, title, poster });
        }
    }
    hits
}

pub struct ThreadData {
    pub title: String,
    pub poster: String,
    pub paragraphs: Vec<String>,
}

fn parse_thread(html: &str) -> Result<ThreadData> {
    let doc = Html::parse_document(html);
    let title_sel = Selector::parse(".main-title").unwrap();
    let title = doc
        .select(&title_sel)
        .next()
        .map(|e| e.text().collect::<String>().trim().to_string())
        .unwrap_or_default();
    let sender_sel = Selector::parse(".sender a").unwrap();
    let poster = doc
        .select(&sender_sel)
        .next()
        .map(|e| e.text().collect::<String>().trim().to_string())
        .unwrap_or_default();
    let pre_sel = Selector::parse(".post-content pre").unwrap();
    let pre = doc
        .select(&pre_sel)
        .next()
        .ok_or_else(|| anyhow!("cool18 帖子正文没找到（页面结构可能变了）"))?;
    // Body paragraphs are separated by empty <p></p> markers.
    let inner = pre.inner_html();
    let text = inner
        .replace("<p></p>", "\n")
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n");
    let frag = Html::parse_fragment(&text);
    let plain: String = frag.root_element().text().collect();
    let paragraphs = clean_paragraphs(plain.lines().map(|l| l.to_string()).collect());
    if paragraphs.is_empty() {
        return Err(anyhow!("cool18 帖子正文为空"));
    }
    Ok(ThreadData { title, poster, paragraphs })
}

struct Followup {
    tid: String,
    subject: String,
    username: String,
}

/// Chapter follow-ups: long replies (comments report size 0).
const FOLLOWUP_MIN_SIZE: u64 = 2000;

async fn fetch_followups(engine: &Engine, bbs: &str, tid: &str) -> Result<Vec<Followup>> {
    let url = format!("https://www.cool18.com/{bbs}/index.php?app=forum&act=achildlist&tid={tid}");
    let body = fetch_html(engine, &url).await?;
    let v: serde_json::Value = serde_json::from_str(&body)
        .map_err(|_| anyhow!("cool18 跟帖列表返回异常，续章可能没列全"))?;
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow!("cool18 跟帖列表返回异常，续章可能没列全"))?;
    let mut out: Vec<Followup> = arr
        .iter()
        .filter_map(|item| {
            let size = item
                .get("size")
                .and_then(|s| s.as_str())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if size < FOLLOWUP_MIN_SIZE {
                return None;
            }
            Some(Followup {
                tid: item.get("tid")?.as_str()?.to_string(),
                subject: item.get("subject")?.as_str()?.trim().to_string(),
                username: item
                    .get("username")
                    .and_then(|u| u.as_str())
                    .unwrap_or("")
                    .to_string(),
            })
        })
        .collect();
    // Posting order is chapter order.
    out.sort_by_key(|f| f.tid.parse::<u64>().unwrap_or(0));
    Ok(out)
}

fn metadata_row(bbs: &str, tid: &str, title: String, author: String) -> PreviewRow {
    PreviewRow {
        url: thread_url(bbs, tid),
        title,
        author,
        cool18: Some(tid.to_string()),
        ..Default::default()
    }
}

fn loaded_row(bbs: &str, tid: &str, data: ThreadData) -> PreviewRow {
    PreviewRow {
        url: thread_url(bbs, tid),
        title: data.title,
        author: data.poster,
        char_count: crate::download::paragraphs_char_count(&data.paragraphs),
        snippet: crate::download::snippet(&data.paragraphs),
        paragraphs: data.paragraphs,
        page_count: 1,
        cool18: Some(tid.to_string()),
        ..Default::default()
    }
}

pub async fn resolve(engine: &Arc<Engine>, r: &Cool18Ref) -> Result<Vec<PreviewGroup>> {
    match r {
        Cool18Ref::Search { bbs, keywords } => {
            let mut hits: Vec<SearchHit> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for page in 1..=5 {
                let url = format!(
                    "https://www.cool18.com/{bbs}/index.php?action=search&bbsdr={bbs}&act=threadsearch&app=forum&keywords={}&submit=%E6%9F%A5%E8%AF%A2&p={page}",
                    urlencoding(keywords)
                );
                let html = match fetch_html(engine, &url).await {
                    Ok(html) => html,
                    // A later page failing must not discard results
                    // already collected; first page failing is fatal.
                    Err(_) if page > 1 && !hits.is_empty() => break,
                    Err(e) => return Err(e),
                };
                let page_hits = parse_search(&html);
                let mut added = 0;
                for hit in page_hits {
                    if seen.insert(hit.tid.clone()) {
                        hits.push(hit);
                        added += 1;
                    }
                }
                if added == 0 {
                    break;
                }
            }
            if hits.is_empty() {
                return Err(anyhow!("cool18 搜索没有结果：{keywords}"));
            }
            // Search lists newest first; books read oldest first.
            hits.reverse();
            let rows = hits
                .into_iter()
                .map(|h| metadata_row(bbs, &h.tid, h.title, h.poster))
                .collect();
            Ok(vec![PreviewGroup { name: keywords.clone(), rows }])
        }
        Cool18Ref::Thread { bbs, tid } => {
            let html = fetch_html(engine, &thread_url(bbs, tid)).await?;
            let data = parse_thread(&html)?;
            match fetch_followups(engine, bbs, tid).await {
                Ok(followups) if followups.is_empty() => Ok(vec![PreviewGroup {
                    name: data.title.clone(),
                    rows: vec![loaded_row(bbs, tid, data)],
                }]),
                Ok(followups) => {
                    let mut rows =
                        vec![metadata_row(bbs, tid, data.title.clone(), data.poster)];
                    for f in followups {
                        rows.push(metadata_row(bbs, &f.tid, f.subject, f.username));
                    }
                    Ok(vec![PreviewGroup { name: data.title, rows }])
                }
                // Follow-up list failed: show the main post plus a
                // visible warning instead of pretending it is complete.
                Err(e) => Ok(vec![PreviewGroup {
                    name: data.title.clone(),
                    rows: vec![
                        loaded_row(bbs, tid, data),
                        PreviewRow::failed(
                            &thread_url(bbs, tid),
                            format!("跟帖续章列表获取失败，续章可能没列全：{e}"),
                        ),
                    ],
                }]),
            }
        }
    }
}

/// Load one thread's full text (lazy preview click).
pub async fn fetch_one_row(engine: &Arc<Engine>, bbs: &str, tid: &str) -> Result<PreviewRow> {
    let html = fetch_html(engine, &thread_url(bbs, tid)).await?;
    let data = parse_thread(&html)?;
    // Populate the download cache so downloading a previewed chapter
    // does not fetch it again.
    crate::download::cache_put(
        crate::download::cool18_cache_key(bbs, tid),
        &ExtractedPage::new(data.title.clone(), data.paragraphs.clone()),
    );
    Ok(loaded_row(bbs, tid, data))
}

/// Fetch one thread for the download queue.
pub async fn fetch_item(engine: &Engine, bbs: &str, tid: &str) -> Result<ExtractedPage> {
    let html = fetch_html(engine, &thread_url(bbs, tid)).await?;
    let data = parse_thread(&html)?;
    Ok(ExtractedPage::new(data.title, data.paragraphs))
}

fn urlencoding(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_urls() {
        assert_eq!(
            parse_cool18_url(
                "https://www.cool18.com/bbs4/index.php?action=search&bbsdr=bbs4&act=threadsearch&app=forum&keywords=%E5%A5%B3%E5%8F%8B%E5%B0%8F%E5%BD%A4&submit=%E6%9F%A5%E8%AF%A2"
            ),
            Some(Cool18Ref::Search { bbs: "bbs4".into(), keywords: "女友小彤".into() })
        );
        assert_eq!(
            parse_cool18_url(
                "https://www.cool18.com/bbs4/index.php?app=forum&act=threadview&tid=14655366"
            ),
            Some(Cool18Ref::Thread { bbs: "bbs4".into(), tid: "14655366".into() })
        );
        assert_eq!(parse_cool18_url("https://www.pixiv.net/novel/show.php?id=1"), None);
        assert_eq!(parse_cool18_url("https://www.cool18.com/bbs4/index.php"), None);
    }

    #[test]
    fn parse_search_and_thread() {
        let search = r#"<ul class="post-list thread-list">
        <li class="l-m1"><a href="index.php?app=forum&act=threadview&tid=14648890"><b>【<span class='keyword'>女</span>友小彤-大学篇】（14）作者：承恩</b></a>- <font color="black">红魔留名</font><i> 11/30/26 </i></li>
        </ul>"#;
        let hits = parse_search(search);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].tid, "14648890");
        assert_eq!(hits[0].title, "【女友小彤-大学篇】（14）作者：承恩");
        assert_eq!(hits[0].poster, "红魔留名");

        let thread = r#"<h1 class="main-title">【某书】（1）作者：甲</h1>
        <span class="sender">送交者: <a href='/x'>乙</a> 于 2026-01-01</span>
        <div class="post-content"><div class="content-section"><pre>
【某书】（1）<p></p>    第一段文字。<p></p>    第二段文字。
</pre></div></div>"#;
        let data = parse_thread(thread).unwrap();
        assert_eq!(data.title, "【某书】（1）作者：甲");
        assert_eq!(data.poster, "乙");
        assert_eq!(data.paragraphs, vec!["【某书】（1）", "第一段文字。", "第二段文字。"]);
    }
}
