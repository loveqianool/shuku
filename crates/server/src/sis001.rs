//! SiS001 （第一会所） plugin: Discuz thread pages.
//!
//! A thread URL resolves to the main post plus long follow-up posts
//! （借楼续章）: chapter posts run to thousands of chars, comments to
//! tens, so length separates them. Threads can run to dozens of
//! comment pages, so scanning stops after several pages with no long
//! post (with a visible warning row when it stops early). Content
//! loads lazily per chapter, like Pixiv/cool18. No login needed;
//! the site sometimes serves a JS browser-check page, which is
//! reported as an error instead of parsed as content.

use crate::download::{clean_paragraphs, ExtractedPage};
use crate::pixiv::{PreviewGroup, PreviewRow};
use crate::source::Engine;
use anyhow::{anyhow, Result};
use scraper::{Html, Selector};
use std::collections::HashMap;
use std::sync::Arc;

pub fn parse_sis001_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?;
    if host != "sis001.com" && !host.ends_with(".sis001.com") {
        return None;
    }
    // viewthread.php?tid=NNN or thread-NNN-page-1.html
    let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    if let Some(tid) = params.get("tid").filter(|t| t.chars().all(|c| c.is_ascii_digit()) && !t.is_empty()) {
        return Some(tid.clone());
    }
    let path = parsed.path();
    let rest = path.rsplit('/').next()?.strip_prefix("thread-")?;
    let tid: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if tid.is_empty() { None } else { Some(tid) }
}

/// Chapter reference carried in preview rows / download items:
/// "tid:page:pid" (page = thread page the post sits on).
fn make_ref(tid: &str, page: usize, pid: &str) -> String {
    format!("{tid}:{page}:{pid}")
}

fn parse_ref(r: &str) -> Option<(String, usize, String)> {
    let mut it = r.split(':');
    let tid = it.next()?.to_string();
    let page: usize = it.next()?.parse().ok()?;
    let pid = it.next()?.to_string();
    Some((tid, page, pid))
}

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
        return Err(anyhow!("sis001 返回 HTTP {status}"));
    }
    if body.contains("Checking your browser") {
        return Err(anyhow!("sis001 弹了浏览器验证，稍等一会再试"));
    }
    Ok(body)
}

fn thread_url(tid: &str, page: usize) -> String {
    format!("https://n.sis001.com/bbs/viewthread.php?tid={tid}&page={page}&styleid=24")
}

struct Post {
    pid: String,
    author: String,
    paragraphs: Vec<String>,
    char_count: usize,
}

struct ThreadPage {
    title: String,
    total_pages: usize,
    posts: Vec<Post>,
}

fn parse_page(html: &str) -> ThreadPage {
    let doc = Html::parse_document(html);
    // <title>【书名】作者：x - 版区 - SiS001! Board ...</title>
    let title = doc
        .select(&Selector::parse("title").unwrap())
        .next()
        .map(|e| {
            let t = e.text().collect::<String>();
            t.split(" - ").next().unwrap_or("").trim().to_string()
        })
        .unwrap_or_default();
    // <div class="pages"><em>&nbsp;70&nbsp;</em> = total pages.
    let total_pages = doc
        .select(&Selector::parse(".pages em").unwrap())
        .next()
        .and_then(|e| e.text().collect::<String>().trim().parse::<usize>().ok())
        .unwrap_or(1);
    // Each post: table#pidNNN with td.postauthor cite a (author) and
    // div.t_msgfont (body; nested duplicate-id div in some styles,
    // take the outermost = first in document order per table).
    let mut posts = Vec::new();
    for table in doc.select(&Selector::parse("table[id^=\"pid\"]").unwrap()) {
        let Some(pid) = table.value().id().and_then(|i| i.strip_prefix("pid")) else { continue };
        let author = table
            .select(&Selector::parse("td.postauthor cite a").unwrap())
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        let Some(body) = table.select(&Selector::parse("div.t_msgfont").unwrap()).next() else {
            continue;
        };
        let inner = body.inner_html();
        let text = inner
            .replace("<br />", "\n")
            .replace("<br/>", "\n")
            .replace("<br>", "\n");
        let frag = Html::parse_fragment(&text);
        let plain: String = frag.root_element().text().collect();
        let paragraphs = clean_paragraphs(plain.lines().map(|l| l.to_string()).collect());
        let char_count = crate::download::paragraphs_char_count(&paragraphs);
        posts.push(Post { pid: pid.to_string(), author, paragraphs, char_count });
    }
    ThreadPage { title, total_pages, posts }
}

/// Chapter posts vs comments: comments run to tens of chars.
const CHAPTER_MIN_CHARS: usize = 2000;
/// Stop scanning after this many consecutive pages with no chapter.
const EMPTY_PAGE_LIMIT: usize = 5;
const MAX_SCAN_PAGES: usize = 30;

fn row_title(post: &Post, fallback: &str) -> String {
    // First meaningful line, skipping a bare 借楼 marker.
    for line in &post.paragraphs {
        let t = line.trim();
        if t.is_empty() || t == "借楼" {
            continue;
        }
        let mut title: String = t.chars().take(40).collect();
        if t.chars().count() > 40 {
            title.push('…');
        }
        return title;
    }
    fallback.to_string()
}

pub async fn resolve(engine: &Arc<Engine>, tid: &str) -> Result<Vec<PreviewGroup>> {
    let mut rows: Vec<PreviewRow> = Vec::new();
    let mut group_name = String::new();
    let mut total_pages = 1usize;
    let mut empty_streak = 0usize;
    let mut scanned = 0usize;
    for page in 1..=MAX_SCAN_PAGES {
        if page > total_pages && page > 1 {
            break;
        }
        let html = match fetch_html(engine, &thread_url(tid, page)).await {
            Ok(html) => html,
            Err(e) if page > 1 && !rows.is_empty() => {
                rows.push(PreviewRow::failed(
                    &thread_url(tid, page),
                    format!("第 {page} 页起获取失败，后面可能还有续章：{e}"),
                ));
                break;
            }
            Err(e) => return Err(e),
        };
        scanned = page;
        let tp = parse_page(&html);
        if page == 1 {
            group_name = tp.title.clone();
            total_pages = tp.total_pages;
            if tp.posts.is_empty() {
                return Err(anyhow!("sis001 帖子正文没找到（页面结构可能变了）"));
            }
        }
        let mut found = 0usize;
        for (i, post) in tp.posts.iter().enumerate() {
            let is_main = page == 1 && i == 0;
            if !is_main && post.char_count < CHAPTER_MIN_CHARS {
                continue;
            }
            found += 1;
            rows.push(PreviewRow {
                url: thread_url(tid, page),
                title: if is_main { tp.title.clone() } else { row_title(post, &tp.title) },
                author: post.author.clone(),
                char_count: post.char_count,
                sis001: Some(make_ref(tid, page, &post.pid)),
                ..Default::default()
            });
        }
        if found == 0 {
            empty_streak += 1;
            if empty_streak >= EMPTY_PAGE_LIMIT {
                break;
            }
        } else {
            empty_streak = 0;
        }
        if page >= total_pages {
            break;
        }
    }
    if scanned < total_pages {
        rows.push(PreviewRow::failed(
            &thread_url(tid, scanned + 1),
            format!("只扫了前 {scanned} 页（共 {total_pages} 页），后面可能还有续章"),
        ));
    }
    Ok(vec![PreviewGroup { name: group_name, rows }])
}

async fn fetch_post(engine: &Engine, r: &str) -> Result<(String, Post)> {
    let (tid, page, pid) = parse_ref(r).ok_or_else(|| anyhow!("sis001 章节引用异常：{r}"))?;
    let html = fetch_html(engine, &thread_url(&tid, page)).await?;
    let tp = parse_page(&html);
    let post = tp
        .posts
        .into_iter()
        .find(|p| p.pid == pid)
        .ok_or_else(|| anyhow!("sis001 帖子 {pid} 没找到（可能被删或页码变了）"))?;
    if post.paragraphs.is_empty() {
        return Err(anyhow!("sis001 帖子正文为空"));
    }
    Ok((tp.title, post))
}

/// Load one chapter's full text (lazy preview click).
pub async fn fetch_one_row(engine: &Arc<Engine>, r: &str) -> Result<PreviewRow> {
    let (tid, page, _) = parse_ref(r).ok_or_else(|| anyhow!("sis001 章节引用异常：{r}"))?;
    let (title, post) = fetch_post(engine, r).await?;
    crate::download::cache_put(
        crate::download::sis001_cache_key(r),
        &ExtractedPage::new(title.clone(), post.paragraphs.clone()),
    );
    Ok(PreviewRow {
        url: thread_url(&tid, page),
        title: row_title(&post, &title),
        author: post.author,
        char_count: post.char_count,
        snippet: crate::download::snippet(&post.paragraphs),
        paragraphs: post.paragraphs,
        page_count: 1,
        sis001: Some(r.to_string()),
        ..Default::default()
    })
}

/// Fetch one chapter for the download queue.
pub async fn fetch_item(engine: &Engine, r: &str) -> Result<ExtractedPage> {
    let (title, post) = fetch_post(engine, r).await?;
    Ok(ExtractedPage::new(row_title(&post, &title), post.paragraphs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_urls() {
        assert_eq!(
            parse_sis001_url("https://n.sis001.com/bbs/viewthread.php?tid=3085161&extra=page%3D1&page=1&styleid=24"),
            Some("3085161".into())
        );
        assert_eq!(parse_sis001_url("https://n.sis001.com/bbs/thread-3085161-2-1.html"), Some("3085161".into()));
        assert_eq!(parse_sis001_url("https://www.cool18.com/bbs4/index.php?tid=1"), None);
        assert_eq!(parse_sis001_url("https://n.sis001.com/bbs/index.php"), None);
    }

    #[test]
    fn parse_thread_page() {
        let html = r#"<html><head><title>【某书】作者：甲 - 乱伦迷情区 -  SiS001! Board</title></head><body>
        <div class="pages"><em>&nbsp;70&nbsp;</em><strong>1</strong></div>
        <table id="pid111"><tr><td class="postauthor"><cite><a href="space.php?uid=1">楼主</a></cite></td>
        <td><div id="postmessage_111" class="t_msgfont"><div id="postmessage_111" class="t_msgfont noSelect">第一章<br />正文第一段。<br />正文第二段。</div></div></td></tr></table>
        <table id="pid112"><tr><td class="postauthor"><cite><a href="space.php?uid=2">路人</a></cite></td>
        <td><div id="postmessage_112" class="t_msgfont">写得好。</div></td></tr></table>
        </body></html>"#;
        let tp = parse_page(html);
        assert_eq!(tp.title, "【某书】作者：甲");
        assert_eq!(tp.total_pages, 70);
        assert_eq!(tp.posts.len(), 2);
        assert_eq!(tp.posts[0].author, "楼主");
        assert_eq!(tp.posts[0].paragraphs, vec!["第一章", "正文第一段。", "正文第二段。"]);
        assert_eq!(tp.posts[1].char_count, 4);
    }
}
