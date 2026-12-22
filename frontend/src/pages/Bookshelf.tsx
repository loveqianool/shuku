import { createSignal, createEffect, createMemo, onCleanup, untrack, For, Show, type Component } from "solid-js";
import { createVirtualizer } from "@tanstack/solid-virtual";
import { api, type Book } from "../lib/api";
import { createSwipe } from "../lib/swipe";
import { errMsg } from "../lib/common";

const PAGE_SIZE = 50;

// 书库状态跨路由保留：搜了关键词点进阅读，返回时筛选、已加载列表和
// 滚动位置都还在，不用重搜重滚。存模块级变量（页面卸载不丢），
// 每次变化同步写入，挂载时恢复。
let savedShelf: {
  q: string; author: string; tag: string; sort: string;
  books: Book[]; total: number; page: number; scrollTop: number;
} | null = null;

// 书库一行：左滑露出「重命名 / 删除」两个按钮（删除 = 从磁盘删文件）。
// 滑过一半松手停在展开位，点行收起；没滑够回弹。
function BookRow(props: {
  book: Book;
  onOpen: () => void;
  onRename: (book: Book) => void;
  onDelete: (book: Book) => void;
}) {
  const OPEN = -176;
  // 左滑露出「重命名 / 删除」：滑过一半松手停在展开位，点行收起，没滑够回弹。
  const swipe = createSwipe({
    min: OPEN,
    onRelease: (offset) => ({ rest: offset < OPEN / 2 ? OPEN : 0 }),
  });
  const onClick = () => {
    if (swipe.consumeClick()) return;
    if (swipe.offsetX() !== 0) {
      swipe.close();
      return;
    }
    props.onOpen();
  };
  const act = (fn: (book: Book) => void) => {
    swipe.close();
    fn(props.book);
  };

  return (
    <div class="book-swipe">
      <div class="book-swipe-actions">
        <button class="book-swipe-rename" onClick={() => act(props.onRename)}>
          重命名
        </button>
        <button class="book-swipe-delete" onClick={() => act(props.onDelete)}>
          删除
        </button>
      </div>
      <div
        class="book-swipe-row"
        classList={{ sliding: swipe.sliding() }}
        style={{ transform: `translateX(${swipe.offsetX()}px)` }}
        {...swipe.handlers}
        onClick={onClick}
      >
        <Show when={props.book.cover_mime}>
          <img
            src={`/api/books/${encodeURIComponent(props.book.id)}/cover`}
            alt=""
            style={{ height: "56px", width: "40px", "object-fit": "cover", "flex-shrink": "0" }}
          />
        </Show>
        <div style={{ "min-width": "0" }}>
          <div
            style={{
              display: "-webkit-box",
              "-webkit-line-clamp": 2,
              "-webkit-box-orient": "vertical",
              overflow: "hidden",
            }}
          >
            <strong>{props.book.title}</strong>
            <span class="muted"> {props.book.author ?? ""}</span>
            <Show when={props.book.has_update}>
              <span class="badge" style={{ background: "#b45309", color: "#fff" }}>
                {" "}
                有更新
              </span>
            </Show>
          </div>
          <div>
            <span class="badge">{props.book.source ?? "local"}</span>
            <Show when={props.book.chapter_count != null}>
              <span class="badge"> {props.book.chapter_count} 章</span>
            </Show>
            <For each={props.book.tags ?? []}>{(t) => <span class="badge"> {t}</span>}</For>
          </div>
        </div>
      </div>
    </div>
  );
}

const Bookshelf: Component = () => {
  const [q, setQ] = createSignal(savedShelf?.q ?? "");
  const [author, setAuthor] = createSignal(savedShelf?.author ?? "");
  const [tag, setTag] = createSignal(savedShelf?.tag ?? "");
  const [sort, setSort] = createSignal(savedShelf?.sort ?? "updated");
  // 书名搜索历史：最近 10 个关键词（localStorage，key: shuku.searchHistory）。
  // 输入框聚焦时下拉显示，点一项直接搜；回车 / 失焦 / 点开搜索结果时记一次。
  const HISTORY_KEY = "shuku.searchHistory";
  const HISTORY_MAX = 10;
  const loadHistory = (): string[] => {
    try {
      const raw = localStorage.getItem(HISTORY_KEY);
      const arr = raw ? JSON.parse(raw) : [];
      return Array.isArray(arr)
        ? arr.filter((x): x is string => typeof x === "string").slice(0, HISTORY_MAX)
        : [];
    } catch {
      return [];
    }
  };
  const [history, setHistory] = createSignal<string[]>(loadHistory());
  const [showHistory, setShowHistory] = createSignal(false);
  let historyTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(historyTimer));
  const saveHistory = (term: string) => {
    const t = term.trim();
    if (!t) return;
    const next = [t, ...history().filter((h) => h !== t)].slice(0, HISTORY_MAX);
    setHistory(next);
    try {
      localStorage.setItem(HISTORY_KEY, JSON.stringify(next));
    } catch {
      // 存储满了或不可用时不影响搜索。
    }
  };
  const clearHistory = () => {
    setHistory([]);
    try {
      localStorage.removeItem(HISTORY_KEY);
    } catch {
      // ignore
    }
  };
  // 按当前输入过滤历史（空输入时全列出来）；不区分大小写。
  const filteredHistory = () => {
    const needle = q().trim().toLowerCase();
    if (!needle) return history();
    return history().filter((h) => h.toLowerCase().includes(needle));
  };
  // 防抖后的筛选值（250ms）：每敲一字就发请求太浪费，输入框即时回显，
  // 真正拉列表只跟防抖后的值。
  const [dq, setDq] = createSignal(savedShelf?.q ?? "");
  const [dauthor, setDauthor] = createSignal(savedShelf?.author ?? "");
  const [dtag, setDtag] = createSignal(savedShelf?.tag ?? "");
  createEffect(() => {
    const qq = q(); const aa = author(); const tt = tag();
    const t = setTimeout(() => { setDq(qq); setDauthor(aa); setDtag(tt); }, 250);
    onCleanup(() => clearTimeout(t));
  });
  const [books, setBooks] = createSignal<Book[]>(savedShelf?.books ?? []);
  const [total, setTotal] = createSignal(savedShelf?.total ?? 0);
  const [page, setPage] = createSignal(savedShelf?.page ?? 1);
  const [loading, setLoading] = createSignal(false);
  const [error, setError] = createSignal("");
  let parentRef: HTMLDivElement | undefined;

  // 删除/重命名在途守卫：请求没回来前同一本书再点也不重复发，
  // 免得连删两次把 total 减 2。
  const busyBooks = new Set<string>();

  // 左滑删除：从磁盘删文件 + 删记录（确认后执行，不可恢复）。
  const deleteBookFile = async (book: Book) => {
    if (busyBooks.has(book.id)) return;
    if (!window.confirm(`从磁盘删除《${book.title}》？文件和记录都会删，不能恢复。`)) return;
    busyBooks.add(book.id);
    try {
      await api.deleteBookFile(book.id);
      // 期间换了筛选时，这本书可能已不在当前列表里：只在它还在当前
      // 列表时才动列表和总数，不拿旧筛选的删除去改新筛选的 total。
      if (books().some((b) => b.id === book.id)) {
        setBooks(books().filter((b) => b.id !== book.id));
        setTotal(Math.max(0, total() - 1));
      }
    } catch (e) {
      setError(errMsg(e));
    } finally {
      busyBooks.delete(book.id);
    }
  };

  // 左滑重命名：改磁盘文件名（扩展名保留），书名跟着变。
  const renameBook = async (book: Book) => {
    if (busyBooks.has(book.id)) return;
    const current = (book.path ?? "").split(/[\\/]/).pop() || book.title;
    const name = window.prompt("新文件名（扩展名自动保留）", current);
    if (!name || name.trim() === current) return;
    busyBooks.add(book.id);
    try {
      const res = await api.renameBook(book.id, name.trim());
      // 换了筛选后书不在当前列表时 map 自然是空操作，不会改错列表。
      setBooks(
        books().map((b) => (b.id === book.id ? { ...b, title: res.title, path: res.path } : b)),
      );
    } catch (e) {
      setError(errMsg(e));
    } finally {
      busyBooks.delete(book.id);
    }
  };

  // 每次筛选输入都会触发 load，连续输入会并发多个请求；用序号丢弃过期响应，
  // 否则先发的慢响应会覆盖后发的筛选结果。
  let loadSeq = 0;
  const load = async (p: number, append: boolean) => {
    const my = ++loadSeq;
    setLoading(true);
    setError("");
    try {
      const res = await api.listBooks({ q: dq(), author: dauthor(), tag: dtag(), sort: sort(), page: p, page_size: PAGE_SIZE });
      if (my !== loadSeq) return;
      setBooks(append ? [...books(), ...res.items] : res.items);
      setTotal(res.total);
      setPage(p);
    } catch (e) {
      if (my !== loadSeq) return;
      setError(errMsg(e));
    } finally {
      if (my === loadSeq) setLoading(false);
    }
  };

  // 筛选变化时回到第 1 页并滚回顶部（否则虚拟列表还停在旧的滚动位置，
  // 配合同步滞后的测量缓存会渲染到越界的旧索引）。
  let firstFilterRun = true;
  createEffect(() => {
    void dq(); void dauthor(); void dtag(); void sort();
    if (firstFilterRun) {
      firstFilterRun = false;
      // 有保存状态时列表已恢复，不重拉；没有才首拉。
      if (savedShelf) return;
    }
    parentRef?.scrollTo({ top: 0 });
    load(1, false);
  });

  // 状态同步到模块级保存 + 卸载时记滚动位置；挂载后恢复滚动位置
  // （虚拟列表量完高度再设，rAF 两帧后）。
  createEffect(() => {
    savedShelf = {
      q: q(), author: author(), tag: tag(), sort: sort(),
      books: books(), total: total(), page: page(),
      scrollTop: savedShelf?.scrollTop ?? 0,
    };
  });
  onCleanup(() => {
    if (savedShelf && parentRef) savedShelf.scrollTop = parentRef.scrollTop;
  });
  if (savedShelf && savedShelf.scrollTop > 0) {
    const top = savedShelf.scrollTop;
    requestAnimationFrame(() => requestAnimationFrame(() => {
      if (parentRef) parentRef.scrollTop = top;
    }));
  }

  const virtualizer = createVirtualizer({
    get count() {
      return books().length;
    },
    getScrollElement: () => parentRef ?? null,
    // 76 只是估算：行高由 measureElement 实测（长书名/多标签的行更高，
    // 不再被固定 76px + overflow hidden 裁掉）。尺寸缓存按书 id 记，
    // 换筛选/滚动后同一本书不用重测。
    estimateSize: () => 76,
    getItemKey: (index) => books()[index]?.id ?? index,
    overscan: 8,
  });

  // 可见行按书 id 缓存包装对象：For 按引用判重，每次求值新建包装会让
  // 滚动时整批可见行重挂（左滑展开重置、封面重载、掉帧）。同一本书
  // 复用同一个 entry，位置/书目变化走 entry 内的信号更新，不重挂 DOM。
  // 可见书目仍直接由 books() 派生（虚拟滚动内部 store 经 reconcile 按
  // index 复用旧项，列表换了可能不更新）；越界项滤掉，顺带防崩。
  type VItem = ReturnType<typeof virtualizer.getVirtualItems>[number];
  type VEntry = {
    book: () => Book;
    setBook: (b: Book) => void;
    item: () => VItem;
    setItem: (i: VItem) => void;
  };
  const entryCache = new Map<string, VEntry>();
  const visibleBooks = createMemo<VEntry[]>(() => {
    const list = books();
    const seen = new Set<string>();
    const out: VEntry[] = [];
    for (const item of virtualizer.getVirtualItems()) {
      const book = list[item.index];
      if (!book || seen.has(book.id)) continue;
      seen.add(book.id);
      let entry = entryCache.get(book.id);
      if (!entry) {
        const [getBook, setBook] = createSignal(book);
        const [getItem, setItem] = createSignal(item);
        entry = { book: getBook, setBook, item: getItem, setItem };
        entryCache.set(book.id, entry);
      } else {
        // untrack 读旧值比较：memo 不能订阅 entry 自己的信号，
        // 否则 setBook/setItem 会让 memo 自己重跑。
        if (untrack(entry.book) !== book) entry.setBook(book);
        const prev = untrack(entry.item);
        if (prev.index !== item.index || prev.start !== item.start || prev.size !== item.size) {
          entry.setItem(item);
        }
      }
      out.push(entry);
    }
    // 不在可见区的 entry 丢掉，缓存不随滚动无限涨；滚回来重建是
    // 虚拟列表的正常行为。
    for (const id of entryCache.keys()) {
      if (!seen.has(id)) entryCache.delete(id);
    }
    return out;
  });

  // books() 变化时强制虚拟滚动重测，避免容器高度还停在旧列表的尺寸。
  createEffect(() => {
    void books();
    virtualizer.measure();
  });

  const onScroll = () => {
    const el = parentRef;
    if (!el) return;
    if (savedShelf) savedShelf.scrollTop = el.scrollTop;
    if (loading()) return;
    if (books().length >= total()) return;
    if (el.scrollHeight - el.scrollTop - el.clientHeight < 400) load(page() + 1, true);
  };

  return (
    <div>
      <div class="toolbar">
        <div class="search-box">
          <input
            placeholder="书名关键词"
            value={q()}
            onInput={(e) => setQ(e.currentTarget.value)}
            onFocus={() => {
              // 快速失焦又聚焦时，旧的延迟收起不能把刚打开的下拉关掉。
              clearTimeout(historyTimer);
              setShowHistory(true);
            }}
            onBlur={() => {
              saveHistory(q());
              // 延迟收起：让点历史项的 onMouseDown 先跑完（blur 比它先触发）。
              clearTimeout(historyTimer);
              historyTimer = setTimeout(() => setShowHistory(false), 150);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                saveHistory(q());
                setShowHistory(false);
                e.currentTarget.blur();
              } else if (e.key === "Escape") {
                setShowHistory(false);
              }
            }}
          />
          <Show when={showHistory() && filteredHistory().length > 0}>
            <div class="search-history">
              <div class="search-history-head">
                <span>最近搜索</span>
                <button type="button" onClick={clearHistory}>清除</button>
              </div>
              <For each={filteredHistory()}>
                {(h) => (
                  <div
                    class="search-history-item"
                    onMouseDown={(e) => {
                      // mousedown 在 blur 之前触发，点完直接搜，不等 blur。
                      e.preventDefault();
                      setQ(h);
                      setShowHistory(false);
                    }}
                  >
                    {h}
                  </div>
                )}
              </For>
            </div>
          </Show>
        </div>
        <input placeholder="作者" value={author()} onInput={(e) => setAuthor(e.currentTarget.value)} />
        <input placeholder="标签" value={tag()} onInput={(e) => setTag(e.currentTarget.value)} />
        <select value={sort()} onChange={(e) => setSort(e.currentTarget.value)}>
          <option value="updated">最近更新</option>
          <option value="title">书名</option>
          <option value="author">作者</option>
        </select>
      </div>
      <p class="muted">共 {total()} 本 · 虚拟滚动（长列表不渲染全部 DOM）</p>
      <Show when={error()}><p class="error">{error()}</p></Show>
      <div class="vlist" ref={parentRef} onScroll={onScroll}>
        <div style={{ height: `${virtualizer.getTotalSize()}px`, position: "relative" }}>
          <For each={visibleBooks()}>
            {(x) => (
              <div
                class="vlist-item"
                data-index={x.item().index}
                ref={(el) => {
                  // ref 可能先于 data-index 属性落 DOM，先手动写上再测高，
                  // 否则 measureElement 读不到 index 直接放弃观察。
                  el.dataset.index = String(x.item().index);
                  virtualizer.measureElement(el);
                }}
                style={{
                  position: "absolute",
                  top: "0",
                  left: "0",
                  width: "100%",
                  transform: `translateY(${x.item().start}px)`,
                }}
              >
                <BookRow
                  book={x.book()}
                  onOpen={() => {
                    saveHistory(q());
                    location.hash = `#/read/${encodeURIComponent(x.book().id)}`;
                  }}
                  onRename={renameBook}
                  onDelete={deleteBookFile}
                />
              </div>
            )}
          </For>
        </div>
      </div>
      <Show when={loading()}><p class="muted">加载中…</p></Show>
      <Show when={!loading() && books().length === 0 && !error()}>
        <p class="muted">书库为空：后端扫描书籍目录后这里会出现书籍（或检查后端是否运行）。</p>
      </Show>
    </div>
  );
};

export default Bookshelf;
