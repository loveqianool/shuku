import { createSignal, createEffect, createMemo, For, Show, onCleanup, onMount, untrack, type Component } from "solid-js";
import { readerChrome as showChrome, setReaderChrome as setShowChrome } from "../lib/readerChrome";
import { api, type Book, type Chapter, type ChapterMeta, type ChapterIssue, type SearchHit, type BookMatch } from "../lib/api";
import { downloadBook, deleteOfflineBook, offlineChapterCount } from "../lib/offline";
import {
  loadSettings, saveSettings, loadHighlights, saveHighlights,
  type ReaderSettings, type Highlight,
} from "../lib/settings";

function renderTextWithHighlights(text: string, highlights: Highlight[]) {
  // 按批注片段切分，命中片段包 <mark class="anno">
  const parts: { text: string; anno: boolean }[] = [{ text, anno: false }];
  for (const h of highlights) {
    if (!h.text) continue;
    const next: typeof parts = [];
    for (const p of parts) {
      if (p.anno) { next.push(p); continue; }
      // 同一段里同一批注片段出现多次时全部标出（以前只标首处）。
      let rest = p.text;
      for (;;) {
        const idx = rest.indexOf(h.text);
        if (idx < 0) { if (rest) next.push({ text: rest, anno: false }); break; }
        if (idx > 0) next.push({ text: rest.slice(0, idx), anno: false });
        next.push({ text: h.text, anno: true });
        rest = rest.slice(idx + h.text.length);
      }
    }
    parts.splice(0, parts.length, ...next);
  }
  return parts;
}

function splitOnTerm(text: string, term: string) {
  // 按词切分全部出现处（批注只标首处，搜索要标全部）。
  if (!term) return [{ text, hit: false }];
  const parts: { text: string; hit: boolean }[] = [];
  let rest = text;
  for (;;) {
    const i = rest.indexOf(term);
    if (i < 0) { if (rest) parts.push({ text: rest, hit: false }); break; }
    if (i > 0) parts.push({ text: rest.slice(0, i), hit: false });
    parts.push({ text: term, hit: true });
    rest = rest.slice(i + term.length);
  }
  return parts;
}

// 瀑布流阅读器：章节按顺序连续渲染，滚到底（前 1200px）自动载下一章，
// 滚到顶（400px 内）自动补上一章，一直往下读到全书完。不再按章切页，
// 仿真翻页模式已删（与瀑布流冲突）。进度按 {当前章, 章内像素偏移} 存，
// 与旧 Progress 格式兼容（offset 是章内偏移，不是整页滚动值）。
const Reader: Component<{ bookId: string; initialIdx: number }> = (props) => {
  const [book, setBook] = createSignal<Book | null>(null);
  const [toc, setToc] = createSignal<ChapterMeta[]>([]);
  // 三个面板（目录/搜索/设置）用一个状态，互斥是结构保证的——
  // 以前三个 boolean 各自开关，搜索和目录能同时打开互相盖住。
  type Panel = "toc" | "search" | "settings" | null;
  const [panel, setPanel] = createSignal<Panel>(null);
  const showToc = () => panel() === "toc";
  const showSearch = () => panel() === "search";
  const showSettings = () => panel() === "settings";
  // 已载入的章节（按 idx 升序连续）。跳章/搜尋跳轉時重置窗口，只留目標章起
  // 的內容，避免一次抓幾十章；自然滾動時逐章追加/前補。
  const [chapters, setChapters] = createSignal<Chapter[]>([]);
  // 当前在视口里的章节（由滚动位置定）：进度、目录高亮、朗读、批注都跟它。
  const [idx, setIdx] = createSignal(props.initialIdx);
  const [settings, setSettings] = createSignal<ReaderSettings>(loadSettings());
  const [error, setError] = createSignal("");
  const [loading, setLoading] = createSignal(false);
  // 追加/前补各用一个 loading：共用一个时，在途的追加会挡住前补
  // （fillViewport 直接退出，短章页面比视口矮滚不动），反之亦然。
  const [loadingAppend, setLoadingAppend] = createSignal(false);
  const [loadingPrepend, setLoadingPrepend] = createSignal(false);
  // 抓章失败记方向：重试按钮要重试对的方向，提示条也要出现在对的一端
  // （前补失败的提示以前挂在底部，用户在顶部根本看不到）。
  const [loadMoreError, setLoadMoreError] = createSignal<"append" | "prepend" | null>(null);
  // 批注按章各一个 signal：以前整表一个 signal，每追加一章换新对象，
  // 所有已载段落的 For 全量重建 DOM。按章拆后追加只惊动新章。
  const highlightSignals = new Map<number, ReturnType<typeof createSignal<Highlight[]>>>();
  const highlightsFor = (i: number): Highlight[] => highlightSignals.get(i)?.[0]() ?? [];
  const setHighlightsFor = (i: number, list: Highlight[]) => {
    let sig = highlightSignals.get(i);
    if (!sig) { sig = createSignal<Highlight[]>(list); highlightSignals.set(i, sig); return; }
    sig[1](list);
  };
  const [selText, setSelText] = createSignal("");
  // 选区实际所在章（高8）：批注不能用视口顶部的 idx，下一章露出
  // 部分选的词会被存进上一章。选区记录时从 anchorNode 的 section 取。
  const [selChapter, setSelChapter] = createSignal<number | null>(null);
  const [noteInput, setNoteInput] = createSignal("");
  const [inBookQ, setInBookQ] = createSignal("");
  const [inBookHits, setInBookHits] = createSignal<SearchHit[]>([]);
  const [inBookTotal, setInBookTotal] = createSignal(0);
  const [inBookSearching, setInBookSearching] = createSignal(false);
  const [searchDone, setSearchDone] = createSignal(false);
  // 出结果时的搜索词：高亮/标题用它，不用输入框当前值（用户改了输入
  // 框还没搜，点旧结果却拿新词去标亮，定位不到）。
  const [searchedQ, setSearchedQ] = createSignal("");
  // 书内搜索序号守卫（中29）：连搜时慢的旧响应不能覆盖快的。
  let searchSeq = 0;
  let matchesLoading = false;
  // 本书内搜索：逐个列出全部出现处（另一家阅读器的交互），点一个跳去那一处。
  const [inBookMatches, setInBookMatches] = createSignal<BookMatch[]>([]);
  const [inBookMatchTotal, setInBookMatchTotal] = createSignal(0);
  const [inBookMatchPage, setInBookMatchPage] = createSignal(1);
  // 当前选中的是第几处（在全部结果里的序号，0 起）；-1 表示未选。
  const [currentMatch, setCurrentMatch] = createSignal(-1);
  // 当前选中处在本章里的第几个出现处（0 起），用来在正文里单独标亮并滚动定位。
  const [currentOccurrence, setCurrentOccurrence] = createSignal(-1);
  // 本书内搜索高亮：点结果跳章后，在正文里标亮该词全部出现处。
  const [searchTerm, setSearchTerm] = createSignal("");
  // 仿另一家阅读器的交互：顶栏和底栏平时显示，点一下正文收起来，
  // 再点一下浮出来；搜尋与设置面板由底栏按钮唤出，平时收起。
  // 当前章内滚动进度（0..1），驱动右边的竖向滑杆与全书进度。
  const [scrollFrac, setScrollFrac] = createSignal(0);
  // 竖向全书滑杆拖动中的值（null 表示没在拖），松手才跳章，免得拖动时反复加载。
  const [bookDrag, setBookDrag] = createSignal<number | null>(null);
  // 竖向全书滑杆拖动提示：只显示全书百分比（不按章节），停 1.2 秒后淡出消失。
  const [bookTip, setBookTip] = createSignal<{ pct: number } | null>(null);
  const [tipFading, setTipFading] = createSignal(false);
  let tipTimer: ReturnType<typeof setTimeout> | undefined;
  let tipClearTimer: ReturnType<typeof setTimeout> | undefined;
  const showBookTip = (pct: number) => {
    if (toc().length === 0) return;
    setBookTip({ pct });
    setTipFading(false);
    clearTimeout(tipTimer);
    clearTimeout(tipClearTimer);
    tipTimer = setTimeout(() => setTipFading(true), 1200);
    tipClearTimer = setTimeout(() => setBookTip(null), 1500);
  };
  onCleanup(() => { clearTimeout(tipTimer); clearTimeout(tipClearTimer); });
  // 进阅读界面时顶栏/底栏默认隐藏（点正文唤出；之前若显示过，打开新书时恢复隐藏）。
  onMount(() => setShowChrome(false));

  let contentRef: HTMLDivElement | undefined;
  let saveTimer: ReturnType<typeof setTimeout> | undefined;

  // 已载入窗口的上下界（chapters() 按 idx 升序连续）。
  const minLoaded = () => (chapters().length ? chapters()[0].chapter_idx : -1);
  const maxLoaded = () => (chapters().length ? chapters()[chapters().length - 1].chapter_idx : -1);
  const allLoaded = () => toc().length > 0 && maxLoaded() >= toc().length - 1;
  // 某章的 <section> 元素（data-chapter-idx 定位，搜尋/跳轉時圈定範圍）。
  const chapterEl = (i: number) =>
    contentRef?.querySelector(`[data-chapter-idx="${i}"]`) as HTMLElement | null;
  // 已载章节连续，section 是 contentRef 的直接子元素：按下标取，
  // 滚动每帧不用 querySelector。取不到/对不上再退回 querySelector。
  const sectionAt = (i: number): HTMLElement | null => {
    const pos = i - minLoaded();
    const el = pos >= 0 ? contentRef?.children[pos] as HTMLElement | undefined : undefined;
    return el && Number(el.dataset.chapterIdx) === i ? el : chapterEl(i);
  };
  const currentChapter = () => chapters().find((c) => c.chapter_idx === idx()) ?? null;
  // 阅读线：视口顶下 120px。当前章判定与章内进度 frac 都以它为准，
  // frac = 阅读线在章内的位置比例（文本比例），不是滚动行程比；
  // 短章不再一露面就整章计入（中25）。
  const READ_LINE = 120;
  const chapterScrollTop = (el: HTMLElement, frac: number) =>
    frac <= 0 ? el.offsetTop
      : Math.max(0, el.offsetTop + Math.min(1, frac) * el.scrollHeight - READ_LINE);
  // 当前章里搜索词的出现次数：放 createMemo，只在当前章或 searchTerm
  // 变化时重算；以前写在 JSX 里，滚动换章就对整章段落重做一次 split。
  const currentChapterHitCount = createMemo(() => {
    const term = searchTerm();
    if (!term) return 0;
    return (currentChapter()?.paragraphs ?? [])
      .reduce((n, p) => n + (p.text ?? "").split(term).length - 1, 0);
  });

  // 搜索选中处定位：显式调用，不用 effect。旧 effect 依赖 chapters()，
  // 跳到匹配处后继续读、每追加/前补一章就重跑 scrollIntoView 把人
  // 拽回匹配处；且要求匹配章==idx()，点已载入章节的结果（不改 idx）
  // 或重复点同一处都无反应。显式定位只在点结果/上一处下一处时跑。
  const locateSearchMark = (chapterIdx: number, occurrenceIdx: number) => {
    const sec = chapterEl(chapterIdx);
    if (!sec) return;
    contentRef?.querySelectorAll("mark.search-hit-current")
      .forEach((el) => el.classList.remove("search-hit-current"));
    const marks = sec.querySelectorAll("mark.search-hit");
    if (marks.length === 0) {
      // 词只在标题里/跨段/繁简转换后对不上：至少滚到该章。
      sec.scrollIntoView({ block: "start" });
      return;
    }
    const k = occurrenceIdx >= 0 ? Math.min(occurrenceIdx, marks.length - 1) : 0;
    marks[k].classList.add("search-hit-current");
    marks[k].scrollIntoView({ block: "center" });
  };
  const [sameAuthor, setSameAuthor] = createSignal<Book[]>([]);
  // 整本离线状态（实际查 Cache Storage）。
  const [offlineCount, setOfflineCount] = createSignal<number | null>(null);
  const [downloading, setDownloading] = createSignal(false);
  const [downloadProgress, setDownloadProgress] = createSignal(0);
  let offlineSeq = 0;
  const refreshOffline = () => {
    const n = toc().length;
    const bid = props.bookId;
    const seq = ++offlineSeq;
    if (n > 0) offlineChapterCount(bid, n).then((c) => {
      if (seq === offlineSeq && bid === props.bookId) setOfflineCount(c);
    });
  };
  createEffect(() => {
    if (toc().length > 0) refreshOffline();
  });
  const downloadWholeBook = async () => {
    const n = toc().length;
    const bid = props.bookId;
    if (n === 0 || downloading()) return;
    setDownloading(true);
    setDownloadProgress(0);
    const controller = new AbortController();
    downloadController = controller;
    try {
      await downloadBook(bid, n, (done) => {
        if (bid === props.bookId && downloadController === controller) setDownloadProgress(done);
      }, { signal: controller.signal });
    } finally {
      // 换书/卸载已 abort 并清掉 controller 时，旧 finally 不要动新状态。
      if (downloadController === controller) {
        downloadController = undefined;
        setDownloading(false);
        if (bid === props.bookId) refreshOffline();
      }
    }
  };
  // 取消整本离线：中断进行中的章节请求，worker 循环停下来不再取下一章。
  let downloadController: AbortController | undefined;
  const cancelDownload = () => {
    downloadController?.abort();
  };
  const clearOffline = async () => {
    const bid = props.bookId;
    await deleteOfflineBook(bid, toc().length);
    if (bid === props.bookId) refreshOffline();
  };
  // 卸载时中断整本下载，别让它在后台继续跑（换书时在换书 effect 里 abort）。
  onCleanup(() => downloadController?.abort());

  // 缺章/乱章检查（章节序号不连续、空章节）。
  const [chapterIssues, setChapterIssues] = createSignal<ChapterIssue[] | null>(null);
  const [checkingChapters, setCheckingChapters] = createSignal(false);
  let checkSeq = 0;
  const checkChapters = async () => {
    const bid = props.bookId;
    const seq = ++checkSeq;
    setCheckingChapters(true);
    try {
      const res = await api.checkChapterIssues(bid);
      if (seq !== checkSeq || bid !== props.bookId) return;
      setChapterIssues(res.issues);
    } catch (e) {
      if (seq === checkSeq && bid === props.bookId)
        setError(e instanceof Error ? e.message : String(e));
    } finally {
      if (seq === checkSeq) setCheckingChapters(false);
    }
  };
  // 繁简转换：词典按需加载（opencc-js/cn2t 约 1MB，t2cn 约 100KB，
  // 只在用户第一次切换时下载）。转换后按片段逐段显示，批注按原文
  // 分段不受影响（词组转换极少跨片段边界）。
  const [converter, setConverter] = createSignal<{ fn: (s: string) => string } | null>(null);
  const disp = (t: string) => {
    const c = converter();
    return c ? c.fn(t) : t;
  };
  const applyScript = async (script: ReaderSettings["script"]) => {
    const seq = ++scriptSeq;
    if (script === "orig") {
      setConverter(null);
      return;
    }
    try {
      if (script === "trad") {
        const m = await import("opencc-js/cn2t");
        if (seq !== scriptSeq) return;
        setConverter({ fn: m.Converter({ from: "cn", to: "t" }) });
      } else {
        const m = await import("opencc-js/t2cn");
        if (seq !== scriptSeq) return;
        setConverter({ fn: m.Converter({ from: "t", to: "cn" }) });
      }
    } catch {
      if (seq === scriptSeq) setConverter(null);
    }
  };
  // 只跟 script 变化：settings 是整包 signal，读它会让改字号/模式也
  // 触发重复 import；再加序号守卫，快速来回切换时旧的 import 回来
  // 不覆盖新的 converter。
  let scriptSeq = 0;
  let lastScript: ReaderSettings["script"] | null = null;
  createEffect(() => {
    const script = settings().script;
    if (script === lastScript) return;
    lastScript = script;
    applyScript(script);
  });

  // 朗读：浏览器 speechSynthesis，优先中文语音。切章/退出时停。
  // getVoices() 首次常为空（语音异步加载）：进页面就预热并监听
  // voiceschanged 缓存中文语音，否则第一次朗读总落到默认语音。
  const [speaking, setSpeaking] = createSignal(false);
  const [ttsRate, setTtsRate] = createSignal(1);
  const [zhVoice, setZhVoice] = createSignal<SpeechSynthesisVoice | null>(null);
  const pickZhVoice = () => {
    const v = window.speechSynthesis?.getVoices().find((x) => x.lang?.startsWith("zh")) ?? null;
    if (v) setZhVoice(v);
    return v;
  };
  onMount(() => {
    pickZhVoice();
    const synth = window.speechSynthesis;
    if (!synth) return;
    synth.addEventListener("voiceschanged", pickZhVoice);
    onCleanup(() => synth.removeEventListener("voiceschanged", pickZhVoice));
  });
  const stopSpeaking = () => {
    window.speechSynthesis?.cancel();
    setSpeaking(false);
  };
  const speakChapter = () => {
    const synth = window.speechSynthesis;
    if (!synth) return;
    if (speaking()) {
      stopSpeaking();
      return;
    }
    // 朗读当前在视口里的那章（瀑布流没有“当前单章”，跟视口走）。
    const text = (currentChapter()?.paragraphs ?? [])
      .map((p) => disp(p.text ?? ""))
      .filter(Boolean)
      .join("\n");
    if (!text) return;
    const u = new SpeechSynthesisUtterance(text);
    const zh = zhVoice() ?? synth.getVoices().find((v) => v.lang?.startsWith("zh"));
    if (zh) u.voice = zh;
    u.rate = ttsRate();
    u.onend = () => setSpeaking(false);
    u.onerror = () => setSpeaking(false);
    synth.speak(u);
    setSpeaking(true);
  };

  const patchSettings = (p: Partial<ReaderSettings>) => {
    const next = { ...settings(), ...p };
    // 输入框 min/max 只拦 UI，typed 值、脏的 localStorage 仍可能越界
    // 或 NaN；这里按字段夹紧，NaN 回默认值。
    if (typeof next.fontSize === "number")
      next.fontSize = Number.isFinite(next.fontSize) ? Math.min(32, Math.max(12, next.fontSize)) : 18;
    if (typeof next.lineHeight === "number")
      next.lineHeight = Number.isFinite(next.lineHeight) ? Math.min(3, Math.max(1.2, next.lineHeight)) : 1.9;
    if (typeof next.indent === "number")
      next.indent = Number.isFinite(next.indent) ? Math.min(4, Math.max(0, next.indent)) : 2;
    setSettings(next);
    saveSettings(next);
  };

  // 换书序号：与跳章序号 loadSeq 分开。resetToChapter 自增 loadSeq
  // 以前会把同作者列表/getBook/目录的回调判为过期丢掉，推荐大概率
  // 加载不出来；这些只跟换书走，用 bookSeq 守卫。
  let bookSeq = 0;
  const loadToc = async (bid: string, bseq: number) => {
    // 500/页（后端 PageQuery 上限），首页后已知 total，其余页并行拉、
    // 按页号拼回顺序；1 万章的书从 50 次串行往返降到 20 次并行。
    const first = await api.listChapters(bid, 1, 500);
    const pages = Math.ceil(first.total / 500);
    const rest = await Promise.all(
      Array.from({ length: Math.max(0, pages - 1) }, (_, k) => api.listChapters(bid, k + 2, 500)),
    );
    const all = [...first.items, ...rest.flatMap((r) => r.items)];
    if (bseq !== bookSeq || bid !== props.bookId) return;
    setToc(all);
    // 存档/深链章节超界且目录晚到：刚才那次载入已失败，这里夹紧重试，
    // 别只剩一条错误挂着（低46）。
    if (all.length > 0 && chapters().length === 0 && lastResetIdx >= all.length) {
      void resetToChapter(all.length - 1);
      return;
    }
    // 目录到了：如果页面还矮（初始章太短），把后续章节补进来。
    void fillViewport();
  };

  // 序号守卫：换书/跳章时先到的响应不覆盖后到的（Bookshelf 同款 loadSeq）。
  // 每次载入 / 换书 effect 都自增，await 回来后对不上就丢弃。
  let loadSeq = 0;

  // 抓一章正文（不改状态；seq 对不上或失败返 null）。
  const fetchOne = async (i: number, seq: number): Promise<Chapter | null> => {
    try {
      const ch = await api.getChapter(props.bookId, i);
      return seq === loadSeq ? ch : null;
    } catch (e) {
      if (seq === loadSeq) setError(e instanceof Error ? e.message : String(e));
      return null;
    }
  };
  const loadHighlightsFor = (i: number) => {
    setHighlightsFor(i, loadHighlights(props.bookId, i));
  };
  // 已载窗口上限（高9）：自然滚动一直追加会无上限累积 DOM。超过上限
  // 把远离视口的一端卸掉（往回滚时前补会重新载入），卸前量高度、
  // 卸后补偿滚动位置，视口内容不动。
  const MAX_LOADED = 15;
  const pruneLoaded = (dir: "append" | "prepend") => {
    const list = chapters();
    if (list.length <= MAX_LOADED) return;
    if (dir === "append") {
      // 只卸当前章之前至少两章的，免得卸掉正在读的。
      const drop = list.filter((c) => c.chapter_idx < idx() - 2)
        .slice(0, list.length - MAX_LOADED);
      if (drop.length === 0) return;
      const dropSet = new Set(drop.map((c) => c.chapter_idx));
      const kept = list.find((c) => !dropSet.has(c.chapter_idx));
      const keptTopBefore = kept ? chapterEl(kept.chapter_idx)?.offsetTop ?? 0 : 0;
      setChapters((prev) => prev.filter((c) => !dropSet.has(c.chapter_idx)));
      // 位移 = 保留首章 offsetTop 的变化（含 section 间 margin）。
      const keptTopAfter = kept ? chapterEl(kept.chapter_idx)?.offsetTop ?? 0 : 0;
      const shift = keptTopBefore - keptTopAfter;
      if (shift > 0) window.scrollTo(0, Math.max(0, window.scrollY - shift));
    } else {
      const drop = list.filter((c) => c.chapter_idx > idx() + 2)
        .slice(-(list.length - MAX_LOADED));
      if (drop.length === 0) return;
      const dropSet = new Set(drop.map((c) => c.chapter_idx));
      setChapters((prev) => prev.filter((c) => !dropSet.has(c.chapter_idx)));
    }
  };

  // 往后追加一章（滚到底触发）。返 false 表示没载入（已到底/在载/失败）。
  // finally 只清自己这一代的 loading：跳章/换书已把标志复位并自增
  // loadSeq，过期追加的 finally 若无条件清，会把新追加的标志误清。
  const appendOne = async (): Promise<boolean> => {
    const total = toc().length;
    const next = maxLoaded() + 1;
    if (total === 0 || next >= total || loadingAppend()) return false;
    setLoadingAppend(true);
    if (loadMoreError() === "append") setLoadMoreError(null);
    const seq = loadSeq;
    try {
      const ch = await fetchOne(next, seq);
      if (seq !== loadSeq) return false; // 过期：已有更新的操作接手，不是失败
      if (!ch) { setLoadMoreError("append"); return false; }
      loadHighlightsFor(next);
      setChapters((prev) => [...prev, ch]);
      pruneLoaded("append");
      void fillViewport();
      return true;
    } finally {
      if (seq === loadSeq) setLoadingAppend(false);
    }
  };
  // 往前补一章（滚到顶触发）。前补把已读内容往下顶，载完按新章高度
  // 补偿当前滚动位置（用当前 scrollY 而不是载入前的：载入期间用户
  // 自己滚了，无条件 scrollTo 旧位置会把人拽回去，中31）。
  const prependOne = async (): Promise<boolean> => {
    const prev = minLoaded() - 1;
    if (prev < 0 || loadingPrepend()) return false;
    setLoadingPrepend(true);
    if (loadMoreError() === "prepend") setLoadMoreError(null);
    const seq = loadSeq;
    try {
      const ch = await fetchOne(prev, seq);
      if (seq !== loadSeq) return false;
      if (!ch) { setLoadMoreError("prepend"); return false; }
      loadHighlightsFor(prev);
      const oldFirstTop = chapterEl(prev + 1)?.offsetTop ?? 0;
      setChapters((prevChs) => [ch, ...prevChs]);
      const shift = (chapterEl(prev + 1)?.offsetTop ?? oldFirstTop) - oldFirstTop;
      if (shift > 0) window.scrollTo(0, window.scrollY + shift);
      pruneLoaded("prepend");
      void fillViewport();
      return true;
    } finally {
      if (seq === loadSeq) setLoadingPrepend(false);
    }
  };

  // 打开后页面比视口矮就没法滚（第 0 章只有 52 字的“前言”就这样）：
  // 持续追加章节，直到页面比视口高出一截或已到底。resetToChapter 里
  // 的预载只追加一章，还依赖目录已加载完——目录晚到就跳过，直接卡住。
  // loadToc 完成后也调一次，两种到货顺序都兜住。
  const fillViewport = async () => {
    const seq = loadSeq;
    const bid = props.bookId;
    // 等一帧让 Solid 把刚载入的章节渲染出来，再量高度。
    await new Promise((r) => requestAnimationFrame(r));
    while (seq === loadSeq && bid === props.bookId) {
      if (chapters().length === 0) return;
      if (document.documentElement.scrollHeight > window.innerHeight + 600) return;
      // 有追加/前补在途就等它完成再判断，别直接退出（高10）。
      if (loadingAppend() || loadingPrepend()) {
        await new Promise((r) => requestAnimationFrame(r));
        continue;
      }
      const total = toc().length;
      let ok = false;
      if (total > 0 && maxLoaded() < total - 1) ok = await appendOne();
      // 已到末章（或目录未到）且页面仍矮：往前补上一章，否则总高
      // 不足一屏滚不动，上一章永远补不进来（中24）。
      else if (minLoaded() > 0) ok = await prependOne();
      else return; // 目录未到且无前章可补：loadToc 完成后会再调一次
      if (!ok) return; // 抓失败（重试条已显示）/ 已无可补
      await new Promise((r) => requestAnimationFrame(r));
    }
  };

  // 跳转：把载入窗口重置到目标章（只留目标章，免得远跳时一次抓幾十章），
  // 再滚到章内位置。opts.frac：章内 0..1；opts.offsetPx：恢复进度用的
  // 章内像素偏移；opts.scroll=false 时只载入不滚动（搜尋定位由 effect 接手）。
  // 最近一次 reset 的目标章（目录晚到时判断存档是否超界用，低46）。
  let lastResetIdx = -1;
  const resetToChapter = async (
    rawI: number,
    opts?: { frac?: number; offsetPx?: number; scroll?: boolean },
  ) => {
    // 章节号夹紧：存档/深链超界时落到末章，别只剩错误条（低46）。
    const total = toc().length;
    const i = Math.max(0, total > 0 ? Math.min(rawI, total - 1) : rawI);
    lastResetIdx = rawI;
    const seq = ++loadSeq;
    setLoading(true);
    setLoadingAppend(false);
    setLoadingPrepend(false);
    setLoadMoreError(null);
    setError("");
    stopSpeaking();
    try {
      const ch = await fetchOne(i, seq);
      if (seq !== loadSeq || !ch) return;
      loadHighlightsFor(i);
      setChapters([ch]);
      setIdx(i);
      setSelText("");
      setSelChapter(null);
      // 用 replaceState 更新深链（不触发 hashchange → App 路由重算，
      // 免得换书 effect 被重复触发、loadSeq 自增作废在途追加）。
      history.replaceState(null, "", `#/read/${encodeURIComponent(props.bookId)}/${i}`);
      // 把页面补到能滚动为止（不 await，不阻塞定位）：只预载一章不够，
      // 短章连着短章时页面还是比视口矮，照样滚不动。
      void fillViewport();
      if (opts?.scroll === false) return;
      requestAnimationFrame(() => {
        if (seq !== loadSeq) return;
        const el = chapterEl(i);
        if (el) {
          const top = opts?.offsetPx !== undefined
            ? el.offsetTop + Math.min(opts.offsetPx, Math.max(0, el.scrollHeight - window.innerHeight))
            : chapterScrollTop(el, opts?.frac ?? 0);
          window.scrollTo(0, top);
          setScrollFrac(getScrollFrac());
        }
        // 保存进度不依赖章节 DOM 是否已渲染：没渲染就按 offset 0 存。
        // 以前 el 为空直接 return，刚打开就返回会丢掉这次打开记录，
        // 最近阅读不更新。
        api.saveProgress(props.bookId, {
          chapter_idx: i,
          offset: el ? Math.max(0, window.scrollY - el.offsetTop) : 0,
        }).catch(() => {});
      });
    } catch (e) {
      if (seq !== loadSeq) return;
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      if (seq === loadSeq) setLoading(false);
    }
  };

  // 目录/滑杆/搜尋的跳章：已载入就直接滚过去，没载入才重置窗口。
  const jumpToChapter = async (rawI: number, frac = 0) => {
    const total = toc().length;
    const i = Math.max(0, total > 0 ? Math.min(rawI, total - 1) : rawI);
    stopSpeaking();
    setLoadMoreError(null);
    const el = chapterEl(i);
    if (el) {
      window.scrollTo({ top: chapterScrollTop(el, frac) });
      setIdx(i);
      setScrollFrac(getScrollFrac());
      return;
    }
    await resetToChapter(i, { frac });
  };

  // 滚动进度自动保存（防抖 1s）。offset 是章内像素偏移（scrollY - 章节
  // section 顶），与旧 Progress 格式兼容。
  // 待保存进度带 bookId：以前保存时才读 props.bookId，滚动后 1 秒内
  // 换书会把 A 的进度写进 B（高7）。换书/卸载/切后台时立刻写掉。
  let pendingSave: { bookId: string; chapter_idx: number; offset: number } | null = null;
  const flushPendingSave = () => {
    clearTimeout(saveTimer);
    const p = pendingSave;
    pendingSave = null;
    if (p) api.saveProgress(p.bookId, { chapter_idx: p.chapter_idx, offset: p.offset }).catch(() => {});
  };
  const scheduleSaveProgress = (offset: number) => {
    pendingSave = { bookId: props.bookId, chapter_idx: idx(), offset };
    clearTimeout(saveTimer);
    saveTimer = setTimeout(flushPendingSave, 1000);
  };
  onCleanup(flushPendingSave);

  // 阅读时长：页面可见且章节已加载时每秒累计，满 60 秒上报一次；
  // 累计带 bookId，换书/退出/切后台时把剩余秒数报给对的那本书。
  let pendingSeconds = 0;
  let readingBookId = "";
  const flushReadingTime = () => {
    if (pendingSeconds <= 0 || !readingBookId) return;
    const s = pendingSeconds;
    const bid = readingBookId;
    pendingSeconds = 0;
    api.addReadingTime(bid, s).catch(() => {});
  };
  const readTimer = setInterval(() => {
    if (document.visibilityState === "visible" && chapters().length > 0) {
      if (readingBookId !== props.bookId) { flushReadingTime(); readingBookId = props.bookId; }
      pendingSeconds += 1;
      if (pendingSeconds >= 60) flushReadingTime();
    }
  }, 1000);
  onCleanup(() => { clearInterval(readTimer); flushReadingTime(); stopSpeaking(); });
  // 关页/杀 PWA 时防抖期进度与阅读时长别丢（低47）：切后台/页面
  // 隐藏就立写。pagehide 时 fetch 可能被浏览器取消，visibilitychange
  // 隐藏通常先到，那一次的请求一般能发出去。
  onMount(() => {
    const flushAll = () => { flushPendingSave(); flushReadingTime(); };
    const onVis = () => { if (document.visibilityState === "hidden") flushAll(); };
    document.addEventListener("visibilitychange", onVis);
    window.addEventListener("pagehide", flushAll);
    onCleanup(() => {
      document.removeEventListener("visibilitychange", onVis);
      window.removeEventListener("pagehide", flushAll);
    });
  });

  // 搜索状态复位（三处共用：换书 effect、clearSearch、searchInBook 开头）。
  // 不含 inBookQ：searchInBook 先取 q 再复位；clearSearch 另行清 q；
  // 换书 effect 在调它之前先清 q。定义在换书 effect 之前，免得 effect
  // 首次同步执行时碰到 TDZ。
  const resetSearchState = () => {
    setInBookMatches([]);
    setInBookMatchTotal(0);
    setInBookMatchPage(1);
    setInBookHits([]);
    setInBookTotal(0);
    setSearchTerm("");
    setSearchedQ("");
    setCurrentMatch(-1);
    setCurrentOccurrence(-1);
    setSearchDone(false);
  };

  createEffect(() => {
    const bid = props.bookId;
    const initIdx = untrack(() => props.initialIdx);
    const bseq = ++bookSeq;
    ++loadSeq; // 作废在途的章节抓取/追加
    searchSeq++; // 作废在途的书内搜索
    checkSeq++;
    // 先把上本书的防抖进度/阅读时长写掉（带的是旧 bookId，高7）。
    flushPendingSave();
    flushReadingTime();
    // 整本下载跟书走：换书就中断，别下完落到新界面（中29/低47）。
    downloadController?.abort();
    downloadController = undefined;
    setDownloading(false);
    setDownloadProgress(0);
    // 全状态复位（中28）：同作者换书不卸载，旧 error/选区/离线计数/
    // 滑杆拖动态/朗读/底栏都不能带到新书。
    setInBookQ("");
    resetSearchState();
    setInBookSearching(false);
    setPanel(null);
    setChapterIssues(null);
    setCheckingChapters(false);
    setSameAuthor([]);
    setScrollFrac(0);
    setChapters([]);
    highlightSignals.clear();
    setBook(null);
    setToc([]);
    setError("");
    setSelText("");
    setSelChapter(null);
    setNoteInput("");
    setOfflineCount(null);
    setBookDrag(null);
    setBookTip(null);
    setLoadingAppend(false);
    setLoadingPrepend(false);
    setLoadMoreError(null);
    setIdx(initIdx);
    stopSpeaking();
    setShowChrome(false);
    api.getBook(bid).then((b) => {
      if (bseq !== bookSeq) return;
      setBook(b);
      // 同作者归组：后端 author 过滤是子串匹配，前端再按全等过滤。
      // 守卫用 bookSeq：resetToChapter 自增 loadSeq 不再误杀（高7）。
      if (b.author) {
        api.listBooks({ author: b.author, page: 1, page_size: 100 })
          .then((res) => { if (bseq === bookSeq) setSameAuthor(res.items.filter((x) => x.author === b.author && x.id !== bid)); })
          .catch(() => {});
      }
    }).catch((e) => { if (bseq === bookSeq) setError(String(e)); });
    loadToc(bid, bseq).catch((e) => { if (bseq === bookSeq) setError(String(e)); });
    // 深链是否带明确章节：#/read/id/0 是明确要第 0 章，不能当
    // 「无章节」去恢复进度（低46）；#/read/id（同作者链接）才恢复。
    const hashParts = location.hash.replace(/^#\/?/, "").split("/").filter(Boolean);
    const explicitIdx = hashParts[0] === "read" && hashParts.length >= 3;
    if (explicitIdx) {
      untrack(() => void resetToChapter(initIdx));
    } else {
      // 恢复进度：跳到上次章节，并按章内像素偏移滚回去。
      api.getProgress(bid)
        .then((p) => {
          if (bseq !== bookSeq) return;
          void resetToChapter(p.chapter_idx, { offsetPx: p.offset });
        })
        .catch(() => { if (bseq === bookSeq) void resetToChapter(initIdx); });
    }
  });

  // 当前章内滚动进度（0..1）：阅读线在章内的位置比例（文本比例）。
  // 以前章高≤视口直接 frac=1，短章一露面整章权重瞬间计入、滑杆
  // 跳变（中25）；现在随滚动渐变，阅读线越过章尾时才到 1，正好
  // 与 idx 切换到下一章的时刻对齐。
  const getScrollFrac = () => {
    const el = sectionAt(idx());
    if (!el || el.scrollHeight <= 0) return 0;
    const doc = document.documentElement;
    // 末章滚到页底算读完（短末章阅读线走不到章尾，滑杆到不了 100%）。
    if (toc().length > 0 && idx() >= toc().length - 1
      && window.innerHeight + window.scrollY >= doc.scrollHeight - 2) return 1;
    return Math.min(1, Math.max(0,
      (window.scrollY + READ_LINE - el.offsetTop) / el.scrollHeight));
  };
  const scrollToFrac = (f: number) => {
    const el = sectionAt(idx());
    if (!el) return;
    window.scrollTo({ top: chapterScrollTop(el, f) });
  };
  // 按滚动位置定当前章：阅读线所在的最后一章。二分查找 section 的
  // offsetTop，不再每帧 querySelectorAll + 逐个 getBoundingClientRect
  // 强制 layout（中32）。
  const updateCurrentFromScroll = () => {
    const kids = contentRef?.children;
    if (!kids || kids.length === 0) return;
    const line = window.scrollY + READ_LINE;
    let lo = 0;
    let hi = kids.length - 1;
    let found = 0;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      if ((kids[mid] as HTMLElement).offsetTop <= line) { found = mid; lo = mid + 1; }
      else hi = mid - 1;
    }
    const current = Number((kids[found] as HTMLElement).dataset.chapterIdx);
    if (!Number.isFinite(current) || current === idx()) return;
    // 自然滚动换章停朗读（低47，与注释一致；跳章在 reset/jump 里停）。
    if (speaking()) stopSpeaking();
    setIdx(current);
    // replaceState 不触发 hashchange，滚动换章不惊动路由。
    history.replaceState(null, "", `#/read/${encodeURIComponent(props.bookId)}/${current}`);
  };
  // 整页滚动：同步当前章与章内进度、防抖保存进度，并触发瀑布流载入。
  // 靠近底部 1200px 载下一章；靠近顶部 400px 补上一章。rAF 合并。
  let scrollRaf: number | undefined;
  const onWinScroll = () => {
    if (scrollRaf !== undefined) return;
    scrollRaf = requestAnimationFrame(() => {
      scrollRaf = undefined;
      updateCurrentFromScroll();
      setScrollFrac(getScrollFrac());
      const el = sectionAt(idx());
      if (el) scheduleSaveProgress(Math.max(0, window.scrollY - el.offsetTop));
      const doc = document.documentElement;
      if (window.innerHeight + window.scrollY >= doc.scrollHeight - 1200) void appendOne();
      if (window.scrollY <= 400) void prependOne();
    });
  };
  window.addEventListener("scroll", onWinScroll, { passive: true });
  onCleanup(() => {
    window.removeEventListener("scroll", onWinScroll);
    if (scrollRaf !== undefined) cancelAnimationFrame(scrollRaf);
  });

  // 全书进度按字数加权（滑杆位置≈文本位置）。权重表 memo 化并带
  // 前缀和：以前 bookPct 每帧对整个 toc map+reduce（中32）。
  // char_count 为 0/缺失的章（缓存书）给一个小默认权重（已知章
  // 平均的 5%、至少 50 字），否则滑杆上隐形拖不到（中26）；全为
  // 0 时退回按章等权。
  const chapterWeights = createMemo(() => {
    const list = toc();
    const raw = list.map((c) => Math.max(0, c.char_count ?? 0));
    const known = raw.filter((w) => w > 0);
    let weights: number[];
    if (known.length === 0) {
      weights = list.map(() => 1);
    } else {
      const avg = known.reduce((a, b) => a + b, 0) / known.length;
      const fallback = Math.max(50, Math.round(avg * 0.05));
      weights = raw.map((w) => (w > 0 ? w : fallback));
    }
    const prefix: number[] = new Array(weights.length + 1).fill(0);
    for (let i = 0; i < weights.length; i++) prefix[i + 1] = prefix[i] + weights[i];
    return { weights, prefix, total: prefix[weights.length] };
  });
  const bookPct = createMemo(() => {
    const { weights, prefix, total } = chapterWeights();
    if (total === 0) return 0;
    const i = Math.min(Math.max(idx(), 0), weights.length - 1);
    return ((prefix[i] + (weights[i] ?? 0) * scrollFrac()) / total) * 100;
  });
  // 全书百分比 → {target 章序号, frac 章内位置 0..1}（按字数二分定位）。
  const pctToChapterPos = (pct: number) => {
    const { weights, prefix, total } = chapterWeights();
    const n = weights.length;
    if (n === 0) return { target: 0, frac: 0 };
    const pos = (Math.min(100, Math.max(0, pct)) / 100) * total;
    let lo = 0;
    let hi = n - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (prefix[mid + 1] <= pos) lo = mid + 1;
      else hi = mid;
    }
    const w = weights[lo];
    return { target: lo, frac: w > 0 ? Math.min(1, Math.max(0, (pos - prefix[lo]) / w)) : 0 };
  };
  // 竖向全书滑杆拖动：按全书百分比连续定位，不按章节跳。
  // 落到目标章的对应位置，而不是章首；同章时只滚动。
  const jumpToBookPct = (pct: number) => {
    const n = toc().length;
    if (n === 0) return;
    const { target, frac } = pctToChapterPos(pct);
    if (target === idx() && chapterEl(target)) {
      scrollToFrac(frac);
      return;
    }
    void jumpToChapter(target, frac);
  };
  // 底栏「搜索」：浮出搜索面板并聚焦输入框，像设置面板一样——
  // 顶栏/底栏留着，面板浮在底栏正上方（以前藏掉顶栏/底栏，面板贴在视口顶上）。
  // 回到结果列表时滚回上次点过的匹配处（jumpToMatch 会收起面板、卸载
  // 列表 DOM，再开时位置归零；这里用 current 匹配项恢复位置）。
  // 面板是 fixed 悬浮层，输入框恒在视口内，focus 不用滚页面。
  let searchInputRef: HTMLInputElement | undefined;
  let matchListRef: HTMLDivElement | undefined;
  const openSearch = () => {
    setPanel("search");
    requestAnimationFrame(() => {
      searchInputRef?.focus({ preventScroll: true });
      if (currentMatch() >= 0 && inBookMatches().length > 0) {
        matchListRef?.querySelector(".match-row.current")?.scrollIntoView({ block: "nearest" });
      }
    });
  };
  // 打开目录时把当前章节滚到列表中间（不是停在顶部）：等一帧让 Solid
  // 把列表渲染出来，再按当前章按钮的位置算 scrollTop。只滚列表本身
  // （不用 scrollIntoView，它会连外层正文一起滚走）。目录后到（刚打开
  // 时还没载完）时 toc() 变化会再跑一次。
  let tocListRef: HTMLDivElement | undefined;
  // 目录窗口化（中32）：一次只渲染当前章前后各 100 章，滚到边缘再
  // 扩窗；几千章的书不再一次渲染全部按钮。
  const TOC_WINDOW = 100;
  const [tocRange, setTocRange] = createSignal<[number, number]>([0, TOC_WINDOW * 2]);
  const openToc = () => {
    if (panel() === "toc") { setPanel(null); return; }
    setTocRange([Math.max(0, idx() - TOC_WINDOW), idx() + TOC_WINDOW]);
    setPanel("toc");
  };
  const onTocScroll = () => {
    const list = tocListRef;
    if (!list) return;
    const [start, end] = tocRange();
    const total = toc().length;
    if (list.scrollTop < 400 && start > 0) {
      const newStart = Math.max(0, start - TOC_WINDOW * 2);
      // 窗口封顶：上方扩窗的同时卸掉下方远端，滚多远 DOM 都不膨胀。
      setTocRange([newStart, Math.min(end, newStart + TOC_WINDOW * 6)]);
      // 上方补了内容，按原首项的新位置把滚动补回去，视口里的项不动。
      requestAnimationFrame(() => {
        const el = list.children[start - newStart] as HTMLElement | undefined;
        if (el) list.scrollTop += el.offsetTop;
      });
    } else if (list.scrollHeight - list.scrollTop - list.clientHeight < 400 && end < total) {
      const newEnd = Math.min(total, end + TOC_WINDOW * 2);
      const newStart = Math.max(start, newEnd - TOC_WINDOW * 6);
      if (newStart > start) {
        const keptTop = (list.children[newStart - start] as HTMLElement | undefined)?.offsetTop ?? 0;
        setTocRange([newStart, newEnd]);
        requestAnimationFrame(() => { list.scrollTop -= keptTop; });
      } else {
        setTocRange([start, newEnd]);
      }
    }
  };
  const centerTocOnCurrent = () => {
    if (!showToc()) return;
    const list = tocListRef;
    if (!list) return;
    const el = list.querySelector(".current") as HTMLElement | null;
    if (!el) return;
    const listRect = list.getBoundingClientRect();
    const elRect = el.getBoundingClientRect();
    list.scrollTop += elRect.top - listRect.top - list.clientHeight / 2 + elRect.height / 2;
  };
  createEffect(() => {
    if (!showToc()) return;
    void toc().length; // 目录后到时也居中一次
    requestAnimationFrame(centerTocOnCurrent);
  });
  // 点按 vs 拖动选词：记录按下位置与是否移动过。点按（移动 <10px）切换
  // 顶栏/底栏，并清掉残留选区；拖动（移动大）是在选词，不切换。
  // 以前只看 window.getSelection() 是否为空：搜索跳转后残留选区会一直
  // 挡住切换，顶栏/底栏再也唤不出来，搜索、目录都点不开。
  let pressX = 0;
  let pressY = 0;
  let pressMoved = false;
  const onContentPointerDown = (e: PointerEvent) => {
    pressX = e.clientX;
    pressY = e.clientY;
    pressMoved = false;
  };
  const onContentPointerMove = (e: PointerEvent) => {
    if (Math.abs(e.clientX - pressX) > 10 || Math.abs(e.clientY - pressY) > 10) pressMoved = true;
  };
  // 点正文只切换底栏显隐，不显示顶栏（拖动选词时不切换）。
  const toggleChrome = () => {
    if (pressMoved) return;
    window.getSelection()?.removeAllRanges();
    setSelText("");
    setSelChapter(null);
    setShowChrome(!showChrome());
  };

  // 记录当前选区：文本 + 选区实际所在章（从 anchorNode 的 section
  // 取，高8）。选区不在正文里/太短太长就不记（也不清已记的：点
  // 批注输入框会让选区折叠，清了批注条就没了）。
  const recordSelection = () => {
    const sel = window.getSelection();
    if (!sel || sel.isCollapsed) return;
    const t = sel.toString().trim();
    if (t.length <= 1 || t.length >= 500) return;
    const node = sel.anchorNode;
    const el = node instanceof Element ? node : node?.parentElement;
    const sec = el?.closest("[data-chapter-idx]") as HTMLElement | null;
    if (!sec || !contentRef?.contains(sec)) return;
    setSelText(t);
    setSelChapter(Number(sec.dataset.chapterIdx));
  };
  const onSelect = () => {
    // 鼠标拖动选词松手时记；点按不记（toggleChrome 随后会清掉残留
    // 选区，免得选词条闪一下）。
    if (!pressMoved) return;
    recordSelection();
  };
  // 移动端长按选词不触发 mouseup（中33）：监听 selectionchange，
  // 延迟 250ms 再记——点按清选区时延迟后选区已折叠，不会误记；
  // 长按选区稳定，延迟后正常记上。触摸结束也补记一次。
  let selTimer: ReturnType<typeof setTimeout> | undefined;
  onMount(() => {
    const onSelChange = () => {
      clearTimeout(selTimer);
      selTimer = setTimeout(recordSelection, 250);
    };
    document.addEventListener("selectionchange", onSelChange);
    onCleanup(() => {
      document.removeEventListener("selectionchange", onSelChange);
      clearTimeout(selTimer);
    });
  });

  const addHighlight = () => {
    const t = selText();
    if (!t) return;
    const cur = selChapter() ?? idx();
    // 跨段选区按行拆成多个片段分别存（低46）：整段带换行存进去
    // 在任何一段里都匹配不到，批注永远显示不出来。
    const frags = t.split(/\n+/).map((x) => x.trim()).filter((x) => x.length > 1);
    const note = noteInput() || undefined;
    const added = (frags.length ? frags : [t]).map((text) => ({ text, note, created_at: Date.now() }));
    const next = [...highlightsFor(cur), ...added];
    setHighlightsFor(cur, next);
    saveHighlights(props.bookId, cur, next);
    setSelText("");
    setSelChapter(null);
    setNoteInput("");
    window.getSelection()?.removeAllRanges();
  };

  // 点搜索结果跳章的共用骨架：定 term（用出结果时的词，中30）→
  // 关搜索面板 → 章未载入则 resetToChapter(scroll:false) → 显式定位
  // 到那一处（高5/高6：已载入的章、重复点同一处也要滚）。两处对
  // currentMatch/currentOccurrence 的语义不同：jumpToSearchHit 传
  // (-1, -1)（标亮全部出现处，定位到第一处）；jumpToMatch 传 (i, k)。
  const jumpToMatchAt = async (chapterIdx: number, matchIndex: number, occurrenceIdx: number) => {
    // 跳转时让搜索框失焦，收起手机键盘（否则键盘一直盖着底栏，目录/搜索点不到）。
    searchInputRef?.blur();
    (document.activeElement as HTMLElement | null)?.blur?.();
    setSearchTerm(searchedQ() || inBookQ().trim());
    setCurrentMatch(matchIndex);
    setCurrentOccurrence(occurrenceIdx);
    setPanel(null);
    stopSpeaking();
    if (!chapterEl(chapterIdx)) {
      await resetToChapter(chapterIdx, { scroll: false });
    }
    // 等 searchTerm 引起的段落重切分/新章渲染落定再定位。
    await new Promise((r) => requestAnimationFrame(r));
    await new Promise((r) => requestAnimationFrame(r));
    locateSearchMark(chapterIdx, occurrenceIdx);
  };

  // 点章节搜索结果（拼音回退时用）：跳到那章，标亮该词全部出现处，滚到第一处。
  const jumpToSearchHit = async (h: SearchHit) => {
    await jumpToMatchAt(h.chapter_idx, -1, -1);
  };

  // 点搜索结果：跳到那一处（不是只跳章），标亮该词全部出现处，
  // 再把选中的那一处单独标亮并滚到它。
  const jumpToMatch = async (i: number) => {
    const m = inBookMatches()[i];
    if (!m) return;
    // 该处在本章里的第几个出现处（用来单独标亮）。
    const k = inBookMatches().slice(0, i).filter((x) => x.chapter_idx === m.chapter_idx).length;
    await jumpToMatchAt(m.chapter_idx, i, k);
  };

  // 上一处 / 下一处：超出已加载的结果时先加载下一页（可能要连加载多页，
  // 旧代码只加载一页，目标在更后面时 jumpToMatch 会拿到 undefined）。
  const stepMatch = async (d: number) => {
    const total = inBookMatchTotal();
    if (total === 0) return;
    let n = currentMatch() + d;
    if (n < 0) n = 0;
    if (n >= total) n = total - 1;
    while (n >= inBookMatches().length && inBookMatches().length < total) {
      const before = inBookMatches().length;
      await loadMoreMatches();
      if (inBookMatches().length === before) break;
    }
    await jumpToMatch(n);
  };

  const loadMoreMatches = async () => {
    const q = searchedQ();
    const bid = props.bookId;
    // 双击/连点不重复追加同一页（中29）。
    if (!q || matchesLoading || inBookMatches().length >= inBookMatchTotal()) return;
    const seq = searchSeq;
    const next = inBookMatchPage() + 1;
    matchesLoading = true;
    try {
      const res = await api.listMatches(bid, q, next, 500);
      if (seq !== searchSeq || bid !== props.bookId) return;
      setInBookMatches((prev) => [...prev, ...res.items]);
      setInBookMatchPage(next);
    } catch (e) {
      if (seq === searchSeq && bid === props.bookId)
        setError(e instanceof Error ? e.message : String(e));
    } finally {
      matchesLoading = false;
    }
  };

  const clearSearch = () => {
    searchSeq++; // 在途搜索结果别再落回来
    setInBookQ("");
    resetSearchState();
  };

  const searchInBook = async () => {
    const q = inBookQ().trim();
    const bid = props.bookId;
    if (!q) return;
    const seq = ++searchSeq;
    resetSearchState();
    setSearchedQ(q);
    setInBookSearching(true);
    try {
      const res = await api.listMatches(bid, q, 1, 500);
      if (seq !== searchSeq || bid !== props.bookId) return;
      setInBookMatches(res.items);
      setInBookMatchTotal(res.total);
      setInBookMatchPage(1);
      if (res.total === 0) {
        // 没有字面出现处（例如打拼音）：回退到按章节分组的搜索。
        const ch = await api.search(q, "all", 1, 20, bid);
        if (seq !== searchSeq || bid !== props.bookId) return;
        setInBookHits(ch.items);
        setInBookTotal(ch.total);
      }
      setSearchDone(true);
    } catch (e) {
      if (seq === searchSeq && bid === props.bookId)
        setError(e instanceof Error ? e.message : String(e));
    } finally {
      if (seq === searchSeq) setInBookSearching(false);
    }
  };

  const s = () => settings();

  return (
    <div class="reader">

      {/* 搜索面板：fixed 悬浮层（不是文档流）。以前是文档流里的普通 .card，
          插在正文最上面：读到深处点搜索时面板在文档顶，focus() 滚上去会
          被手机键盘顶出可视区，键盘弹出来搜索框就不见了。现在固定在视
          口顶部，不管滚到哪、键盘怎么弹，输入框都在。结果多时面板内部滚动。 */}
      <Show when={showSearch()}>
        <div class="reader-search">
          <div class="row">
            <input
              ref={searchInputRef}
              placeholder="本书内搜索"
              value={inBookQ()}
              onInput={(e) => setInBookQ(e.currentTarget.value)}
              onKeyDown={(e) => { if (e.key === "Enter") searchInBook(); }}
            />
            <button disabled={inBookSearching()} onClick={searchInBook}>搜</button>
            <button onClick={() => { searchInputRef?.blur(); (document.activeElement as HTMLElement | null)?.blur?.(); setPanel(null); clearSearch(); }}>✕</button>
          </div>
          <Show when={inBookMatches().length > 0}>
            <div class="match-list" ref={matchListRef}>
              <strong>本书内搜索「{searchedQ()}」：共 {inBookMatchTotal()} 处</strong>
              <button onClick={clearSearch}>清除</button>
              <For each={inBookMatches()}>
                {(m, i) => (
                  <p
                    class="match-row"
                    classList={{ current: i() === currentMatch() }}
                    onClick={() => jumpToMatch(i())}
                  >
                    <span class="muted">{i() + 1}. </span>
                    <span innerHTML={m.snippet} />{" "}
                    <span class="muted">{m.chapter_title}</span>
                  </p>
                )}
              </For>
              <Show when={inBookMatches().length < inBookMatchTotal()}>
                <button onClick={loadMoreMatches}>加载更多（还剩 {inBookMatchTotal() - inBookMatches().length} 处）</button>
              </Show>
            </div>
          </Show>
          <Show when={inBookMatches().length === 0 && inBookHits().length > 0}>
            <div class="match-list">
              <strong>本书内搜索：{inBookTotal()} 条</strong>
              <button onClick={clearSearch}>清除</button>
              <For each={inBookHits()}>
                {(h) => (
                  <p>
                    <a href="#" onClick={(e) => { e.preventDefault(); jumpToSearchHit(h); }}>
                      {h.chapter_title}
                    </a>{" "}
                    {(h.match_count ?? 0) > 0 ? <span class="muted">· {h.match_count} 处 </span> : null}
                    <span innerHTML={h.snippet} />
                  </p>
                )}
              </For>
            </div>
          </Show>
          <Show when={inBookMatches().length === 0 && inBookHits().length === 0 && searchDone() && searchedQ() !== ""}>
            <div class="match-list">
              <span class="muted">没有找到「{searchedQ()}」</span>
              <button onClick={clearSearch}>清除</button>
            </div>
          </Show>
        </div>
      </Show>

      <Show when={searchTerm() && showChrome()}>
        <div class="card row" style={{
          position: "fixed", top: "8px", left: "50%", transform: "translateX(-50%)",
          width: "min(720px, calc(100% - 24px))", "z-index": 25, "box-sizing": "border-box",
          margin: "0", display: "flex", gap: "8px", "align-items": "center", "flex-wrap": "wrap",
        }}>
          <Show when={currentMatch() >= 0} fallback={
            <span>搜索「{searchTerm()}」：本章 {currentChapterHitCount()} 处</span>
          }>
            <span>搜索「{searchTerm()}」：第 {currentMatch() + 1} / 共 {inBookMatchTotal()} 处</span>
            <button onClick={() => stepMatch(-1)}>‹ 上一处</button>
            <button onClick={() => stepMatch(1)}>下一处 ›</button>
          </Show>
          <button onClick={() => { setSearchTerm(""); setCurrentMatch(-1); setCurrentOccurrence(-1); }}>清除标亮</button>
        </div>
      </Show>

      <Show when={showToc()}>
        <div class="toc">
          <div class="toc-head">
            <strong>目录</strong>
            <button onClick={() => setPanel(null)}>✕</button>
          </div>
          <div class="toc-list" ref={tocListRef} onScroll={onTocScroll}>
            <For each={toc().slice(tocRange()[0], tocRange()[1])}>
              {(c) => (
                <button class={c.idx === idx() ? "current" : ""} onClick={() => { setPanel(null); void jumpToChapter(c.idx); }}>
                  {c.title}
                </button>
              )}
            </For>
          </div>
        </div>
      </Show>

      <Show when={showSettings()}>
      {/* 設置浮動面板（fixed 浮層，唔佔文檔流）：基本排版 + 朗讀 + 整本離線
          + 缺章檢查。離線/缺章以前放閱讀器底部，讀到一半搵唔到，收進設置隨時用到。 */}
      <div class="reader-settings">
        <div class="settings-head">
          <strong>设置</strong>
          <button onClick={() => setPanel(null)}>✕</button>
        </div>
        <div class="settings-row">
          <label>字号 <input type="number" min={12} max={32} value={s().fontSize} onChange={(e) => patchSettings({ fontSize: Number(e.currentTarget.value) })} /></label>
          <label>行距 <input type="number" step={0.1} min={1.2} max={3} value={s().lineHeight} onChange={(e) => patchSettings({ lineHeight: Number(e.currentTarget.value) })} /></label>
          <label>缩进 <input type="number" step={0.5} min={0} max={4} value={s().indent} onChange={(e) => patchSettings({ indent: Number(e.currentTarget.value) })} /> em</label>
          <label>主题
            <select value={s().theme} onChange={(e) => patchSettings({ theme: e.currentTarget.value as ReaderSettings["theme"] })}>
              <option value="dark">深色</option>
              <option value="light">浅色</option>
              <option value="sepia">米色</option>
            </select>
          </label>
          <label>繁简
            <select value={s().script} onChange={(e) => patchSettings({ script: e.currentTarget.value as ReaderSettings["script"] })}>
              <option value="orig">原文</option>
              <option value="trad">繁體</option>
              <option value="simp">简体</option>
            </select>
          </label>
          <label>语速 <input type="number" step={0.1} min={0.5} max={2} value={ttsRate()} onChange={(e) => setTtsRate(Number(e.currentTarget.value))} /></label>
        </div>
        <div class="settings-section">
          <div class="row">
            <strong>朗读</strong>
            <button onClick={speakChapter}>{speaking() ? "⏹ 停止朗读" : "🔊 朗读本章"}</button>
            <span class="muted">读当前在视口里的章节</span>
          </div>
        </div>
        <div class="settings-section">
          <strong>整本离线</strong>
          <div class="row">
            <span class="muted">
              离线：{offlineCount() === null ? "检查中…" : `${offlineCount()} / ${toc().length} 章已缓存`}
            </span>
            <button disabled={downloading() || toc().length === 0} onClick={downloadWholeBook}>
              {downloading() ? `下载中 ${downloadProgress()} / ${toc().length}` : "下载整本离线读"}
            </button>
            <Show when={downloading()}>
              <button onClick={cancelDownload}>取消</button>
            </Show>
            <Show when={(offlineCount() ?? 0) > 0 && !downloading()}>
              <button onClick={clearOffline}>删除离线缓存</button>
            </Show>
          </div>
          <span class="muted">整本离线与全库共享缓存：最多 5000 章、保留 30 天</span>
        </div>
        <div class="settings-section">
          <strong>缺章检查</strong>
          <div class="row">
            <button disabled={checkingChapters()} onClick={checkChapters}>检查缺章</button>
            <Show when={chapterIssues() !== null}>
              <span class="muted">
                {chapterIssues()!.length === 0 ? "章节连续，无缺章" : `${chapterIssues()!.length} 个问题`}
              </span>
            </Show>
          </div>
          <Show when={chapterIssues() !== null && chapterIssues()!.length > 0}>
            <For each={chapterIssues()!}>
              {(iss) => (
                <p class="muted">第 {iss.idx + 1} 章 {iss.title}：{iss.detail}</p>
              )}
            </For>
          </Show>
        </div>
      </div>
      </Show>

      <Show when={error()}><p class="error">{error()}</p></Show>
      <Show when={loading()}><p class="muted">加载章节中…</p></Show>

      <Show when={selText()}>
        <div class="card row" style={{
          position: "fixed", bottom: "76px", left: "50%", transform: "translateX(-50%)",
          width: "min(720px, calc(100% - 24px))", "z-index": 25, "box-sizing": "border-box",
          margin: "0", display: "flex", gap: "8px", "align-items": "center", "flex-wrap": "wrap",
        }}>
          <span class="muted">已选 {selText().length} 字</span>
          <input placeholder="批注（可选）" value={noteInput()} onInput={(e) => setNoteInput(e.currentTarget.value)} />
          <button class="primary" onClick={addHighlight}>添加批注高亮</button>
          <button onClick={() => { setSelText(""); setSelChapter(null); window.getSelection()?.removeAllRanges(); }}>取消</button>
        </div>
      </Show>

      <Show when={loadingPrepend()}>
        <p class="muted">加载上一章中…</p>
      </Show>
      <Show when={loadMoreError() === "prepend" && !loadingPrepend()}>
        <p class="muted">
          加载上一章失败（网络或服务异常）{" "}
          <button onClick={() => void prependOne()}>点此重试</button>{" "}
          <button onClick={() => setLoadMoreError(null)}>关闭</button>
        </p>
      </Show>

      {/* 瀑布流正文：已载章节按顺序连续渲染，整页滚动。点正文只开合底栏。 */}
      <div
        ref={contentRef}
        class="reader-content"
        data-reader-theme={s().theme}
        style={{
          "font-size": `${s().fontSize}px`,
          "line-height": String(s().lineHeight),
          "text-indent": `${s().indent}em`,
          "overflow-anchor": "none",
        }}
        onClick={toggleChrome}
        onMouseUp={onSelect}
        onTouchEnd={() => setTimeout(recordSelection, 50)}
        onPointerDown={onContentPointerDown}
        onPointerMove={onContentPointerMove}
      >
        <For each={chapters()}>
          {(ch) => (
            <section class="reader-chapter" data-chapter-idx={ch.chapter_idx}>
              <h2>{disp(ch.title)}</h2>
              <For each={ch.paragraphs}>
                {(p) => (
                  <Show when={p.img} fallback={
                    <p>
                      <For each={renderTextWithHighlights(p.text ?? "", highlightsFor(ch.chapter_idx))}>
                        {(part) => part.anno ? (
                          <mark class="anno" title={(highlightsFor(ch.chapter_idx)).find((h) => h.text === part.text)?.note ?? ""}>
                            {/* 批注内也要切搜索词，否则词落在批注里就标不出来、定位不到 */}
                            <For each={splitOnTerm(part.text, searchTerm())}>
                              {(sp) => sp.hit ? <mark class="search-hit">{disp(sp.text)}</mark> : <>{disp(sp.text)}</>}
                            </For>
                          </mark>
                        ) : (
                          <For each={splitOnTerm(part.text, searchTerm())}>
                            {(sp) => sp.hit ? <mark class="search-hit">{disp(sp.text)}</mark> : <>{disp(sp.text)}</>}
                          </For>
                        )}
                      </For>
                    </p>
                  }>
                    {/* 图片懒加载 */}
                    <img src={p.img} alt="" loading="lazy" />
                  </Show>
                )}
              </For>
              {/* 当前章的批注列表（跟在该章末尾，只在当前章有批注时显示）。 */}
              <Show when={ch.chapter_idx === idx() && highlightsFor(ch.chapter_idx).length > 0}>
                <div class="card" onClick={(e) => e.stopPropagation()}>
                  <strong>本章批注（{highlightsFor(ch.chapter_idx).length}）</strong>
                  <For each={highlightsFor(ch.chapter_idx)}>
                    {(h, i) => (
                      <p class="muted">
                        <mark class="anno">{h.text.slice(0, 40)}</mark> {h.note ?? ""}
                        <button onClick={(e) => {
                          e.stopPropagation();
                          const next = highlightsFor(ch.chapter_idx).filter((_, j) => j !== i());
                          setHighlightsFor(ch.chapter_idx, next);
                          saveHighlights(props.bookId, ch.chapter_idx, next);
                        }}>删</button>
                      </p>
                    )}
                  </For>
                </div>
              </Show>
            </section>
          )}
        </For>
      </div>
      <Show when={loadingAppend()}>
        <p class="muted">加载下一章中…</p>
      </Show>
      <Show when={loadMoreError() === "append" && !loadingAppend()}>
        <p class="muted">
          加载下一章失败（网络或服务异常）{" "}
          <button onClick={() => void appendOne()}>点此重试</button>{" "}
          <button onClick={() => setLoadMoreError(null)}>关闭</button>
        </p>
      </Show>

      {/* 全书读完：只有全部章节都载入后才出现（离线/缺章已收进设置，
          这里只留完本标记与同作者推荐，免得读到一半误以为书已读完）。 */}
      <Show when={allLoaded()}>
        <p class="muted book-end">— 全书完 —</p>
        <Show when={sameAuthor().length > 0}>
          <div class="card">
            <strong>同作者的其他书（{sameAuthor().length}）</strong>
            <For each={sameAuthor()}>
              {(b) => (
                <p>
                  <a href={`#/read/${encodeURIComponent(b.id)}`}>{b.title}</a>
                  <span class="muted"> · {b.chapter_count} 章</span>
                </p>
              )}
            </For>
          </div>
        </Show>
      </Show>

      <Show when={showChrome()}>
        <div class="reader-bottombar">
          <div class="bar-actions">
            <a href="#/" class="bar-back">‹ 书库</a>
            <button onClick={openToc}>📑 目录</button>
            <button onClick={openSearch}>🔍 搜索</button>
            <button onClick={() => setPanel(panel() === "settings" ? null : "settings")}>⚙️ 设置</button>
          </div>
        </div>
      </Show>

      {/* 竖向 range 在这套 CSS 下 0 在底部、100 在顶部，
          所以 value/事件里用 100 - pct 反一下，往下拖才是往后翻。 */}
      <input
        type="range" min="0" max="100" step="0.1"
        value={bookDrag() ?? 100 - bookPct()}
        onInput={(e) => {
          const v = Number(e.currentTarget.value);
          const pct = 100 - v;
          setBookDrag(v);
          showBookTip(pct);
          // 同章时拖动即实时滚动（像真正的滚动条）；跨章等松手再换章，
          // 避免拖动途中反复发请求。
          if (toc().length > 0) {
            const { target, frac } = pctToChapterPos(pct);
            if (target === idx() && chapterEl(target)) scrollToFrac(frac);
          }
        }}
        onChange={(e) => { const v = Number(e.currentTarget.value); setBookDrag(null); jumpToBookPct(100 - v); showBookTip(100 - v); }}
        class="book-progress"
        aria-label="全书进度"
      />
      <Show when={bookTip()}>
        <div class="book-tip" classList={{ fading: tipFading() }}>
          {Math.round(bookTip()!.pct)}%
        </div>
      </Show>
    </div>
  );
};

export default Reader;
