import { createSignal, For, onCleanup, onMount, Show, type Component } from "solid-js";
import { api, type DownloadPreviewItem } from "../lib/api";

// 解析下载：贴链接（可多个）→ 预览成三级结构：一级文件
// （文件名.txt），二级副标题（可空，如四部曲的每一部），三级章节。
// 章节用十字把手拖动，可跨副标题/跨文件移动；把整个文件拖到另一个
// 文件上，它就变成对方的一个副标题（多本书拼成一个文件）。
// 选择器/正则都留空时后端自动识别正文；选择器支持书源规则语法。

interface PageRow {
  label: string;
  char_count: number;
  snippet: string;
  paragraphs: string[];
  script: string;
  checked: boolean;
  expanded: boolean;
  pixiv: DownloadPreviewItem["pixiv"];
}

interface Row extends Omit<DownloadPreviewItem, "pages"> {
  checked: boolean;
  editTitle: string;
  expanded: boolean;
  loading: boolean;
  pages: PageRow[];
}

interface Section {
  key: number;
  subtitle: string;
  collapsed: boolean;
  rows: Row[];
}

interface FileGroup {
  key: number;
  name: string;
  collapsed: boolean;
  sections: Section[];
}

interface DragState {
  fromFile: number;
  fromSection: number;
  fromRow: number;
  overFile: number;
  overSection: number;
  overIdx: number; // insertion index within overSection
}

let nextKey = 1;

const Download: Component = () => {
  const [links, setLinks] = createSignal("");
  const [selector, setSelector] = createSignal("");
  const [regex, setRegex] = createSignal("");
  const [files, setFiles] = createSignal<FileGroup[]>([]);
  const [busy, setBusy] = createSignal<"" | "preview" | "download">("");
  const [numberChapters, setNumberChapters] = createSignal(false);
  const [message, setMessage] = createSignal("");
  const [error, setError] = createSignal("");
  const [drag, setDrag] = createSignal<DragState | null>(null);
  const [fileDrag, setFileDrag] = createSignal<{ from: number; over: number } | null>(null);
  const [sectionDrag, setSectionDrag] = createSignal<{
    fromFile: number;
    fromSection: number;
    overFile: number;
    overIdx: number; // insertion index within overFile's sections
  } | null>(null);
  const [cookieConfigured, setCookieConfigured] = createSignal<boolean | null>(null);
  const [cookieInput, setCookieInput] = createSignal("");
  const [intervalMin, setIntervalMin] = createSignal("3");
  const [intervalMax, setIntervalMax] = createSignal("5");
  onMount(async () => {
    try {
      const r = await api.pixivCookieStatus();
      setCookieConfigured(r.configured);
      setIntervalMin(String(r.interval_min_s));
      setIntervalMax(String(r.interval_max_s));
    } catch {
      setCookieConfigured(null);
    }
  });
  const saveCookie = async () => {
    try {
      const body: { cookie?: string; interval_min_s?: number; interval_max_s?: number } = {
        interval_min_s: parseFloat(intervalMin()) || 0,
        interval_max_s: parseFloat(intervalMax()) || 0,
      };
      if (cookieInput().trim()) body.cookie = cookieInput().trim();
      const r = await api.pixivCookieSet(body);
      setCookieConfigured(r.configured);
      setIntervalMin(String(r.interval_min_s));
      setIntervalMax(String(r.interval_max_s));
      setCookieInput("");
      setMessage(`已保存：Pixiv 请求间隔 ${r.interval_min_s}–${r.interval_max_s} 秒随机。`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };
  let pollTimer: number | undefined;
  onCleanup(() => window.clearInterval(pollTimer));

  const parseLinks = (): string[] =>
    links()
      .split(/\s+/)
      .map((u) => u.trim())
      .filter((u) => u.startsWith("http://") || u.startsWith("https://"));

  const preview = async () => {
    const urls = parseLinks();
    setError("");
    setMessage("");
    if (urls.length === 0) {
      setError("先贴至少一个 http(s) 链接（一行一个，可多个）。");
      return;
    }
    setBusy("preview");
    try {
      const res = await api.downloadPreview(urls, selector().trim(), regex().trim());
      setFiles(
        res.groups.map((g) => ({
          key: nextKey++,
          name: g.name,
          collapsed: false,
          sections: [
            {
              key: nextKey++,
              subtitle: "",
              collapsed: false,
              rows: g.rows.map((i) => ({
                ...i,
                editTitle: i.title,
                expanded: false,
                loading: false,
                pages: i.pages.map((pg) => ({ ...pg, expanded: false })),
              })),
            },
          ],
        })),
      );
      const all = res.groups.flatMap((g) => g.rows);
      const failed = all.filter((i) => !i.ok).length;
      const notes = [...res.warnings];
      if (failed > 0) notes.push(`${failed} 章提取失败`);
      setMessage(
        "预览完成：改文件名、拖动章节分组，确认后点下载。" +
          (notes.length ? `（${notes.join("；")}）` : ""),
      );
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy("");
    }
  };

  const patchFile = (fi: number, patch: Partial<FileGroup>) =>
    setFiles(files().map((f, i) => (i === fi ? { ...f, ...patch } : f)));

  const patchSection = (fi: number, si: number, patch: Partial<Section>) =>
    setFiles(
      files().map((f, i) =>
        i === fi
          ? { ...f, sections: f.sections.map((sec, j) => (j === si ? { ...sec, ...patch } : sec)) }
          : f,
      ),
    );

  const patchRow = (fi: number, si: number, ri: number, patch: Partial<Row>) =>
    setFiles(
      files().map((f, i) =>
        i === fi
          ? {
              ...f,
              sections: f.sections.map((sec, j) =>
                j === si
                  ? { ...sec, rows: sec.rows.map((r, k) => (k === ri ? { ...r, ...patch } : r)) }
                  : sec,
              ),
            }
          : f,
      ),
    );

  const patchPage = (fi: number, si: number, ri: number, pi: number, patch: Partial<PageRow>) =>
    setFiles(
      files().map((f, i) =>
        i === fi
          ? {
              ...f,
              sections: f.sections.map((sec, j) =>
                j === si
                  ? {
                      ...sec,
                      rows: sec.rows.map((r, k) =>
                        k === ri
                          ? { ...r, pages: r.pages.map((pg, q) => (q === pi ? { ...pg, ...patch } : pg)) }
                          : r,
                      ),
                    }
                  : sec,
              ),
            }
          : f,
      ),
    );

  const rowLoaded = (r: Row) => r.paragraphs.length > 0 || r.pages.length > 0;

  // Preview rows are metadata-only; clicking a chapter loads its
  // full text + page split on demand (one short request).
  const loadRow = async (fi: number, si: number, ri: number): Promise<boolean> => {
    const r = files()[fi]?.sections[si]?.rows[ri];
    if (!r || rowLoaded(r) || r.loading) return true;
    patchRow(fi, si, ri, { loading: true });
    try {
      const full = await api.downloadFetchOne({
        url: r.url,
        selector: selector().trim() || undefined,
        regex: regex().trim() || undefined,
        pixiv: r.pixiv,
        cool18: r.cool18,
      });
      patchRow(fi, si, ri, {
        loading: false,
        expanded: true,
        char_count: full.char_count,
        snippet: full.snippet,
        paragraphs: full.paragraphs,
        script: full.script,
        page_count: full.page_count,
        author: full.author || r.author,
        pages: full.pages.map((pg) => ({ ...pg, checked: pg.checked && r.checked, expanded: false })),
      });
      return true;
    } catch (e) {
      patchRow(fi, si, ri, { loading: false });
      setError(e instanceof Error ? e.message : String(e));
      return false;
    }
  };

  const clickSnippet = (fi: number, si: number, ri: number) => {
    const r = files()[fi]?.sections[si]?.rows[ri];
    if (!r) return;
    if (rowLoaded(r)) patchRow(fi, si, ri, { expanded: !r.expanded });
    else void loadRow(fi, si, ri);
  };

  // Load every chapter one by one (short requests, no proxy timeout)
  // so page-level checkboxes appear for the whole preview.
  const loadAll = async () => {
    const targets: [number, number, number][] = [];
    files().forEach((f, fi) =>
      f.sections.forEach((sec, si) =>
        sec.rows.forEach((r, ri) => {
          if (r.ok && !rowLoaded(r)) targets.push([fi, si, ri]);
        }),
      ),
    );
    if (targets.length === 0) return;
    setBusy("preview");
    let done = 0;
    for (const [fi, si, ri] of targets) {
      if (!(await loadRow(fi, si, ri))) break;
      // Collapse again: loading all is for page checkboxes, not reading.
      patchRow(fi, si, ri, { expanded: false });
      done += 1;
      setMessage(`加载正文 ${done}/${targets.length}…`);
    }
    setBusy("");
    if (done === targets.length) setMessage(`正文已全部加载（${done} 章），分页可逐页勾选。`);
  };

  const removeRow = (fi: number, si: number, ri: number) =>
    setFiles(
      files().map((f, i) =>
        i === fi
          ? {
              ...f,
              sections: f.sections.map((sec, j) =>
                j === si ? { ...sec, rows: sec.rows.filter((_, k) => k !== ri) } : sec,
              ),
            }
          : f,
      ),
    );

  const addFile = () =>
    setFiles([
      ...files(),
      {
        key: nextKey++,
        name: "",
        collapsed: false,
        sections: [{ key: nextKey++, subtitle: "", collapsed: false, rows: [] }],
      },
    ]);

  const removeFile = (fi: number) => setFiles(files().filter((_, i) => i !== fi));

  const addSection = (fi: number) =>
    setFiles(
      files().map((f, i) =>
        i === fi
          ? {
              ...f,
              sections: [...f.sections, { key: nextKey++, subtitle: "", collapsed: false, rows: [] }],
            }
          : f,
      ),
    );

  // Deleting a subtitle keeps its chapters: they merge into the
  // previous section (or the next one when deleting the first).
  const removeSection = (fi: number, si: number) =>
    setFiles(
      files().map((f, i) => {
        if (i !== fi || f.sections.length <= 1) return f;
        const sections = f.sections.map((sec) => ({ ...sec, rows: [...sec.rows] }));
        const [gone] = sections.splice(si, 1);
        const target = sections[Math.max(0, si - 1)];
        target.rows.push(...gone.rows);
        return { ...f, sections };
      }),
    );

  // --- drag chapters by the cross handle (pointer events, touch ok) ---
  // Sections are addressed by flattening files in document order, the
  // same order [data-dl-section] elements appear in the DOM.
  const sectionOrder = (): { fi: number; si: number }[] =>
    files().flatMap((f, fi) => f.sections.map((_, si) => ({ fi, si })));

  const dropTarget = (
    clientY: number,
  ): { overFile: number; overSection: number; overIdx: number } => {
    const containers = document.querySelectorAll<HTMLElement>("[data-dl-section]");
    const order = sectionOrder();
    let best = 0;
    let bestDist = Infinity;
    containers.forEach((el, idx) => {
      const r = el.getBoundingClientRect();
      if (r.height === 0) return; // collapsed away
      const dist = clientY < r.top ? r.top - clientY : clientY > r.bottom ? clientY - r.bottom : 0;
      if (dist < bestDist) {
        bestDist = dist;
        best = idx;
      }
    });
    let overIdx = 0;
    const container = containers[best];
    if (container) {
      container.querySelectorAll<HTMLElement>("[data-dl-row]").forEach((el) => {
        const r = el.getBoundingClientRect();
        if (clientY > r.top + r.height / 2) overIdx += 1;
      });
    }
    const at = order[best] ?? { fi: 0, si: 0 };
    return { overFile: at.fi, overSection: at.si, overIdx };
  };

  const startDrag = (e: PointerEvent, fi: number, si: number, ri: number) => {
    e.preventDefault();
    setDrag({ fromFile: fi, fromSection: si, fromRow: ri, overFile: fi, overSection: si, overIdx: ri });
    const onMove = (ev: PointerEvent) => {
      const d = drag();
      if (!d) return;
      if (ev.clientY < 80) window.scrollBy(0, -12);
      else if (ev.clientY > window.innerHeight - 80) window.scrollBy(0, 12);
      setDrag({ ...d, ...dropTarget(ev.clientY) });
    };
    const onUp = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      const d = drag();
      setDrag(null);
      if (!d) return;
      const groups = files().map((f) => ({
        ...f,
        sections: f.sections.map((sec) => ({ ...sec, rows: [...sec.rows] })),
      }));
      const [moved] = groups[d.fromFile].sections[d.fromSection].rows.splice(d.fromRow, 1);
      if (!moved) return;
      let insertAt = d.overIdx;
      // Removing from the same section shifts later insertion points.
      if (d.overFile === d.fromFile && d.overSection === d.fromSection && d.fromRow < insertAt)
        insertAt -= 1;
      const target = groups[d.overFile].sections[d.overSection].rows;
      insertAt = Math.max(0, Math.min(insertAt, target.length));
      target.splice(insertAt, 0, moved);
      setFiles(groups);
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
  };

  // Drag a whole file onto another file: it becomes subtitle
  // section(s) inside the target (tetralogy into one file). A source
  // with one unnamed section takes its filename as the subtitle.
  const startFileDrag = (e: PointerEvent, fi: number) => {
    e.preventDefault();
    setFileDrag({ from: fi, over: fi });
    const onMove = (ev: PointerEvent) => {
      const d = fileDrag();
      if (!d) return;
      if (ev.clientY < 80) window.scrollBy(0, -12);
      else if (ev.clientY > window.innerHeight - 80) window.scrollBy(0, 12);
      const containers = document.querySelectorAll<HTMLElement>("[data-dl-file]");
      let best = d.from;
      let bestDist = Infinity;
      containers.forEach((el, idx) => {
        const r = el.getBoundingClientRect();
        const dist = ev.clientY < r.top ? r.top - ev.clientY : ev.clientY > r.bottom ? ev.clientY - r.bottom : 0;
        if (dist < bestDist) {
          bestDist = dist;
          best = idx;
        }
      });
      setFileDrag({ ...d, over: best });
    };
    const onUp = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      const d = fileDrag();
      setFileDrag(null);
      if (!d || d.over === d.from) return;
      const groups = files().map((f) => ({ ...f, sections: [...f.sections] }));
      const [source] = groups.splice(d.from, 1);
      const targetIdx = d.over > d.from ? d.over - 1 : d.over;
      // Subtitles are manual only: never auto-fill from the file name.
      const incoming = source.sections;
      // Drop the target's leading empty unnamed section when merging in.
      const existing = groups[targetIdx].sections.filter(
        (sec) => sec.rows.length > 0 || sec.subtitle.trim(),
      );
      groups[targetIdx] = { ...groups[targetIdx], sections: [...existing, ...incoming] };
      setFiles(groups);
      setMessage("已合并到同一文件。副标题需要的话手动填。");
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
  };

  // Drag a whole subtitle section (with its chapters) to reorder
  // within a file or move into another file.
  const startSectionDrag = (e: PointerEvent, fi: number, si: number) => {
    e.preventDefault();
    setSectionDrag({ fromFile: fi, fromSection: si, overFile: fi, overIdx: si });
    const onMove = (ev: PointerEvent) => {
      const d = sectionDrag();
      if (!d) return;
      if (ev.clientY < 80) window.scrollBy(0, -12);
      else if (ev.clientY > window.innerHeight - 80) window.scrollBy(0, 12);
      const containers = document.querySelectorAll<HTMLElement>("[data-dl-section]");
      const order = sectionOrder();
      let best = 0;
      let bestDist = Infinity;
      containers.forEach((el, idx) => {
        const r = el.getBoundingClientRect();
        if (r.height === 0) return; // collapsed away
        const dist = ev.clientY < r.top ? r.top - ev.clientY : ev.clientY > r.bottom ? ev.clientY - r.bottom : 0;
        if (dist < bestDist) {
          bestDist = dist;
          best = idx;
        }
      });
      const at = order[best] ?? { fi: 0, si: 0 };
      const rect = containers[best]?.getBoundingClientRect();
      const after = rect ? ev.clientY > rect.top + rect.height / 2 : false;
      setSectionDrag({ ...d, overFile: at.fi, overIdx: at.si + (after ? 1 : 0) });
    };
    const onUp = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      const d = sectionDrag();
      setSectionDrag(null);
      if (!d) return;
      const groups = files().map((f) => ({ ...f, sections: [...f.sections] }));
      const [moved] = groups[d.fromFile].sections.splice(d.fromSection, 1);
      if (!moved) return;
      if (groups[d.fromFile].sections.length === 0) {
        groups[d.fromFile].sections.push({ key: nextKey++, subtitle: "", collapsed: false, rows: [] });
      }
      let insertAt = d.overIdx;
      if (d.overFile === d.fromFile && d.fromSection < insertAt) insertAt -= 1;
      insertAt = Math.max(0, Math.min(insertAt, groups[d.overFile].sections.length));
      groups[d.overFile].sections.splice(insertAt, 0, moved);
      setFiles(groups);
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
  };

  const pollTask = (id: string) => {
    window.clearInterval(pollTimer);
    let tries = 0;
    pollTimer = window.setInterval(async () => {
      tries += 1;
      try {
        const page = await api.listTasks("crawl", undefined, 1, 20);
        const task = page.items.find((t) => t.id === id);
        if (!task) return;
        if (task.status === "done") {
          window.clearInterval(pollTimer);
          setBusy("");
          setMessage(task.result || "下载完成，已存入书库。");
        } else if (task.status === "failed") {
          window.clearInterval(pollTimer);
          setBusy("");
          setError(task.error || "下载失败，可在任务页重试。");
        } else if (task.result) {
          setMessage(`正在下载… ${task.result}`);
        }
        if (task.status !== "done" && task.status !== "failed" && tries > 900) {
          window.clearInterval(pollTimer);
          setBusy("");
          setMessage("下载还在进行，去任务页看进度。");
        }
      } catch {
        // 轮询失败不打断，下一轮再试。
      }
    }, 2000);
  };

  const download = async () => {
    const groups = files()
      .map((f) => ({
        filename: f.name.trim(),
        sections: f.sections
          .map((sec) => {
            // Optional 第X章 numbering follows the arranged order,
            // restarting under each subtitle.
            let n = 0;
            const prefix = () => (numberChapters() ? `第${++n}章 ` : "");
            return {
              subtitle: sec.subtitle.trim(),
              items: sec.rows.flatMap((r) => {
                if (r.pages.length > 0) {
                  const chosen = r.pages.filter((pg) => pg.checked);
                  if (chosen.length === 0) return [];
                  const head = prefix() + r.editTitle.trim();
                  return chosen.map((pg) => ({
                    url: r.url,
                    // One page chosen: plain chapter title; several:
                    // keep the page label so headings stay distinct.
                    title: chosen.length === 1 ? head : `${head}（${pg.label}）`,
                    pixiv: pg.pixiv,
                  }));
                }
                return r.checked
                  ? [
                      {
                        url: r.url,
                        title: prefix() + r.editTitle.trim(),
                        pixiv: r.pixiv,
                        cool18: r.cool18,
                      },
                    ]
                  : [];
              }),
            };
          })
          .filter((sec) => sec.items.length > 0),
      }))
      .filter((f) => f.sections.length > 0);
    setError("");
    setMessage("");
    if (groups.length === 0) {
      setError("先预览并勾选要下载的章节。");
      return;
    }
    setBusy("download");
    try {
      const task = await api.downloadCreate({
        files: groups,
        selector: selector().trim() || undefined,
        regex: regex().trim() || undefined,
      });
      setMessage("已入队下载…");
      pollTask(task.id);
    } catch (e) {
      setBusy("");
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  // 繁/简双版分页：只勾选指定字体（无标记的行不动）。
  const mapRows = (fn: (r: Row) => Row) =>
    setFiles(
      files().map((f) => ({
        ...f,
        sections: f.sections.map((sec) => ({ ...sec, rows: sec.rows.map(fn) })),
      })),
    );
  const checkAll = () =>
    mapRows((r) => ({
      ...r,
      checked: r.ok,
      pages: r.pages.map((pg) => ({ ...pg, checked: true })),
    }));
  // 按标题里的章节号排序（跨账号拼书用）：认 第X章 / #N / 尾部数字。
  const chapterNo = (title: string): number => {
    const cn: Record<string, number> = { 零:0, 一:1, 二:2, 三:3, 四:4, 五:5, 六:6, 七:7, 八:8, 九:9, 十:10, 百:100 };
    let m = title.match(/第([0-9]+)[章回篇节辑卷部]/);
    if (m) return parseInt(m[1], 10);
    m = title.match(/第([零一二三四五六七八九十百]+)[章回篇节辑卷部]/);
    if (m) {
      let n = 0, cur = 0;
      for (const ch of m[1]) {
        const v = cn[ch];
        if (v === 10 || v === 100) { n += (cur || 1) * v; cur = 0; }
        else cur = v;
      }
      return n + cur;
    }
    m = title.match(/#([0-9]+)/) || title.match(/([0-9]+)\s*$/);
    return m ? parseInt(m[1], 10) : Number.MAX_SAFE_INTEGER;
  };
  const sortByChapter = () =>
    setFiles(
      files().map((f) => ({
        ...f,
        sections: f.sections.map((sec) => ({
          ...sec,
          rows: [...sec.rows].sort((a, b) => chapterNo(a.editTitle) - chapterNo(b.editTitle)),
        })),
      })),
    );

  const allRows = (f: FileGroup) => f.sections.flatMap((sec) => sec.rows);
  const rowItems = (r: Row) =>
    r.pages.length > 0 ? r.pages.filter((pg) => pg.checked).length : r.checked ? 1 : 0;
  const rowChars = (r: Row) =>
    r.pages.length > 0
      ? r.pages.filter((pg) => pg.checked).reduce((n, pg) => n + pg.char_count, 0)
      : r.checked
        ? r.char_count
        : 0;
  const selectedCount = () =>
    files().reduce((n, f) => n + allRows(f).reduce((m, r) => m + rowItems(r), 0), 0);
  const selectedChars = () =>
    files().reduce((n, f) => n + allRows(f).reduce((m, r) => m + rowChars(r), 0), 0);
  const fileChars = (f: FileGroup) => allRows(f).reduce((n, r) => n + rowChars(r), 0);
  const fileCount = (f: FileGroup) => allRows(f).reduce((n, r) => n + rowItems(r), 0);

  return (
    <div>
      <h2>解析下载</h2>
      <div class="card">
        <textarea
          class="download-links"
          rows={5}
          placeholder={"贴小说链接，一行一个，可多个。\n普通网页、Pixiv 系列/单篇/作者页、cool18 搜索页/帖子"}
          value={links()}
          onInput={(e) => setLinks(e.currentTarget.value)}
        />
        <div class="toolbar">
          <input
            placeholder="选择器（可选，如 article.text-body）"
            value={selector()}
            onInput={(e) => setSelector(e.currentTarget.value)}
          />
          <input
            placeholder="正则（可选，取第 1 捕获组）"
            value={regex()}
            onInput={(e) => setRegex(e.currentTarget.value)}
          />
          <button disabled={busy() !== ""} onClick={preview}>
            {busy() === "preview" ? "预览中…" : "预览"}
          </button>
        </div>
        <p class="muted">
          选择器和正则都留空则自动识别正文。选择器支持书源规则语法（CSS 链 / XPath / @regex:）。
        </p>
        <div class="toolbar">
          <span class="muted">
            Pixiv Cookie：
            {cookieConfigured() === null ? "未知" : cookieConfigured() ? "已设置" : "未设置（下 Pixiv 需要）"}
          </span>
          <input
            type="password"
            placeholder="粘贴 PHPSESSID=... 更新"
            value={cookieInput()}
            onInput={(e) => setCookieInput(e.currentTarget.value)}
          />
          <span class="muted">请求间隔（秒，随机）</span>
          <input
            type="number"
            min="0"
            step="0.5"
            style={{ width: "64px" }}
            value={intervalMin()}
            onInput={(e) => setIntervalMin(e.currentTarget.value)}
          />
          <span class="muted">–</span>
          <input
            type="number"
            min="0"
            step="0.5"
            style={{ width: "64px" }}
            value={intervalMax()}
            onInput={(e) => setIntervalMax(e.currentTarget.value)}
          />
          <button onClick={saveCookie}>保存</button>
        </div>
      </div>

      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <Show when={message()}>
        <p class="muted">{message()}</p>
      </Show>

      <Show when={files().length > 0}>
        <p class="muted">
          共 {files().length} 个文件，已勾 {selectedCount()} 章、约 {selectedChars()} 字。
          按住 ✥ 拖动章节排序或跨副标题/文件移动；把整个文件拖到另一个文件上，
          它就并入对方文件；点内容片段看全文。
        </p>
        <div class="row" style={{ "margin-bottom": "8px" }}>
          <button disabled={busy() !== ""} onClick={loadAll}>
            加载全部正文
          </button>
          <button onClick={checkAll}>全勾</button>
          <button onClick={sortByChapter}>按章节号排序</button>
          <label class="download-number-toggle">
            <input
              type="checkbox"
              checked={numberChapters()}
              onChange={(e) => setNumberChapters(e.currentTarget.checked)}
            />
            按排序加第X章
          </label>
        </div>
        <For each={files()}>
          {(file, fi) => (
            <div
              class="card download-file"
              data-dl-file
              classList={{
                "download-file-drop":
                  !!fileDrag() && fileDrag()!.over === fi() && fileDrag()!.from !== fi(),
                "download-dragging": !!fileDrag() && fileDrag()!.from === fi(),
              }}
            >
              <div class="download-file-head">
                <span
                  class="download-handle"
                  title="拖到另一个文件上，合并为一个文件"
                  onPointerDown={(e) => startFileDrag(e, fi())}
                >
                  ✥
                </span>
                <button
                  class="download-collapse"
                  title={file.collapsed ? "展开" : "收起"}
                  onClick={() => patchFile(fi(), { collapsed: !file.collapsed })}
                >
                  {file.collapsed ? "▸" : "▾"}
                </button>
                <span class="download-file-icon">📄</span>
                <input
                  class="download-filename"
                  placeholder="文件名（如 苏雨的丝恋人生 1-2 作者：Allen）"
                  value={file.name}
                  onInput={(e) => patchFile(fi(), { name: e.currentTarget.value })}
                />
                <span class="muted">.txt</span>
                <span class="muted download-file-meta">
                  {fileCount(file)} 章 · {fileChars(file)} 字
                </span>
                <button
                  disabled={allRows(file).length > 0}
                  title={allRows(file).length > 0 ? "先把章节拖走或删掉" : "删掉这个空文件"}
                  onClick={() => removeFile(fi())}
                >
                  ✕
                </button>
              </div>
              <Show when={!file.collapsed}>
              <For each={file.sections}>
                {(section, si) => (
                  <>
                    <Show
                      when={
                        sectionDrag() &&
                        sectionDrag()!.overFile === fi() &&
                        sectionDrag()!.overIdx === si()
                      }
                    >
                      <div class="download-drop-line" />
                    </Show>
                    <div
                      class="download-section"
                      data-dl-section
                      classList={{
                        "download-dragging":
                          !!sectionDrag() &&
                          sectionDrag()!.fromFile === fi() &&
                          sectionDrag()!.fromSection === si(),
                      }}
                    >
                    <div class="download-section-head">
                      <span
                        class="download-handle"
                        title="拖动副标题（带章节一起）排序或移到其他文件"
                        onPointerDown={(e) => startSectionDrag(e, fi(), si())}
                      >
                        ✥
                      </span>
                      <button
                        class="download-collapse"
                        title={section.collapsed ? "展开" : "收起"}
                        onClick={() =>
                          patchSection(fi(), si(), { collapsed: !section.collapsed })
                        }
                      >
                        {section.collapsed ? "▸" : "▾"}
                      </button>
                      <input
                        class="download-subtitle"
                        placeholder="副标题（可空，如 第一部）"
                        value={section.subtitle}
                        onInput={(e) =>
                          patchSection(fi(), si(), { subtitle: e.currentTarget.value })
                        }
                      />
                      <span class="muted download-file-meta">
                        {section.rows.reduce((n, r) => n + rowItems(r), 0)} 章
                      </span>
                      <Show when={file.sections.length > 1}>
                        <button
                          title="删掉这个副标题（章节并入上一组）"
                          onClick={() => removeSection(fi(), si())}
                        >
                          ✕
                        </button>
                      </Show>
                    </div>
                    <Show when={!section.collapsed}>
                    <Show when={section.rows.length === 0}>
                      <p class="muted download-empty">把章节拖到这里</p>
                    </Show>
                    <For each={section.rows}>
                      {(r, ri) => (
                        <>
                          <Show
                            when={
                              drag() &&
                              drag()!.overFile === fi() &&
                              drag()!.overSection === si() &&
                              drag()!.overIdx === ri()
                            }
                          >
                            <div class="download-drop-line" />
                          </Show>
                          <div
                            class="download-row"
                            data-dl-row
                            classList={{
                              "download-dragging":
                                !!drag() &&
                                drag()!.fromFile === fi() &&
                                drag()!.fromSection === si() &&
                                drag()!.fromRow === ri(),
                            }}
                          >
                            <span
                              class="download-handle"
                              title="拖动排序 / 移到其他副标题或文件"
                              onPointerDown={(e) => startDrag(e, fi(), si(), ri())}
                            >
                              ✥
                            </span>
                            <input
                              type="checkbox"
                              checked={
                                r.pages.length > 0 ? r.pages.some((pg) => pg.checked) : r.checked
                              }
                              onChange={(e) => {
                                const on = e.currentTarget.checked;
                                patchRow(fi(), si(), ri(), {
                                  checked: on,
                                  pages: r.pages.map((pg) => ({ ...pg, checked: on })),
                                });
                              }}
                            />
                            <div class="download-row-main">
                              <input
                                class="download-title"
                                value={r.editTitle}
                                placeholder="（无标题）"
                                onInput={(e) =>
                                  patchRow(fi(), si(), ri(), { editTitle: e.currentTarget.value })
                                }
                              />
                              <div class="muted download-url">{r.url}</div>
                              <Show when={r.ok} fallback={<div class="error">{r.error}</div>}>
                                <Show
                                  when={r.paragraphs.length > 0}
                                  fallback={
                                    <div
                                      class="muted download-snippet"
                                      title="点击加载本章全文"
                                      onClick={() => clickSnippet(fi(), si(), ri())}
                                    >
                                      {r.char_count > 0 ? `${r.char_count} 字` : ""}
                                      {r.author ? ` · ${r.author}` : ""}
                                      {r.page_count > 1 ? ` · 共 ${r.page_count} 页` : ""}
                                      <span class="download-expand">
                                        {r.loading ? "（加载中…）" : "（点击加载全文）"}
                                      </span>
                                    </div>
                                  }
                                >
                                  <div
                                    class="muted download-snippet"
                                    title="点击看本章全文"
                                    onClick={() => clickSnippet(fi(), si(), ri())}
                                  >
                                    {r.char_count} 字{r.author ? ` · ${r.author}` : ""}
                                    {r.script ? ` · ${r.script}` : ""}
                                    {r.cached ? " · 缓存" : ""} · {r.snippet}
                                    <span class="download-expand">
                                      {r.expanded ? "（收起）" : "（点击看全文）"}
                                    </span>
                                  </div>
                                  <Show when={r.expanded}>
                                    <div class="download-content">
                                      <For each={r.paragraphs}>{(para) => <p>{para}</p>}</For>
                                    </div>
                                  </Show>
                                </Show>
                              </Show>
                            </div>
                            <div class="download-row-btns">
                              <button onClick={() => removeRow(fi(), si(), ri())}>✕</button>
                            </div>
                          </div>
                          <For each={r.pages}>
                            {(pg, pi) => (
                              <div class="download-page-row">
                                <input
                                  type="checkbox"
                                  checked={pg.checked}
                                  onChange={(e) =>
                                    patchPage(fi(), si(), ri(), pi(), {
                                      checked: e.currentTarget.checked,
                                    })
                                  }
                                />
                                <div class="download-row-main">
                                  <span class="download-page-label">{pg.label}</span>{" "}
                                  <span
                                    class="muted download-snippet"
                                    title="点击看本页全文"
                                    onClick={() =>
                                      patchPage(fi(), si(), ri(), pi(), {
                                        expanded: !pg.expanded,
                                      })
                                    }
                                  >
                                    {pg.char_count} 字 · {pg.snippet}
                                    <span class="download-expand">
                                      {pg.expanded ? "（收起）" : "（点击看全文）"}
                                    </span>
                                  </span>
                                  <Show when={pg.expanded}>
                                    <div class="download-content">
                                      <For each={pg.paragraphs}>{(para) => <p>{para}</p>}</For>
                                    </div>
                                  </Show>
                                </div>
                              </div>
                            )}
                          </For>
                        </>
                      )}
                    </For>
                    <Show
                      when={
                        drag() &&
                        drag()!.overFile === fi() &&
                        drag()!.overSection === si() &&
                        drag()!.overIdx === section.rows.length
                      }
                    >
                      <div class="download-drop-line" />
                    </Show>
                    </Show>
                    </div>
                    <Show
                      when={
                        sectionDrag() &&
                        sectionDrag()!.overFile === fi() &&
                        sectionDrag()!.overIdx === file.sections.length &&
                        si() === file.sections.length - 1
                      }
                    >
                      <div class="download-drop-line" />
                    </Show>
                  </>
                )}
              </For>
              <div class="row" style={{ "margin-top": "6px" }}>
                <button onClick={() => addSection(fi())}>＋ 新增副标题</button>
              </div>
              </Show>
            </div>
          )}
        </For>
        <div class="row" style={{ "margin-top": "10px" }}>
          <button onClick={addFile}>＋ 新增文件</button>
          <button disabled={busy() !== "" || selectedCount() === 0} onClick={download}>
            {busy() === "download" ? "下载中…" : `下载到书库（${selectedCount()} 章）`}
          </button>
        </div>
      </Show>
    </div>
  );
};

export default Download;
