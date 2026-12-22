import { createSignal, For, Show, onCleanup, type Component } from "solid-js";
import { api, type SearchScope, type Suggestion } from "../lib/api";
import { createPagedList, createSeq } from "../lib/common";

// snippet 安全渲染：后端把正文转义后用 <em> 包高亮词。前端不直接
// innerHTML，只认 <em>…</em>，其余一律当文本（实体先解码再以文本节点
// 渲染，解码出的 < 也只是文字）。后端哪天漏转义，这里也不会执行。
function decodeEntities(s: string): string {
  return s
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">")
    .replace(/&quot;/g, '"')
    .replace(/&#0?39;|&#x27;/gi, "'")
    .replace(/&#(\d+);/g, (_, n: string) => String.fromCodePoint(Number(n)))
    .replace(/&amp;/g, "&");
}

function Snippet(props: { html: string }) {
  const parts = () => {
    const out: { text: string; em: boolean }[] = [];
    const re = /<em>([\s\S]*?)<\/em>/g;
    let last = 0;
    let m: RegExpExecArray | null;
    while ((m = re.exec(props.html)) !== null) {
      if (m.index > last) out.push({ text: decodeEntities(props.html.slice(last, m.index)), em: false });
      out.push({ text: decodeEntities(m[1]), em: true });
      last = m.index + m[0].length;
    }
    if (last < props.html.length) out.push({ text: decodeEntities(props.html.slice(last)), em: false });
    return out;
  };
  return (
    <p>
      <For each={parts()}>{(p) => (p.em ? <em>{p.text}</em> : <>{p.text}</>)}</For>
    </p>
  );
}

const SearchPage: Component = () => {
  const [q, setQ] = createSignal("");
  const [scope, setScope] = createSignal<SearchScope>("all");
  const [searched, setSearched] = createSignal(false);
  const [suggestions, setSuggestions] = createSignal<Suggestion[]>([]);
  const [showSuggest, setShowSuggest] = createSignal(false);
  let suggestTimer: ReturnType<typeof setTimeout> | undefined;
  let blurTimer: ReturnType<typeof setTimeout> | undefined;
  // 联想序号守卫：防抖后先发的请求可能后到，旧结果不覆盖新输入的；
  // 清空输入/点选/开始搜索/失焦时 invalidate，在途联想回来也不再冒出。
  const suggestSeq = createSeq();
  onCleanup(() => {
    clearTimeout(suggestTimer);
    clearTimeout(blurTimer);
  });

  const invalidateSuggest = () => {
    suggestSeq.invalidate();
    clearTimeout(suggestTimer);
  };

  // 已提交的搜索条件：加载更多按它翻页，不受之后改输入框/范围影响。
  let submitted = { q: "", scope: "all" as SearchScope };
  const paged = createPagedList((page) => api.search(submitted.q, submitted.scope, page, 20));
  const { items: hits, total, loading, loadingMore, error } = paged;

  const onInput = (v: string) => {
    setQ(v);
    invalidateSuggest();
    if (!v.trim()) {
      setSuggestions([]);
      setShowSuggest(false);
      return;
    }
    // 防抖 200ms：书名/作者联想（也覆盖拼音，如 xiuxian）。
    suggestTimer = setTimeout(() => {
      const seq = suggestSeq.next();
      const query = v.trim();
      api.suggest(query)
        .then((r) => {
          if (!suggestSeq.isCurrent(seq)) return;
          setSuggestions(r.items);
          setShowSuggest(true);
        })
        .catch(() => {});
    }, 200);
  };

  const pickSuggestion = (s: Suggestion) => {
    invalidateSuggest();
    setSuggestions([]);
    setShowSuggest(false);
    location.hash = `#/read/${encodeURIComponent(s.id)}`;
  };

  const run = () => {
    if (!q().trim()) return;
    invalidateSuggest();
    setShowSuggest(false);
    setSearched(true);
    submitted = { q: q().trim(), scope: scope() };
    // 先清旧结果：新搜索加载中旧命中还挂着，会误以为是这次的结果。
    void paged.loadFirst(true);
  };

  const onScopeChange = (v: SearchScope) => {
    setScope(v);
    // 已搜过时换范围直接按新范围重搜，不留旧范围的结果冒充。
    if (searched() && q().trim()) run();
  };

  return (
    <div>
      <h2>全文检索</h2>
      <p class="muted">检索在后端 tantivy 完成（章节粒度，snippet 高亮），前端只渲染结果。</p>
      <div class="toolbar">
        <div style={{ position: "relative", flex: "1" }}>
          <input
            style={{ width: "100%" }}
            placeholder="输入关键词，回车检索"
            value={q()}
            onInput={(e) => onInput(e.currentTarget.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") run();
              if (e.key === "Escape") {
                invalidateSuggest();
                setShowSuggest(false);
              }
            }}
            onFocus={() => {
              // 快速失焦又聚焦时，旧的延迟隐藏不能把下拉关掉。
              clearTimeout(blurTimer);
              if (suggestions().length > 0) setShowSuggest(true);
            }}
            onBlur={() => {
              invalidateSuggest();
              clearTimeout(blurTimer);
              blurTimer = setTimeout(() => setShowSuggest(false), 150);
            }}
          />
          <Show when={showSuggest() && suggestions().length > 0}>
            <div class="card" style={{ position: "absolute", top: "100%", left: 0, right: 0, "z-index": 10 }}>
              <For each={suggestions()}>
                {(s) => (
                  <p
                    style={{ cursor: "pointer", margin: "4px 0" }}
                    onMouseDown={(e) => { e.preventDefault(); pickSuggestion(s); }}
                  >
                    {s.title} <span class="muted">· {s.author || "未知作者"}</span>
                  </p>
                )}
              </For>
            </div>
          </Show>
        </div>
        <select value={scope()} onChange={(e) => onScopeChange(e.currentTarget.value as SearchScope)}>
          <option value="all">全部</option>
          <option value="local">本地书</option>
          <option value="cached">已缓存网络书</option>
        </select>
        <button class="primary" onClick={run} disabled={loading()}>检索</button>
      </div>
      <Show when={error()}><p class="error">{error()}</p></Show>
      <Show when={loading()}><p class="muted">检索中…</p></Show>
      <Show when={searched() && !loading()}>
        <p class="muted">命中 {total()} 个章节</p>
        <For each={hits()}>
          {(h) => (
            <div class="card" onClick={() => (location.hash = `#/read/${encodeURIComponent(h.book_id)}/${h.chapter_idx}`)} style={{ cursor: "pointer" }}>
              <h3>{h.book_title} <span class="muted">/ {h.chapter_title}</span></h3>
              <p class="muted">{h.author ?? ""} · 第 {h.chapter_idx + 1} 章{(h.match_count ?? 0) > 0 ? <> · {h.match_count} 处</> : null} · score {h.score?.toFixed(2) ?? "-"}</p>
              <Snippet html={h.snippet} />
            </div>
          )}
        </For>
        <Show when={hits().length === 0 && !error()}><p class="muted">没有命中，换个关键词试试。</p></Show>
        <Show when={paged.hasMore()}>
          <button onClick={() => void paged.loadMore()} disabled={loadingMore()}>
            {loadingMore() ? "加载中…" : `加载更多（还剩 ${total() - hits().length} 个）`}
          </button>
        </Show>
      </Show>
    </div>
  );
};

export default SearchPage;
