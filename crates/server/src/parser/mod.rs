//! E-book parsing: txt (chardetng + chapter-split regex) and epub (epub-rs).
//! Returns chapter streams; body text is never written to SQLite.

use anyhow::{Context, Result};
use regex::Regex;
use scraper::Html;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

/// Marker line in epub chapter text for an inline image: the rest of the
/// line is the image's path inside the epub (resolved against the chapter
/// file). Chapter text is plain text elsewhere, so a \x01 prefix can never
/// collide with real content. `paragraphs_from_text` turns marker lines
/// into `Paragraph{img}`; `strip_img_markers` removes them before indexing.
pub const IMG_MARKER: &str = "\x01IMG:";

/// Percent-decode `%XX` sequences (UTF-8). Invalid sequences stay as-is.
pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encode a path for use in a URL, keeping `/` and the usual
/// unreserved characters. Used for the images endpoint URL.
pub(crate) fn url_encode_path(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for &b in p.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Resolve an `<img src>` against the directory of the xhtml file that
/// contains it, lexically (no filesystem access): `..` pops, a leading
/// `/` is the epub root. Returns the path as stored in the zip.
fn resolve_epub_path(base_dir: &Path, src: &str) -> String {
    let src = percent_decode(src);
    let joined = if let Some(rest) = src.strip_prefix('/') {
        PathBuf::from(rest)
    } else {
        base_dir.join(&src)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::Normal(c) => out.push(c),
        }
    }
    out.to_string_lossy().replace('\\', "/")
}

/// Turn chapter text (plain lines + `\x01IMG:` marker lines) into the
/// paragraphs the reader renders. `img_base` is the images endpoint
/// prefix, e.g. `/api/books/{id}/images/`.

// ---- vvsolo 通用规则移植（展示层，仅 paragraphs_from_text 用） ----
// 来源：typeset-web/packages/core/src/transforms/{punctuation,space,number,letter}.ts
// 与 pipelines.ts cleanup。只用于展示分段，不改存档正文与搜索索引。
// 不搬的：Quote（跨调用 stateful masking，搬到无状态 Rust 不稳阵）、
// Variant（改中文字形，有搜索风险）、Unicode 转义（txt 里罕见）、
// Chapter/Separator/SerialNumber/English/End（结构类，与段落展示无关）。

/// 全角数字字母 → 半角（vvsolo NumberLetter；全角区与半角区固定差 0xFEE0）。
fn fullwidth_alnum_to_half(c: char) -> char {
    let u = c as u32;
    if (0xFF10..=0xFF19).contains(&u) || (0xFF21..=0xFF3A).contains(&u) || (0xFF41..=0xFF5A).contains(&u) {
        char::from_u32(u - 0xFEE0).unwrap_or(c)
    } else {
        c
    }
}

fn normalize_number_letter(text: &str) -> String {
    text.chars().map(fullwidth_alnum_to_half).collect()
}

static PUNCT_MAP_LOOKUP: LazyLock<std::collections::HashMap<char, char>> =
    // The pairs live here: their only use is building this table.
    LazyLock::new(|| [('-', '—'), ('︐', '，'), ('︑', '、'), ('︒', '。'), ('︓', '：'), ('︔', '；'), ('︕', '！'), ('︖', '？'), ('‛', '`'), ('｀', '`'), ('‐', '—'), ('━', '—'), ('―', '—'), ('─', '—'), ('ー', '—'), ('ˉ', '—'), ('﹣', '－'), ('~', '～'), ('〜', '～'), ('∽', '～'), ('∼', '～'), ('⁓', '～'), ('﹗', '！'), ('!', '！'), ('﹫', '@'), ('＠', '@'), ('﹟', '#'), ('＃', '#'), ('﹩', '$'), ('＄', '$'), ('﹪', '%'), ('％', '%'), ('﹠', '&'), ('＆', '&'), ('﹡', '＊'), ('ꁘ', '＊'), ('(', '（'), ('﹙', '（'), ('﹚', '）'), (')', '）'), ('﹐', '，'), (',', '，'), ('｡', '。'), ('.', '。'), ('．', '。'), ('∶', '：'), ('﹕', '：'), ('︰', '：'), (':', '：'), ('﹔', '；'), (';', '；'), ('､', '、'), ('丶', '、'), ('﹑', '、'), ('﹖', '？'), ('?', '？'), ('⋯', '…'), ('┅', '…'), ('¨', '…'), ('▪', '·'), ('•', '·'), ('‧', '·'), ('・', '·'), ('﹒', '·'), ('ꔷ', '·'), ('︳', '〉'), ('﹛', '｛'), ('﹜', '｝'), ('{', '｛'), ('}', '｝'), ('〝', '“'), ('〞', '”'), ('｢', '“'), ('″', '”'), ('〃', '”'), ('｣', '”'), ('‴', '”'), ('⌈', '「'), ('⌋', '」'), ('﹤', '＜'), ('﹥', '＞'), ('︿', '∧'), ('﹀', '∨'), ('＾', '^'), ('﹦', '='), ('＝', '='), ('﹢', '+'), ('＋', '+'), ('／', '/'), ('﹨', '\\'), ('＼', '\\'), ('｜', '|'), ('︱', '|'), ('¦', '|'), ('‖', '|'), ('＂', '"'), ('‟', '"'), ('′', '\''), ('＇', '\''), ]
        .iter()
        .copied()
        .collect());

static PUNCT_R2A: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"…[，；：、。·`～—？！]+").unwrap()
});
static PUNCT_R2B: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[，；。·`～—？！]+…").unwrap()
});
static PUNCT_R2C: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"。。+|，，+").unwrap()
});
static PUNCT_R3: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"…+").unwrap());
static PUNCT_R4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"……(等[，。！？、])").unwrap());
static PUNCT_R6: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"“：|：“”").unwrap());
static PUNCT_R7: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"、”“").unwrap());
static PUNCT_R8: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"。）。").unwrap());
static PUNCT_R9: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([…。，！？])”[，；：、。·`～—？！]").unwrap()
});
static PUNCT_R10: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([，；：、。·`])[，；：、。·`～—？！]+").unwrap()
});
static PUNCT_R11: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([？！])[，；：、。·`～—]+").unwrap()
});
static PUNCT_R12: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"～[，；：、。·`—？！]+").unwrap()
});
static PUNCT_R13: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[？！]{2,}").unwrap());

/// vvsolo Punctuation R1：连续相同的标点（·、`°—－～：；（）［］｛｝%∧∨〈〉《》）
/// 合并———－～ 成对化，·、`° → ……，其余留单个。
fn merge_repeated_punct(text: &str) -> String {
    // Repeated-punctuation set (was `str::contains`, a linear scan per char).
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, '·' | '、' | '`' | '°' | '—' | '－' | '～' | '：' | '；' | '（' | '）' | '［' | '］' | '｛' | '｝' | '%' | '∧' | '∨' | '〈' | '〉' | '《' | '》') {
            let mut j = i + 1;
            while j < chars.len() && chars[j] == c {
                j += 1;
            }
            if j - i > 1 {
                if matches!(c, '—' | '－' | '～') {
                    out.push(c);
                    out.push(c);
                } else if matches!(c, '·' | '、' | '`' | '°') {
                    out.push_str("……");
                } else {
                    out.push(c);
                }
            } else {
                out.push(c);
            }
            i = j;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// vvsolo Punctuation：先按标点映射表把半角/异体标点逐字映射为全角，
/// 再跑 13 组 rps（合并重复标点、省略号/破折号后缀清理、?! 连用规范化）。
/// 其中第 5 组（跨行的省略号行）只在整章文本层有意义，段落展示层跳过。
fn normalize_punctuation(text: &str) -> String {
    let s: String = text
        .chars()
        .map(|c| PUNCT_MAP_LOOKUP.get(&c).copied().unwrap_or(c))
        .collect();
    // R1：重复标点合并（—－～ 成对化，·、`° → ……，其余留单个）。
    // 不用正则 backreference（Rust regex 不支援 \1），手写扫描连续相同标点。
    // One Cow chain: a step that matches nothing keeps the input Cow
    // borrowed, so only the final into_owned() allocates (was one
    // into_owned() per step). `replace_all` cannot be assigned back into
    // the same Cow directly — its result may borrow the input.
    let mut s: std::borrow::Cow<'_, str> = std::borrow::Cow::Owned(merge_repeated_punct(&s));
    s = replace_cow(s, &PUNCT_R2A, "…");
    s = replace_cow(s, &PUNCT_R2B, "…");
    s = replace_cow(s, &PUNCT_R2C, "…");
    s = replace_cow(s, &PUNCT_R3, "……");
    s = replace_cow(s, &PUNCT_R4, "$1");
    s = replace_cow(s, &PUNCT_R6, "：“");
    s = replace_cow(s, &PUNCT_R7, "”、“");
    s = replace_cow(s, &PUNCT_R8, "）。");
    s = replace_cow(s, &PUNCT_R9, "$1”");
    s = replace_cow(s, &PUNCT_R10, "$1");
    s = replace_cow(s, &PUNCT_R11, "$1");
    s = replace_cow(s, &PUNCT_R12, "～");
    // R13：?! 连用规范化（？ 开头 → ？！/？？？；！ 开头 → ！？/！！！）。
    s = replace_cow(s, &PUNCT_R13, |caps: &regex::Captures| {
        let m = caps.get(0).unwrap().as_str();
        let mut it = m.chars();
        let first = it.next().unwrap_or('？');
        let rest: String = it.collect();
        if first == '？' {
            if rest.contains('！') { "？！".to_string() } else { "？？？".to_string() }
        } else if rest.contains('？') {
            "！？".to_string()
        } else {
            "！！！".to_string()
        }
    });
    s.into_owned()
}

/// Apply one regex replace to a Cow, keeping the Cow borrowed when
/// nothing matched (so a no-op step costs no allocation).
fn replace_cow<'a, R: regex::Replacer>(
    s: std::borrow::Cow<'a, str>,
    re: &Regex,
    replacement: R,
) -> std::borrow::Cow<'a, str> {
    if re.is_match(&s) {
        std::borrow::Cow::Owned(re.replace_all(&s, replacement).into_owned())
    } else {
        s
    }
}

/// 是否中文或全角符号（vvsolo Space 字符组的近似：汉字+假名+注音+全角区）。
fn is_cjk_or_fw(c: char) -> bool {
    matches!(c,
        '\u{2E80}'..='\u{2EFF}'
        | '\u{2F00}'..='\u{2FDF}'
        | '\u{3000}'..='\u{303F}'
        | '\u{3040}'..='\u{309F}'
        | '\u{30A0}'..='\u{30FF}'
        | '\u{3100}'..='\u{312F}'
        | '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{FF00}'..='\u{FFEF}'
        | '\u{20000}'..='\u{2A6DF}'
        | '·' | '–' | '—' | '―' | '…' | '※' | '°' | '‰' | '‱' | '℃' | '℉' | '%' | '&' | '/' | '\\'
    )
}

/// vvsolo Space：删掉汉字/全角标点及 &、/、\\ 左右两侧的多余半角空格。
/// 整段连续空格视作一段，若其任一侧贴着中文/全角符号则整段删掉。
fn normalize_space(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ' ' {
            let start = i;
            while i < chars.len() && chars[i] == ' ' {
                i += 1;
            }
            let prev = if start > 0 { Some(chars[start - 1]) } else { None };
            let next = chars.get(i).copied();
            let adj = prev.map(is_cjk_or_fw).unwrap_or(false)
                || next.map(is_cjk_or_fw).unwrap_or(false);
            if !adj {
                for _ in start..i {
                    out.push(' ');
                }
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// 展示层通用排版：全角数字字母转半角 → 标点修正 → 空格修正。
/// 顺序重要：标点要在断行修正之前跑（半角 . 先变全角 。，断行规则才认得出句末）。
fn apply_typeset(text: &str) -> String {
    let s = normalize_number_letter(text);
    let s = normalize_punctuation(&s);
    normalize_space(&s)
}

/// vvsolo「修正错误换行」breakPairs 的移植
/// （typeset-web/packages/core/src/pipelines.ts，cleanup pipeline）。
/// 网上下载的小说常带源文件定宽硬换行：行尾不是句末标点（。！？…”：；〗】）
/// 的换行视为硬换行，删掉换行把它并回上一行；再加几组引号/省略号周围的修正。
/// 只用于展示分段，不改存档正文与搜索索引。
static WRONG_BREAK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([^。！？…”：；〗】])\n([^\n])").unwrap()
});

fn fix_wrong_line_breaks(block: &str) -> String {
    // 主规则跑两遍（vvsolo 也是两遍；单遍 replace_all 会漏掉相邻的连续断行，
    // 因为一次匹配消耗了行尾字符，下一处断行就对不上）。
    let mut s = block.to_string();
    for _ in 0..2 {
        s = WRONG_BREAK_RE.replace_all(&s, "$1$2").into_owned();
    }
    // 引号/省略号周围的断行修正（vvsolo breakPairs 其余几组）。
    s = s.replace("，”\n", "，”").replace("\n”", "”").replace("…\n…", "……");
    s
}

/// Turn chapter text (plain lines + `\x01IMG:` marker lines) into the
/// paragraphs the reader renders. `img_base` is the images endpoint
/// prefix, e.g. `/api/books/{id}/images/`.
///
/// Reflow: lines are grouped into blocks by blank lines; inside a block the
/// vvsolo wrong-break rule above joins hard-wrapped lines into one flowing
/// paragraph, and only the line breaks it keeps (after sentence-ending
/// punctuation) stay as paragraph boundaries. IMG marker lines are always
/// their own paragraph and never join.
pub fn paragraphs_from_text(text: &str, img_base: &str, reflow: bool) -> Vec<crate::source::Paragraph> {
    let mut paras: Vec<crate::source::Paragraph> = Vec::new();
    let mut block: Vec<String> = Vec::new();
    let flush = |block: &mut Vec<String>, paras: &mut Vec<crate::source::Paragraph>| {
        if block.is_empty() {
            return;
        }
        // reflow=true（txt/缓存纯文本）才做断行合并；epub 行本身就是 HTML block，不合并。
        let joined = if reflow {
            fix_wrong_line_breaks(&block.join("\n"))
        } else {
            block.join("\n")
        };
        for line in joined.lines() {
            let t = line.trim();
            if !t.is_empty() {
                paras.push(crate::source::Paragraph { text: Some(t.to_string()), img: None });
            }
        }
        block.clear();
    };
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            flush(&mut block, &mut paras);
            continue;
        }
        if let Some(p) = t.strip_prefix(IMG_MARKER) {
            flush(&mut block, &mut paras);
            paras.push(crate::source::Paragraph { text: None, img: Some(format!("{}{}", img_base, url_encode_path(p))) });
            continue;
        }
        // 每行先过展示层通用排版（全角转半角→标点→空格），再进块做断行修正。
        block.push(apply_typeset(t));
    }
    flush(&mut block, &mut paras);
    paras
}

/// Remove `\x01IMG:` marker lines so they never pollute the search index.
pub fn strip_img_markers(text: &str) -> String {
    text.lines()
        .filter(|l| !l.trim_start().starts_with(IMG_MARKER))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone)]
pub struct Chapter {
    pub title: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct ParsedBook {
    pub title: String,
    pub author: String,
    pub chapters: Vec<Chapter>,
    /// (bytes, mime) of the epub cover, if the epub declares one.
    pub cover: Option<(Vec<u8>, String)>,
}

/// Covers over this size are skipped (a cover is decoration, not content).
pub const MAX_COVER_BYTES: usize = 5_000_000;

static CHAPTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    // Matches a chapter heading at the START of a line. Trailing text after
    // the heading marker is allowed (e.g. "第一章 开始"); the title is the
    // whole line when it is short, else just the matched marker.
    // Bracketed form ("【第一篇】春之祭", "[第01章] …") is what anthology
    // bodies use for their piece headings; the 目录 listing at the head of
    // the same file uses the bare "第01篇" form instead.
    Regex::new(
                r"(?m)^\s*(第[一二三四五六七八九十百千零〇两0123456789\s]+[章卷回节集部篇辑]|第\d+[章卷回节集部篇辑]|卷[一二三四五六七八九十百千\d\s]+|(?:序[章言]?|楔子|引子|前言|后记|尾声)(?:$|[\s：:、（(\[【])|番外[^\n]{0,40}|Chapter\s+\d+[^\n]{0,40}|CHAPTER\s+\d+[^\n]{0,40}|[【\[]第[一二三四五六七八九十百千零〇两0123456789\s]+[章卷回节集部篇辑][】\]]|【[^\n】]{1,40}】[（(]\d+(?:[-~—]\d+)?[）)]|0\d{2,3}(?:[^\d\s]|\s|$))",
    )
    .unwrap()
});

/// A "目录" marker line: the word alone on its line, optionally followed by
/// a colon (also tolerates a space between 目 and 录, and traditional 錄).
static TOC_MARKER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*目\s*[录錄]\s*[:：]?\s*$").unwrap());

/// A decorative separator line (a short run made mostly of symbols, e.g.
/// a row of ★ or ─): it ends a 目录 listing but is not story content.
fn is_separator_line(line: &str) -> bool {
    let t = line.trim();
    let n = t.chars().count();
    if n == 0 || n > 40 {
        return false;
    }
    let sym = t.chars().filter(|c| !c.is_alphanumeric()).count();
    sym * 2 > n
}

/// Find a leading table-of-contents block. Two shapes:
/// A. A "目录" marker line near the head, followed by a dense run of
///    chapter-heading lines (the listing).
/// B. No marker — the file opens with a dense run of headings (>= 5), e.g.
///    an anthology whose head lists "第一辑… / 番外…" with no 目录 header.
/// A heading line counts as a listing entry only while the next non-blank
/// line is also a heading; a heading followed by real content is a genuine
/// chapter start and ends the block. A heading followed by a separator line
/// is the last listing entry (the separator ends the listing, not the entry).
/// Returns (start, end, keep): the line range, and whether it holds listing
/// entries at all — a bare marker with no listing after it is dropped
/// instead of becoming an empty 目录 chapter.
fn leading_toc_block(lines: &[&str]) -> Option<(usize, usize, bool)> {
    // The 目录 belongs at the head of the file; don't scan the whole book.
    const SEARCH_LINES: usize = 200;
    const MIN_HEADINGS: usize = 5;
    let limit = lines.len().min(SEARCH_LINES);
    let next_nonblank = |mut j: usize| -> Option<usize> {
        while j < lines.len() {
            if !lines[j].trim().is_empty() {
                return Some(j);
            }
            j += 1;
        }
        None
    };
    // Consume a dense run of headings starting at `from` (a heading line
    // itself). Returns (end, count): end is one past the last listing line,
    // count is how many heading lines the run holds.
    let consume_run = |from: usize| -> (usize, usize) {
        let mut end = from;
        let mut count = 0;
        while let Some(j) = next_nonblank(end) {
            if heading_title(lines[j]).is_none() {
                break;
            }
            match next_nonblank(j + 1) {
                Some(k) if heading_title(lines[k]).is_some() => {
                    end = j + 1;
                    count += 1;
                }
                Some(k) if is_separator_line(lines[k]) => {
                    // Last listing entry before a separator: include it.
                    end = k;
                    count += 1;
                    break;
                }
                _ => break,
            }
        }
        (end, count)
    };
    // Case A: explicit 目录 marker.
    if let Some(m) = (0..limit).find(|&i| TOC_MARKER_RE.is_match(lines[i])) {
        let (end, count) = consume_run(m + 1);
        return Some((m, end, count > 0));
    }
    // Case B: the file opens with a dense run of headings.
    let first = (0..limit).find(|&i| heading_title(lines[i]).is_some())?;
    if first > 10 {
        return None;
    }
    let (end, count) = consume_run(first);
    if count < MIN_HEADINGS {
        return None;
    }
    Some((first, end, true))
}

/// Split plain text into chapters. Lines matching the heading regex start a
/// new chapter; leading text before the first heading becomes "前言".
/// A leading 目录 listing becomes ONE "目录" chapter (its lines are the
/// chapter text) instead of one near-empty chapter per listing line — and
/// instead of being dropped outright. A bare 目录 marker with no listing
/// after it is still just dropped (see leading_toc_block).
/// Chapter title for a heading line, if it is one. Whole line when
/// short, else just the heading marker. Zero-padded numeric headings
/// (001/002…) only count on a short line; a long line starting with
/// digits is content.
fn heading_title(line: &str) -> Option<String> {
    let m = CHAPTER_RE.find(line)?;
    let heading = m.as_str().trim();
    let numeric = heading.starts_with('0')
        && heading.chars().nth(1).is_some_and(|c| c.is_ascii_digit());
    // Marker-only headings (001…, 番外…, Chapter N) on a long line are
    // prose that happens to start with the marker, not a heading.
    let marker_only = numeric
        || heading.starts_with("番外")
        || heading.starts_with("Chapter")
        || heading.starts_with("CHAPTER");
    if marker_only && line.trim().chars().count() >= 60 {
        return None;
    }
    let title = if line.trim().chars().count() < 60 {
        line.trim()
    } else {
        heading
    };
    if heading.chars().count() > 1 && title.chars().count() < 60 {
        Some(title.to_string())
    } else {
        None
    }
}

/// Comparison key for heading lines: trimmed, with a trailing
/// "作者：…" dropped (listing entries often omit the author suffix
/// the real chapter heading carries).
fn heading_key(line: &str) -> &str {
    let t = line.trim();
    match t.find("作者") {
        Some(pos) if pos > 0 => t[..pos].trim_end(),
        _ => t,
    }
}

/// Chapter number in a heading line: last digit run, or the Chinese
/// numeral in 第X章 form. None when there is no number.
fn heading_number(line: &str) -> Option<i64> {
    let key = heading_key(line);
    let mut last: Option<i64> = None;
    let mut cur: Option<i64> = None;
    for c in key.chars() {
        if let Some(d) = c.to_digit(10) {
            cur = Some(cur.unwrap_or(0) * 10 + d as i64);
        } else if cur.is_some() {
            last = cur.take();
        }
    }
    if cur.is_some() {
        last = cur;
    }
    if last.is_some() {
        return last;
    }
    let cn = |c: char| "一二三四五六七八九".chars().position(|x| x == c).map(|i| i as i64 + 1);
    let mut chars = key.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '第' {
            let mut n: Option<i64> = None;
            while let Some(&d) = chars.peek() {
                if let Some(v) = cn(d) {
                    n = Some(n.unwrap_or(0) * 10 + v);
                    chars.next();
                } else if d == '十' {
                    n = Some(n.unwrap_or(1) * 10);
                    chars.next();
                } else {
                    break;
                }
            }
            if n.is_some() {
                return n;
            }
        }
    }
    None
}

fn is_numeric_or_bracket(title: &str) -> bool {
    title.starts_with('【')
        || (title.starts_with('0') && title.chars().nth(1).is_some_and(|c| c.is_ascii_digit()))
}

pub fn split_txt_chapters(text: &str) -> Vec<Chapter> {
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut cur_title: Option<String> = None;
    let mut cur_lines: Vec<&str> = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let toc_block = leading_toc_block(&lines);
    let mut idx = 0;
    while idx < lines.len() {
        if let Some((s, e, keep)) = toc_block {
            if idx == s {
                if keep {
                    if let Some(t) = cur_title.take() {
                        chapters.push(Chapter { title: t, text: cur_lines.join("\n") });
                        cur_lines.clear();
                    } else if !cur_lines.is_empty() {
                        chapters.push(Chapter { title: "前言".to_string(), text: cur_lines.join("\n") });
                        cur_lines.clear();
                    }
                    cur_title = Some("目录".to_string());
                    for line in &lines[s..e] {
                        cur_lines.push(line);
                    }
                }
                idx = e;
                continue;
            }
        }
        let line = lines[idx];
        if let Some(title) = heading_title(line) {
            // A dense run of headings with no body between them, inside
            // a chapter, is an index listing the author pasted into the
            // post (e.g. 【书名】（14）…【书名】（3）at the head of chapter
            // 1-2): keep the whole run as body text of the current
            // chapter instead of spawning empty chapters.
            if cur_title.is_some() {
                let mut run_end = idx;
                let mut run_heads: Vec<usize> = Vec::new();
                while run_end < lines.len() {
                    if lines[run_end].trim().is_empty() {
                        run_end += 1;
                    } else if heading_title(lines[run_end]).is_some() {
                        run_heads.push(run_end);
                        run_end += 1;
                    } else {
                        break;
                    }
                }
                if run_heads.len() >= 4 {
                    // A long run is an index listing, full stop. A short
                    // run may end in a genuine chapter (3 listing lines
                    // + 第一章): only demote the prefix whose headings
                    // repeat later in the book (listing entries do;
                    // the real chapter heading is unique).
                    // A short run whose numbers march in one direction
                    // (（14）（13）（12）（11）) is a listing even when the
                    // listed chapters never reappear in the file.
                    let nums: Vec<Option<i64>> =
                        run_heads.iter().map(|&h| heading_number(lines[h])).collect();
                    let monotonic = nums.iter().all(|n| n.is_some())
                        && (nums.windows(2).all(|w| w[0] < w[1])
                            || nums.windows(2).all(|w| w[0] > w[1]));
                    let demote_end = if run_heads.len() >= 6 || monotonic {
                        run_end
                    } else if heading_key(lines[run_heads[0]])
                        == heading_key(lines[*run_heads.last().unwrap()])
                    {
                        // Listing whose last line is the genuine first
                        // chapter repeating the listing's first entry:
                        // demote the listing, keep the chapter.
                        *run_heads.last().unwrap()
                    } else {
                        let mut end = idx;
                        for &h in &run_heads {
                            let key = heading_key(lines[h]);
                            let repeats = lines
                                .iter()
                                .filter(|l| heading_title(l).is_some() && heading_key(l) == key)
                                .count()
                                >= 2;
                            if !repeats {
                                break;
                            }
                            end = h + 1;
                        }
                        end
                    };
                    if demote_end > idx {
                        for l in &lines[idx..demote_end] {
                            cur_lines.push(l);
                        }
                        idx = demote_end;
                        continue;
                    }
                }
            }
            idx += 1;
            // Empty chapter: heading immediately followed by another
            // heading (001标题 then bare 001, no body between). The
            // second heading is redundant — demote it to body text so
            // the body lands under the first title. Only for numeric /
            // bracketed headings; 卷→章 sequences keep both.
            let cur_empty = cur_lines.iter().all(|l| l.trim().is_empty());
            if cur_title.is_some()
                && cur_empty
                && (is_numeric_or_bracket(cur_title.as_deref().unwrap_or(""))
                    || is_numeric_or_bracket(&title))
            {
                cur_lines.push(line);
                continue;
            }
            {
                if let Some(t) = cur_title.take() {
                    chapters.push(Chapter { title: t, text: cur_lines.join("\n") });
                    cur_lines.clear();
                } else if !cur_lines.is_empty() {
                    chapters.push(Chapter { title: "前言".to_string(), text: cur_lines.join("\n") });
                    cur_lines.clear();
                }
                cur_title = Some(title);
                continue;
            }
        }
        idx += 1;
        cur_lines.push(line);
    }
    if let Some(t) = cur_title {
        chapters.push(Chapter { title: t, text: cur_lines.join("\n") });
    } else if !cur_lines.is_empty() {
        chapters.push(Chapter { title: "正文".to_string(), text: cur_lines.join("\n") });
    }
    if chapters.is_empty() {
        chapters.push(Chapter { title: "正文".to_string(), text: String::new() });
    }
    chapters
}

/// Decode raw bytes with chardetng auto-detection (UTF-8 / GBK / Big5 ...).
pub fn decode_bytes(bytes: &[u8]) -> String {
    // Mostly-UTF-8 files with a few stray bad bytes (truncated chars at
    // section joins in downloaded txts) make chardetng guess
    // windows-1252 and mojibake the whole book. If lossy UTF-8 has
    // almost no replacements, it is UTF-8; GBK/Big5 text lossy-decoded
    // as UTF-8 is full of replacements, so this does not steal those.
    let lossy = String::from_utf8_lossy(bytes);
    let replacements = lossy.matches('\u{fffd}').count();
    if replacements == 0 || replacements * 1000 < lossy.chars().count() {
        return lossy.trim_start_matches('\u{feff}').to_string();
    }
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(bytes, true);
    let enc = detector.guess(None, true);
    let (cow, _, _) = enc.decode(bytes);
    cow.into_owned()
}

pub fn parse_txt_bytes(bytes: &[u8], fallback_title: &str) -> ParsedBook {
    let text = decode_bytes(bytes);
    let chapters = split_txt_chapters(&text);
    // Try to guess title/author from the first lines: "书名 作者" patterns are
    // unreliable; keep filename title, empty author.
    ParsedBook { title: fallback_title.to_string(), author: String::new(), chapters, cover: None }
}

pub fn parse_txt_file(path: &Path) -> Result<ParsedBook> {
    let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "未知".to_string());
    Ok(parse_txt_bytes(&bytes, &stem))
}

/// Convert HTML to plain text; `<img>` elements become `\x01IMG:{path}`
/// marker lines, with `src` resolved against the chapter file's directory.
fn html_to_text_with_images(html: &str, base_dir: &Path) -> String {
    let frag = Html::parse_fragment(html);
    let mut out = String::new();
    for node in frag.tree.root().descendants() {
        let v = node.value();
        // Text inside <style>/<script>/<head> is not story content.
        if node.ancestors().any(|a| {
            a.value().as_element().is_some_and(|el| matches!(el.name(), "style" | "script" | "head"))
        }) {
            continue;
        }
        if let Some(text) = v.as_text() {
            out.push_str(text);
            out.push('\n');
        } else if let Some(el) = v.as_element() {
            if el.name() == "img" {
                if let Some(src) = el.attr("src") {
                    let src = src.split(['?', '#']).next().unwrap_or("");
                    if !src.is_empty() && !src.starts_with("data:") {
                        out.push_str(IMG_MARKER);
                        out.push_str(&resolve_epub_path(base_dir, src));
                        out.push('\n');
                    }
                }
            }
        }
    }
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_epub_file(path: &Path) -> Result<ParsedBook> {
    let mut doc = epub::doc::EpubDoc::new(path).with_context(|| format!("open epub {}", path.display()))?;
    let title = doc.get_title().unwrap_or_else(|| {
        path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "未知".into())
    });
    let author = doc.mdata("creator").map(|m| m.value.clone()).unwrap_or_default();
    let n = doc.get_num_chapters();
    // NCX toc labels keyed by content path (flattened): toc order and
    // spine order diverge whenever the toc nests or skips pages, so
    // positional alignment mislabels every chapter after the gap.
    fn flatten_toc(points: &[epub::doc::NavPoint], out: &mut Vec<(std::path::PathBuf, String)>) {
        for p in points {
            let content = p.content.to_string_lossy();
            let content = content.split('#').next().unwrap_or("");
            if !content.is_empty() && !p.label.trim().is_empty() {
                out.push((std::path::PathBuf::from(content), p.label.clone()));
            }
            flatten_toc(&p.children, out);
        }
    }
    let mut toc_labels: Vec<(std::path::PathBuf, String)> = Vec::new();
    flatten_toc(&doc.toc, &mut toc_labels);
    let mut chapters = Vec::with_capacity(n);
    for i in 0..n {
        if !doc.set_current_chapter(i) {
            continue;
        }
        let raw = doc.get_current_str().map(|(s, _mime)| s).unwrap_or_default();
        let base_dir = doc
            .get_current_path()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_default();
        let text = html_to_text_with_images(&raw, &base_dir);
        let spine_path = doc.get_current_path().unwrap_or_default();
        let label = toc_labels
            .iter()
            .find(|(content, _)| spine_path.ends_with(content) || content.ends_with(&spine_path))
            .map(|(_, label)| label.clone())
            .filter(|s| !s.trim().is_empty());
        let title = label.unwrap_or_else(|| format!("第{}章", i + 1));
        chapters.push(Chapter { title, text });
    }
    if chapters.is_empty() {
        anyhow::bail!("epub has no readable spine pages: {}", path.display());
    }
    // EPUB2: <meta name="cover">; EPUB3: manifest properties="cover-image"
    // (both handled by epub-rs). Oversized or non-image covers are skipped.
    let cover = doc
        .get_cover()
        .filter(|(b, m)| b.len() <= MAX_COVER_BYTES && m.starts_with("image/"));
    Ok(ParsedBook { title, author, chapters, cover })
}

pub fn parse_book_file(path: &Path) -> Result<ParsedBook> {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("epub") => parse_epub_file(path),
        Some("txt") => parse_txt_file(path),
        _ => anyhow::bail!("unsupported extension: {}", path.display()),
    }
}

// --- Test helpers: minimal stored-zip epub builder -------------------------

#[cfg(test)]
pub fn test_crc32(data: &[u8]) -> u32 {
    static TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
        let mut t = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            t[i as usize] = c;
        }
        t
    });
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

#[cfg(test)]
pub fn test_stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let crc = test_crc32(data);
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    let cd_size = central.len() as u32;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Minimal EPUB 2.0 with one chapter (containing an inline image) and a
/// declared cover (`<meta name="cover">` + cover.jpg). Shared by the
/// parser, scanner and (via a copy) integration tests.
#[cfg(test)]
pub fn test_epub_with_cover() -> Vec<u8> {
    let opf = r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" unique-identifier="id" version="2.0">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>图册</dc:title><dc:creator>作者</dc:creator><dc:identifier id="id">urn:uuid:test</dc:identifier><meta name="cover" content="cover-img"/></metadata>
<manifest><item id="ch1" href="chapter1.xhtml" media-type="application/xhtml+xml"/><item id="pic" href="images/pic.jpg" media-type="image/jpeg"/><item id="cover-img" href="images/cover.jpg" media-type="image/jpeg"/></manifest>
<spine><itemref idref="ch1"/></spine></package>"#;
    let container = r#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
    let xhtml = r#"<?xml version="1.0" encoding="utf-8"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>第一章</title></head><body><p>第一段文字</p><p><img src="images/pic.jpg" alt="插图"/></p><p>第二段文字</p></body></html>"#;
    test_stored_zip(&[
        ("mimetype", b"application/epub+zip"),
        ("META-INF/container.xml", container.as_bytes()),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/chapter1.xhtml", xhtml.as_bytes()),
        ("OEBPS/images/pic.jpg", b"\xff\xd8\xff\xe0fake-jpeg"),
        ("OEBPS/images/cover.jpg", b"\xff\xd8\xff\xe0fake-cover"),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txt_chapter_split() {
        let text = "第一章 开始\n少年走在路上。\n\n第二章 练功\n他在山洞打坐。\n第3章 下山\n回家了。\n";
        let chs = split_txt_chapters(text);
        assert_eq!(chs.len(), 3);
        assert_eq!(chs[0].title, "第一章 开始");
        assert!(chs[0].text.contains("少年走在路上"));
        assert_eq!(chs[1].title, "第二章 练功");
        assert_eq!(chs[2].title, "第3章 下山");
    }

    #[test]
    fn paragraphs_join_hard_wrapped_lines() {
        // vvsolo「修正错误换行」：源文件定宽硬换行（行尾不是句末标点）要并回一段。
        // 取自线上实测截图的段落：三行硬换行应并成一段，不再出现「城」「省」单字孤行。
        let text = "受害的苦主们也很开心，他们的女儿\n终得复仇，黄泉之下也能安息，整个开封城\n的人都开心，尤其是那些事不关己的平民百姓，平白无故地白吃三天的豪宴，省\n下了一大笔钱。\n\n下了一大笔钱。\n";
        let paras = paragraphs_from_text(text, "/api/books/abc/images/", true);
        assert_eq!(paras.len(), 2, "paras: {paras:?}");
        assert_eq!(
            paras[0].text.as_deref(),
            Some("受害的苦主们也很开心，他们的女儿终得复仇，黄泉之下也能安息，整个开封城的人都开心，尤其是那些事不关己的平民百姓，平白无故地白吃三天的豪宴，省下了一大笔钱。")
        );
        assert_eq!(paras[1].text.as_deref(), Some("下了一大笔钱。"));
        // 行尾是句末标点 。 的换行是真的分段，保留。
        let text2 = "第一句话。\n第二句话。\n";
        let paras2 = paragraphs_from_text(text2, "/api/books/abc/images/", true);
        assert_eq!(paras2.len(), 2);
        assert_eq!(paras2[0].text.as_deref(), Some("第一句话。"));
        assert_eq!(paras2[1].text.as_deref(), Some("第二句话。"));
    }

    #[test]
    fn typeset_general_rules() {
        // vvsolo 通用规则（展示层）：半角标点转全角、全角数字字母转半角、汉字间空格删除。
        assert_eq!(apply_typeset("你好,世界!这是test。"), "你好，世界！这是test。");
        assert_eq!(apply_typeset("第１２３章 ＡＢＣ"), "第123章ABC");
        assert_eq!(apply_typeset("中 文 标 点"), "中文标点");
        // 重复标点合并：。。。→……；？！连用规范化。
        assert_eq!(apply_typeset("真的吗。。。"), "真的吗……");
        assert_eq!(apply_typeset("什么？！"), "什么？！");
    }

    #[test]
    fn txt_no_headings_is_single_chapter() {
        let chs = split_txt_chapters("没有章节标题的纯文本\n第二行");
        assert_eq!(chs.len(), 1);
        assert_eq!(chs[0].title, "正文");
    }

    #[test]
    fn txt_preface_before_first_heading() {
        let chs = split_txt_chapters("作者的话\n写在前面。\n第一章 开始\n正文。");
        assert_eq!(chs[0].title, "前言");
        assert_eq!(chs[1].title, "第一章 开始");
    }

    #[test]
    fn txt_bracketed_headings() {
        // Anthology bodies head their pieces "【第一篇】春之祭" — the
        // bracketed form must split like a bare 第X篇 heading.
        let chs = split_txt_chapters("【第一篇】春之祭\n内容一。\n【第二篇】再续前缘\n内容二。\n");
        assert_eq!(chs.len(), 2);
        assert_eq!(chs[0].title, "【第一篇】春之祭");
        assert!(chs[0].text.contains("内容一"));
        assert_eq!(chs[1].title, "【第二篇】再续前缘");
    }

    #[test]
    fn txt_leading_toc_listing_is_one_chapter() {
        // A file whose head lists "第01篇…" under a 目录 marker while the
        // body uses "【第一篇】…": the listing becomes ONE "目录" chapter
        // (readable, a single entry) — not one near-empty chapter per line,
        // and not dropped outright.
        let text = "内容简介：\n写在前面。\n目录：\n第01篇：【春之祭】作者：甲\n第02篇：【再续前缘】作者：乙\n\n【第一篇】春之祭\n正文一。\n【第二篇】再续前缘\n正文二。\n";
        let chs = split_txt_chapters(text);
        assert_eq!(chs.len(), 4, "titles: {:?}", chs.iter().map(|c| &c.title).collect::<Vec<_>>());
        assert_eq!(chs[0].title, "前言");
        assert_eq!(chs[1].title, "目录");
        assert!(chs[1].text.contains("第01篇"), "目录 text: {:?}", chs[1].text);
        assert!(chs[1].text.contains("第02篇"));
        assert_eq!(chs[2].title, "【第一篇】春之祭");
        assert!(chs[2].text.contains("正文一"));
        assert_eq!(chs[3].title, "【第二篇】再续前缘");
    }

    #[test]
    fn txt_leading_toc_no_marker_is_one_chapter() {
        // No 目录 marker — the file opens with a dense run of "第X辑 /
        // 番外" listing lines, a ★ separator, then the body volumes and
        // chapters: the listing is one "目录" chapter, the body "第X辑"
        // headings are real chapters.
        let text = "第一辑：甲（1-2）作者：甲\n第二辑：乙（1-2）作者：乙\n番外：甲的番外\n番外：乙的番外\n第三辑：丙\n番外：丙的番外\n★★★★★★★★★★\n第一辑：甲（1-2）作者：甲\n第1章 开始\n正文一。\n第2章 继续\n正文二。\n第二辑：乙（1-2）作者：乙\n第1章 开始\n正文三。\n";
        let chs = split_txt_chapters(text);
        let titles: Vec<&str> = chs.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["目录", "第一辑：甲（1-2）作者：甲", "第1章 开始", "第2章 继续", "第二辑：乙（1-2）作者：乙", "第1章 开始"], "titles: {titles:?}");
        assert!(chs[0].text.contains("番外：甲的番外"));
        assert!(chs[0].text.contains("第三辑：丙"));
        assert!(chs[2].text.contains("正文一"));
    }

    #[test]
    fn splits_bracketed_numbered_headings_and_index_cluster() {
        // 【书名】（N）headings; the index cluster inside chapter 1-2
        // (headings with no body between) stays body text.
        let text = "【女友小彤-大学篇】（1-2）作者：承恩\n【女友小彤-大学篇】（1-2）\n作者：承恩\n【女友小彤-大学篇】（14）\n【女友小彤-大学篇】（13）\n【女友小彤-大学篇】（12）\n【女友小彤-大学篇】（11）\n正文一。\n【女友小彤-大学篇】（3）作者：承恩\n正文三。\n【女友小彤-大学篇】（4）作者：承恩\n正文四。\n";
        let chs = split_txt_chapters(text);
        let titles: Vec<&str> = chs.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "【女友小彤-大学篇】（1-2）作者：承恩",
                "【女友小彤-大学篇】（3）作者：承恩",
                "【女友小彤-大学篇】（4）作者：承恩"
            ]
        );
        assert!(chs[0].text.contains("正文一"));
    }

    #[test]
    fn empty_numeric_chapter_demotes_next_heading() {
        let chs = split_txt_chapters("001假装废物丈夫\n\n001\n正文。\n002 调教\n正文二。\n");
        let titles: Vec<&str> = chs.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["001假装废物丈夫", "002 调教"]);
        assert!(chs[0].text.contains("001\n正文"));
    }

    #[test]
    fn bare_word_headings_need_boundary() {
        // Prose starting with 序/前言/后记 is not a heading; the bare
        // words alone (or with a colon/space) are.
        let chs = split_txt_chapters("序幕拉开，他走进大厅。\n正文。\n前言不搭后语地说了半天。\n后记里写道，他后来去了远方。\n");
        assert_eq!(chs.len(), 1, "titles: {:?}", chs.iter().map(|c| &c.title).collect::<Vec<_>>());
        let chs = split_txt_chapters("序章\n正文一。\n后记：完结感言\n正文二。\n");
        let titles: Vec<&str> = chs.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["序章", "后记：完结感言"]);
    }

    #[test]
    fn short_index_cluster_keeps_unique_last_heading() {
        // 3 listing lines (repeated later) + a genuine 第一章: the
        // listing demotes into the current chapter, 第一章 survives.
        let text = "第零章 前情\n正文零。\n第一章 开始\n第二章 继续\n第三章 深入\n第一章 开始\n正文一。\n第二章 继续\n正文二。\n第三章 深入\n正文三。\n";
        let chs = split_txt_chapters(text);
        let titles: Vec<&str> = chs.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["第零章 前情", "第一章 开始", "第二章 继续", "第三章 深入"]);
    }

    #[test]
    fn splits_zero_padded_numeric_headings() {
        let chs = split_txt_chapters(
            "001假装废物丈夫\n正文一。\n001（改）假装废物丈夫\n正文二。\n002 用爱意调教\n正文三。\n",
        );
        let titles: Vec<&str> = chs.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["001假装废物丈夫", "001（改）假装废物丈夫", "002 用爱意调教"]);
        // A long content line starting with digits is not a heading.
        let long = format!("001{}\n正文。", "长".repeat(80));
        let chs = split_txt_chapters(&long);
        assert_eq!(chs.len(), 1);
    }

    #[test]
    fn txt_ji_volume_headings() {
        // "第X辑" is a volume heading, like 第X卷/部.
        let chs = split_txt_chapters("第一辑 开始\n内容一。\n第二辑 继续\n内容二。\n");
        assert_eq!(chs.len(), 2, "titles: {:?}", chs.iter().map(|c| &c.title).collect::<Vec<_>>());
        assert_eq!(chs[0].title, "第一辑 开始");
        assert!(chs[0].text.contains("内容一"));
        assert_eq!(chs[1].title, "第二辑 继续");
    }

    #[test]
    fn txt_toc_marker_without_listing_keeps_chapters() {
        // "目录" followed directly by real chapters (no dense listing):
        // only the marker line itself is dropped, chapters are kept.
        let chs = split_txt_chapters("目录\n第一章 开始\n正文。\n第二章 继续\n正文二。\n");
        assert_eq!(chs.len(), 2, "titles: {:?}", chs.iter().map(|c| &c.title).collect::<Vec<_>>());
        assert_eq!(chs[0].title, "第一章 开始");
        assert_eq!(chs[1].title, "第二章 继续");
    }

    #[test]
    fn gbk_bytes_decode() {
        // "第一章 开始" in GBK
        let bytes = vec![0xB5, 0xDA, 0xD2, 0xBB, 0xD5, 0xC2, 0x20, 0xBF, 0xAA, 0xCA, 0xBC];
        let s = decode_bytes(&bytes);
        assert!(s.contains("第一章"), "decoded: {s}");
        let chs = split_txt_chapters(&s);
        assert_eq!(chs.len(), 1);
    }

    #[test]
    fn utf8_with_stray_bad_bytes_stays_utf8() {
        let mut bytes = "第一章 开始\n正文。".repeat(200).into_bytes();
        bytes.extend_from_slice(&[0xe5, 0x92]); // truncated char
        bytes.extend_from_slice("第二章 继续\n正文。".repeat(200).as_bytes());
        let s = decode_bytes(&bytes);
        assert!(s.contains("第一章"), "decoded head: {}", &s[..60.min(s.len())]);
        assert!(s.contains("第二章"));
    }

    #[test]
    fn broken_epub_errors() {
        let dir = std::env::temp_dir().join("shuku-test-broken.epub");
        std::fs::write(&dir, b"not a zip at all").unwrap();
        assert!(parse_epub_file(&dir).is_err());
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn epub_image_paragraphs() {
        let zip = test_epub_with_cover();
        let path = std::env::temp_dir().join("shuku-test-img.epub");
        std::fs::write(&path, &zip).unwrap();
        let book = parse_epub_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(book.title, "图册");
        assert_eq!(book.chapters.len(), 1);
        // Cover: declared via <meta name="cover">, jpeg bytes.
        let (cover_bytes, cover_mime) = book.cover.as_ref().expect("epub must expose its cover");
        assert_eq!(cover_mime, "image/jpeg");
        assert_eq!(cover_bytes.as_slice(), b"\xff\xd8\xff\xe0fake-cover");
        let text = &book.chapters[0].text;
        assert!(text.contains(&format!("{IMG_MARKER}OEBPS/images/pic.jpg")), "chapter text: {text:?}");
        assert!(text.contains("第一段文字"));
        // Paragraphs: head <title> text (pre-existing html_to_text
        // behaviour), text, image, text — the marker never leaks into text.
        let paras = paragraphs_from_text(text, "/api/books/abc/images/", false);
        assert_eq!(paras.len(), 4);
        assert_eq!(paras[0].text.as_deref(), Some("第一章"));
        assert_eq!(paras[1].text.as_deref(), Some("第一段文字"));
        assert_eq!(paras[2].img.as_deref(), Some("/api/books/abc/images/OEBPS/images/pic.jpg"));
        assert_eq!(paras[3].text.as_deref(), Some("第二段文字"));
        // Indexing strips the marker line entirely.
        let clean = strip_img_markers(text);
        assert!(!clean.contains(IMG_MARKER));
        assert!(clean.contains("第一段文字") && clean.contains("第二段文字"));
        // Relative resolution: ../ and leading /.
        assert_eq!(resolve_epub_path(Path::new("OEBPS/text"), "../images/a.jpg"), "OEBPS/images/a.jpg");
        assert_eq!(resolve_epub_path(Path::new("OEBPS/text"), "/images/b.jpg"), "images/b.jpg");
        assert_eq!(resolve_epub_path(Path::new("OEBPS/text"), "images/my%20pic.jpg"), "OEBPS/text/images/my pic.jpg");
    }
}
