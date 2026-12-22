import { createEffect, createSignal, For, onCleanup, onMount, Show, type Component } from "solid-js";
import { createStore, produce } from "solid-js/store";
import { api, type DownloadPreviewItem } from "../lib/api";

// 解析下载：贴链接（可多个）→ 预览成四级结构：文件 → 副标题（可空）
// → 章节 → 分页。章节用十字把手拖动，可跨副标题/跨文件移动；把整个
// 文件拖到另一个文件上合并为一个文件；副标题可整组拖动。
// 选择器/正则都留空时后端自动识别正文；选择器支持书源规则语法。
//
// files 用 createStore + produce 原地改：<For> 按对象引用判重，
// 不可变 patch 换新引用会整组重建 DOM（输入框每敲一字就失焦）。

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
  loaded: boolean; // 正文已抓（哪怕为空），不再重复请求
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
  const [files, setFiles] = createStore<FileGroup[]>([]);
  const [busy, setBusy] = createSignal<"" | "preview" | "loadall" | "download">("");
  const [loadingRows, setLoadingRows] = createSignal(0);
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
  // 状态接口没成功读到之前，间隔输入框里是默认值，不能拿去覆盖服务器。
  let intervalLoaded = false;
  onMount(async () => {
    try {
      const r = await api.pixivCookieStatus();
      setCookieConfigured(r.configured);
      setIntervalMin(String(r.interval_min_s));
      setIntervalMax(String(r.interval_max_s));
      intervalLoaded = true;
    } catch {
      setCookieConfigured(null);
    }
  });
  const saveCookie = async () => {
    const body: { cookie?: string; interval_min_s?: number; interval_max_s?: number } = {};
    if (cookieInput().trim()) body.cookie = cookieInput().trim();
    if (intervalLoaded) {
      const min = parseFloat(intervalMin());
      const max = parseFloat(intervalMax());
      if (!Number.isFinite(min) || !Number.isFinite(max) || min < 0 || max < 0) {
        setError("请求间隔要填数字（秒），不能留空。");
        return;
      }
      if (min > max) {
        setError("请求间隔最小值不能大于最大值。");
        return;
      }
      body.interval_min_s = min;
      body.interval_max_s = max;
    } else if (!body.cookie) {
      setError("还没读到服务器上的 Pixiv 设置，稍后再试。");
      return;
    }
    try {
      const r = await api.pixivCookieSet(body);
      setCookieConfigured(r.configured);
      setIntervalMin(String(r.interval_min_s));
      setIntervalMax(String(r.interval_max_s));
      intervalLoaded = true;
      setCookieInput("");
      setMessage(`已保存：Pixiv 请求间隔 ${r.interval_min_s}–${r.interval_max_s} 秒随机。`);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  // 组件卸载后，迟到的预览/加载全部/轮询结果一律丢弃。
  let gen = 0;
  let pollTimer: number | undefined;
  let pollGen = 0;
  let activeDragCleanup: (() => void) | null = null;
  onCleanup(() => {
    gen += 1;
    pollGen += 1;
    window.clearInterval(pollTimer);
    activeDragCleanup?.();
  });

  // 预览时用的选择器/正则快照：之后改输入框不影响已预览章节的
  // 加载与下载（所见即所得）。
  const [previewSpec, setPreviewSpec] = createSignal<{ selector: string; regex: string }>({
    selector: "",
    regex: "",
  });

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
    if (files.length > 0 && !window.confirm("重新预览会丢掉当前编排（改名/分组/勾选），继续？")) {
      return;
    }
    const myGen = ++gen;
    const spec = { selector: selector().trim(), regex: regex().trim() };
    setBusy("preview");
    try {
      const res = await api.downloadPreview(urls, spec.selector, spec.regex);
      if (myGen !== gen) return;
      setPreviewSpec(spec);
      const groups: FileGroup[] = res.groups.map((g) => ({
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
              loaded: i.paragraphs.length > 0 || i.pages.length > 0,
              pages: i.pages.map((pg) => ({ ...pg, expanded: false })),
            })),
          },
        ],
      }));
      setFiles(
        produce((draft) => {
          draft.length = 0;
          draft.push(...groups);
        }),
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
      if (myGen === gen) setError(e instanceof Error ? e.message : String(e));
    } finally {
      if (myGen === gen) setBusy("");
    }
  };

  // 按对象身份找章节当前位置（拖动/排序/删除后下标会变，身份不变）。
  const locateRow = (row: Row): [number, number, number] | null => {
    for (let fi = 0; fi < files.length; fi++)
      for (let si = 0; si < files[fi].sections.length; si++) {
        const ri = files[fi].sections[si].rows.indexOf(row);
        if (ri >= 0) return [fi, si, ri];
      }
    return null;
  };

  // Preview rows are metadata-only; clicking a chapter loads its
  // full text + page split on demand (one short request).
  const inFlight = new WeakMap<Row, Promise<boolean>>();
  const loadRow = (row: Row): Promise<boolean> => {
    if (row.loaded) return Promise.resolve(true);
    const existing = inFlight.get(row);
    if (existing) return existing;
    const spec = previewSpec();
    const job = (async (): Promise<boolean> => {
      const at = locateRow(row);
      if (at) setFiles(at[0], "sections", at[1], "rows", at[2], "loading", true);
      setLoadingRows((n) => n + 1);
      try {
        const full = await api.downloadFetchOne({
          url: row.url,
          selector: spec.selector || undefined,
          regex: spec.regex || undefined,
          pixiv: row.pixiv,
          cool18: row.cool18,
          sis001: row.sis001,
        });
        const now = locateRow(row);
        if (now) {
          setFiles(now[0], "sections", now[1], "rows", now[2], {
            loading: false,
            loaded: true,
            expanded: true,
            char_count: full.char_count,
            snippet: full.snippet,
            paragraphs: full.paragraphs,
            script: full.script,
            page_count: full.page_count,
            author: full.author || row.author,
            pages: full.pages.map((pg) => ({
              ...pg,
              checked: pg.checked && row.checked,
              expanded: false,
            })),
          });
        }
        return true;
      } catch (e) {
        const now = locateRow(row);
        if (now) setFiles(now[0], "sections", now[1], "rows", now[2], "loading", false);
        setError(e instanceof Error ? e.message : String(e));
        return false;
      } finally {
        setLoadingRows((n) => n - 1);
        inFlight.delete(row);
      }
    })();
    inFlight.set(row, job);
    return job;
  };

  const clickSnippet = (row: Row) => {
    if (!row.loaded) {
      void loadRow(row);
      return;
    }
    const at = locateRow(row);
    if (!at) return;
    if (row.pages.length > 0) {
      // 多分页章：点片段展开/收起全部页全文。
      const target = !row.pages.some((pg) => pg.expanded);
      setFiles(
        produce((draft) => {
          draft[at[0]].sections[at[1]].rows[at[2]].pages.forEach((pg) => {
            pg.expanded = target;
          });
        }),
      );
    } else {
      setFiles(at[0], "sections", at[1], "rows", at[2], "expanded", !row.expanded);
    }
  };

  // Load every chapter one by one (short requests, no proxy timeout)
  // so page-level checkboxes appear for the whole preview.
  const loadAll = async () => {
    const targets: Row[] = [];
    files.forEach((f) =>
      f.sections.forEach((sec) =>
        sec.rows.forEach((r) => {
          if (r.ok && !r.loaded) targets.push(r);
        }),
      ),
    );
    if (targets.length === 0) return;
    const myGen = gen;
    setBusy("loadall");
    let done = 0;
    for (const row of targets) {
      if (myGen !== gen) return; // 已卸载或重新预览
      if (!(await loadRow(row))) break;
      // Collapse again: loading all is for page checkboxes, not reading.
      const at = locateRow(row);
      if (at) setFiles(at[0], "sections", at[1], "rows", at[2], "expanded", false);
      done += 1;
      setMessage(`加载正文 ${done}/${targets.length}…`);
    }
    if (myGen !== gen) return;
    setBusy("");
    if (done === targets.length) setMessage(`正文已全部加载（${done} 章），分页可逐页勾选。`);
  };

  const removeRow = (fi: number, si: number, ri: number) =>
    setFiles(
      produce((draft) => {
        draft[fi].sections[si].rows.splice(ri, 1);
      }),
    );

  const addFile = () =>
    setFiles(
      produce((draft) => {
        draft.push({
          key: nextKey++,
          name: "",
          collapsed: false,
          sections: [{ key: nextKey++, subtitle: "", collapsed: false, rows: [] }],
        });
      }),
    );

  const removeFile = (fi: number) =>
    setFiles(
      produce((draft) => {
        draft.splice(fi, 1);
      }),
    );

  const addSection = (fi: number) =>
    setFiles(
      produce((draft) => {
        draft[fi].sections.push({ key: nextKey++, subtitle: "", collapsed: false, rows: [] });
      }),
    );

  // Deleting a subtitle keeps its chapters: they merge into the
  // previous section (appended), or prepend into the next one when
  // deleting the first, so chapter order is preserved.
  const removeSection = (fi: number, si: number) =>
    setFiles(
      produce((draft) => {
        const sections = draft[fi].sections;
        if (sections.length <= 1) return;
        const [gone] = sections.splice(si, 1);
        if (si === 0) sections[0].rows.unshift(...gone.rows);
        else sections[si - 1].rows.push(...gone.rows);
      }),
    );

  // --- pointer drag plumbing (touch ok) ---
  // Handles pointercancel, multi-touch (only the starting pointer
  // counts), rAF-throttled moves, edge auto-scroll that keeps
  // scrolling while the finger rests at the edge, and cleanup on
  // unmount. onUp(cancelled) fires exactly once.
  const startPointerDrag = (
    e: PointerEvent,
    onMove: (clientY: number) => void,
    onUp: (cancelled: boolean) => void,
  ) => {
    if (e.button !== 0) return;
    e.preventDefault();
    const pointerId = e.pointerId;
    let lastY = e.clientY;
    let raf = 0;
    const runMove = () => {
      raf = 0;
      onMove(lastY);
    };
    const handleMove = (ev: PointerEvent) => {
      if (ev.pointerId !== pointerId) return;
      lastY = ev.clientY;
      if (!raf) raf = requestAnimationFrame(runMove);
    };
    const scrollTimer = window.setInterval(() => {
      if (lastY < 80) {
        window.scrollBy(0, -12);
        onMove(lastY);
      } else if (lastY > window.innerHeight - 80) {
        window.scrollBy(0, 12);
        onMove(lastY);
      }
    }, 50);
    const cleanup = () => {
      window.removeEventListener("pointermove", handleMove);
      window.removeEventListener("pointerup", handleUp);
      window.removeEventListener("pointercancel", handleCancel);
      window.clearInterval(scrollTimer);
      if (raf) cancelAnimationFrame(raf);
      if (activeDragCleanup === cleanup) activeDragCleanup = null;
    };
    const handleUp = (ev: PointerEvent) => {
      if (ev.pointerId !== pointerId) return;
      cleanup();
      onUp(false);
    };
    const handleCancel = (ev: PointerEvent) => {
      if (ev.pointerId !== pointerId) return;
      cleanup();
      onUp(true);
    };
    activeDragCleanup = cleanup;
    window.addEventListener("pointermove", handleMove);
    window.addEventListener("pointerup", handleUp);
    window.addEventListener("pointercancel", handleCancel);
  };

  // Nearest [data-dl-section] container to clientY. Position comes
  // from data attributes, not DOM order, so collapsed files (whose
  // sections aren't rendered) can't shift the mapping. Returns null
  // when the pointer is far from every container (drag-away cancel).
  const nearestSection = (
    clientY: number,
    includeCollapsed: boolean,
  ): { fi: number; si: number; el: HTMLElement } | null => {
    let best: { fi: number; si: number; el: HTMLElement } | null = null;
    let bestDist = Infinity;
    document.querySelectorAll<HTMLElement>("[data-dl-section]").forEach((el) => {
      if (!includeCollapsed && el.dataset.dlCollapsed === "1") return;
      const r = el.getBoundingClientRect();
      if (r.height === 0) return;
      const dist = clientY < r.top ? r.top - clientY : clientY > r.bottom ? clientY - r.bottom : 0;
      if (dist < bestDist) {
        bestDist = dist;
        best = { fi: Number(el.dataset.dlFi), si: Number(el.dataset.dlSi), el };
      }
    });
    return bestDist > 140 ? null : best;
  };

  const startDrag = (e: PointerEvent, fi: number, si: number, ri: number) => {
    setDrag({ fromFile: fi, fromSection: si, fromRow: ri, overFile: fi, overSection: si, overIdx: ri });
    startPointerDrag(
      e,
      (clientY) => {
        const d = drag();
        if (!d) return;
        const near = nearestSection(clientY, false);
        if (!near) {
          // Dragged away: back to origin (release = no move).
          setDrag({ ...d, overFile: d.fromFile, overSection: d.fromSection, overIdx: d.fromRow });
          return;
        }
        let overIdx = 0;
        near.el.querySelectorAll<HTMLElement>("[data-dl-row]").forEach((el) => {
          const r = el.getBoundingClientRect();
          if (clientY > r.top + r.height / 2) overIdx += 1;
        });
        setDrag({ ...d, overFile: near.fi, overSection: near.si, overIdx });
      },
      (cancelled) => {
        const d = drag();
        setDrag(null);
        if (cancelled || !d) return;
        setFiles(
          produce((draft) => {
            const [moved] = draft[d.fromFile].sections[d.fromSection].rows.splice(d.fromRow, 1);
            if (!moved) return;
            let insertAt = d.overIdx;
            // Removing from the same section shifts later insertion points.
            if (d.overFile === d.fromFile && d.overSection === d.fromSection && d.fromRow < insertAt)
              insertAt -= 1;
            const target = draft[d.overFile].sections[d.overSection].rows;
            insertAt = Math.max(0, Math.min(insertAt, target.length));
            target.splice(insertAt, 0, moved);
          }),
        );
      },
    );
  };

  // Drag a whole file onto another file: it merges into the target
  // as subtitle section(s). Subtitles are manual only: never
  // auto-fill from the file name.
  const startFileDrag = (e: PointerEvent, fi: number) => {
    setFileDrag({ from: fi, over: fi });
    startPointerDrag(
      e,
      (clientY) => {
        const d = fileDrag();
        if (!d) return;
        let best = d.from;
        let bestDist = Infinity;
        document.querySelectorAll<HTMLElement>("[data-dl-file]").forEach((el) => {
          const r = el.getBoundingClientRect();
          const dist = clientY < r.top ? r.top - clientY : clientY > r.bottom ? clientY - r.bottom : 0;
          if (dist < bestDist) {
            bestDist = dist;
            best = Number(el.dataset.dlFi);
          }
        });
        setFileDrag({ ...d, over: bestDist > 140 ? d.from : best });
      },
      (cancelled) => {
        const d = fileDrag();
        setFileDrag(null);
        if (cancelled || !d || d.over === d.from) return;
        setFiles(
          produce((draft) => {
            const [source] = draft.splice(d.from, 1);
            const targetIdx = d.over > d.from ? d.over - 1 : d.over;
            const target = draft[targetIdx];
            // Drop only the target's leading empty unnamed section.
            if (
              target.sections.length > 0 &&
              target.sections[0].rows.length === 0 &&
              !target.sections[0].subtitle.trim()
            ) {
              target.sections.splice(0, 1);
            }
            target.sections.push(...source.sections);
          }),
        );
        setMessage("已合并到同一文件。副标题需要的话手动填。");
      },
    );
  };

  // Drag a whole subtitle section (with its chapters) to reorder
  // within a file or move into another file.
  const startSectionDrag = (e: PointerEvent, fi: number, si: number) => {
    setSectionDrag({ fromFile: fi, fromSection: si, overFile: fi, overIdx: si });
    startPointerDrag(
      e,
      (clientY) => {
        const d = sectionDrag();
        if (!d) return;
        const near = nearestSection(clientY, true);
        if (!near) {
          setSectionDrag({ ...d, overFile: d.fromFile, overIdx: d.fromSection });
          return;
        }
        const rect = near.el.getBoundingClientRect();
        const after = clientY > rect.top + rect.height / 2;
        setSectionDrag({ ...d, overFile: near.fi, overIdx: near.si + (after ? 1 : 0) });
      },
      (cancelled) => {
        const d = sectionDrag();
        setSectionDrag(null);
        if (cancelled || !d) return;
        // Dropped back where it started: no-op (don't spawn an
        // empty replacement section).
        if (d.overFile === d.fromFile && (d.overIdx === d.fromSection || d.overIdx === d.fromSection + 1))
          return;
        setFiles(
          produce((draft) => {
            const [moved] = draft[d.fromFile].sections.splice(d.fromSection, 1);
            if (!moved) return;
            if (draft[d.fromFile].sections.length === 0) {
              draft[d.fromFile].sections.push({
                key: nextKey++,
                subtitle: "",
                collapsed: false,
                rows: [],
              });
            }
            let insertAt = d.overIdx;
            if (d.overFile === d.fromFile && d.fromSection < insertAt) insertAt -= 1;
            insertAt = Math.max(0, Math.min(insertAt, draft[d.overFile].sections.length));
            draft[d.overFile].sections.splice(insertAt, 0, moved);
          }),
        );
      },
    );
  };

  const pollTask = (id: string) => {
    window.clearInterval(pollTimer);
    const myGen = ++pollGen;
    let tries = 0;
    let inFlightPoll = false;
    pollTimer = window.setInterval(async () => {
      if (inFlightPoll) return; // 慢响应不叠加、不乱序
      inFlightPoll = true;
      tries += 1;
      try {
        const page = await api.listTasks("crawl", undefined, 1, 100);
        if (myGen !== pollGen) return;
        const task = page.items.find((t) => t.id === id);
        if (task?.status === "done") {
          window.clearInterval(pollTimer);
          setBusy("");
          setMessage(task.result || "下载完成，已存入书库。");
          return;
        }
        if (task?.status === "failed") {
          window.clearInterval(pollTimer);
          setBusy("");
          setError(task.error || "下载失败，可在任务页重试。");
          return;
        }
        if (task?.result) setMessage(`正在下载… ${task.result}`);
        // 找不到任务（被挤出列表）也计入超时，不能无限轮询。
        if (tries > 900) {
          window.clearInterval(pollTimer);
          setBusy("");
          setMessage("下载还在进行，去任务页看进度。");
        }
      } catch {
        // 轮询失败不打断，下一轮再试。
      } finally {
        inFlightPoll = false;
      }
    }, 2000);
  };

  const download = async () => {
    const spec = previewSpec();
    const groups = files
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
                        sis001: r.sis001,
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
        selector: spec.selector || undefined,
        regex: spec.regex || undefined,
      });
      setMessage("已入队下载…");
      pollTask(task.id);
    } catch (e) {
      setBusy("");
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const checkAll = () =>
    setFiles(
      produce((draft) => {
        draft.forEach((f) =>
          f.sections.forEach((sec) =>
            sec.rows.forEach((r) => {
              r.checked = r.ok;
              r.pages.forEach((pg) => {
                pg.checked = true;
              });
            }),
          ),
        );
      }),
    );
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
      produce((draft) => {
        draft.forEach((f) =>
          f.sections.forEach((sec) => {
            sec.rows.sort((a, b) => chapterNo(a.editTitle) - chapterNo(b.editTitle));
          }),
        );
      }),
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
    files.reduce((n, f) => n + allRows(f).reduce((m, r) => m + rowItems(r), 0), 0);
  const selectedChars = () =>
    files.reduce((n, f) => n + allRows(f).reduce((m, r) => m + rowChars(r), 0), 0);
  const fileChars = (f: FileGroup) => allRows(f).reduce((n, r) => n + rowChars(r), 0);
  const fileCount = (f: FileGroup) => allRows(f).reduce((n, r) => n + rowItems(r), 0);

  return (
    <div>
      <h2>解析下载</h2>
      <div class="card">
        <textarea
          class="download-links"
          rows={5}
          placeholder={"贴小说链接，一行一个，可多个。\n普通网页、Pixiv 系列/单篇/作者页、cool18 搜索页/帖子、sis001 帖子"}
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

      <Show when={files.length > 0}>
        <p class="muted">
          共 {files.length} 个文件，已勾 {selectedCount()} 章、约 {selectedChars()} 字。
          按住 ✥ 拖动章节排序或跨副标题/文件移动；把整个文件拖到另一个文件上，
          它就并入对方文件；点内容片段看全文。
        </p>
        <div class="row" style={{ "margin-bottom": "8px" }}>
          <button disabled={busy() !== ""} onClick={loadAll}>
            加载全部正文
          </button>
          <button disabled={busy() !== ""} onClick={checkAll}>
            全勾
          </button>
          <button disabled={busy() !== ""} onClick={sortByChapter}>
            按章节号排序
          </button>
          <label class="download-number-toggle">
            <input
              type="checkbox"
              checked={numberChapters()}
              onChange={(e) => setNumberChapters(e.currentTarget.checked)}
            />
            按排序加第X章
          </label>
        </div>
        <For each={files}>
          {(file, fi) => (
            <div
              class="card download-file"
              data-dl-file
              data-dl-fi={fi()}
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
                  onClick={() => setFiles(fi(), "collapsed", !file.collapsed)}
                >
                  {file.collapsed ? "▸" : "▾"}
                </button>
                <span class="download-file-icon">📄</span>
                <input
                  class="download-filename"
                  placeholder="文件名（如 苏雨的丝恋人生 1-2 作者：Allen）"
                  value={file.name}
                  onInput={(e) => setFiles(fi(), "name", e.currentTarget.value)}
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
                      data-dl-fi={fi()}
                      data-dl-si={si()}
                      data-dl-collapsed={section.collapsed ? "1" : "0"}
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
                          setFiles(fi(), "sections", si(), "collapsed", !section.collapsed)
                        }
                      >
                        {section.collapsed ? "▸" : "▾"}
                      </button>
                      <input
                        class="download-subtitle"
                        placeholder="副标题（可空，如 第一部）"
                        value={section.subtitle}
                        onInput={(e) =>
                          setFiles(fi(), "sections", si(), "subtitle", e.currentTarget.value)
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
                              ref={(el) => {
                                createEffect(() => {
                                  el.indeterminate =
                                    r.pages.length > 0 &&
                                    r.pages.some((pg) => pg.checked) &&
                                    !r.pages.every((pg) => pg.checked);
                                });
                              }}
                              onChange={(e) => {
                                const on = e.currentTarget.checked;
                                setFiles(
                                  produce((draft) => {
                                    const row = draft[fi()].sections[si()].rows[ri()];
                                    row.checked = on;
                                    row.pages.forEach((pg) => {
                                      pg.checked = on;
                                    });
                                  }),
                                );
                              }}
                            />
                            <div class="download-row-main">
                              <input
                                class="download-title"
                                value={r.editTitle}
                                placeholder="（无标题）"
                                onInput={(e) =>
                                  setFiles(
                                    fi(),
                                    "sections",
                                    si(),
                                    "rows",
                                    ri(),
                                    "editTitle",
                                    e.currentTarget.value,
                                  )
                                }
                              />
                              <div class="muted download-url">{r.url}</div>
                              <Show when={r.ok} fallback={<div class="error">{r.error}</div>}>
                                <div
                                  class="muted download-snippet"
                                  title={r.loaded ? "点击看本章全文" : "点击加载本章全文"}
                                  onClick={() => clickSnippet(r)}
                                >
                                  {r.char_count > 0 ? `${r.char_count} 字` : ""}
                                  {r.author ? ` · ${r.author}` : ""}
                                  {r.script ? ` · ${r.script}` : ""}
                                  {r.cached ? " · 缓存" : ""}
                                  {r.page_count > 1 ? ` · 共 ${r.page_count} 页` : ""}
                                  {r.snippet ? ` · ${r.snippet}` : ""}
                                  <span class="download-expand">
                                    {r.loading
                                      ? "（加载中…）"
                                      : !r.loaded
                                        ? "（点击加载全文）"
                                        : r.pages.length > 0
                                          ? r.pages.some((pg) => pg.expanded)
                                            ? "（收起分页全文）"
                                            : "（点击展开分页全文）"
                                          : r.expanded
                                            ? "（收起）"
                                            : "（点击看全文）"}
                                  </span>
                                </div>
                                <Show when={r.loaded && r.pages.length === 0 && r.expanded}>
                                  <div class="download-content">
                                    <Show
                                      when={r.paragraphs.length > 0}
                                      fallback={<p class="muted">（正文为空）</p>}
                                    >
                                      <For each={r.paragraphs}>{(para) => <p>{para}</p>}</For>
                                    </Show>
                                  </div>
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
                                    setFiles(
                                      fi(),
                                      "sections",
                                      si(),
                                      "rows",
                                      ri(),
                                      "pages",
                                      pi(),
                                      "checked",
                                      e.currentTarget.checked,
                                    )
                                  }
                                />
                                <div class="download-row-main">
                                  <span class="download-page-label">{pg.label}</span>{" "}
                                  <span
                                    class="muted download-snippet"
                                    title="点击看本页全文"
                                    onClick={() =>
                                      setFiles(
                                        fi(),
                                        "sections",
                                        si(),
                                        "rows",
                                        ri(),
                                        "pages",
                                        pi(),
                                        "expanded",
                                        !pg.expanded,
                                      )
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
          <button
            disabled={busy() !== "" || loadingRows() > 0 || selectedCount() === 0}
            onClick={download}
          >
            {busy() === "download" ? "下载中…" : `下载到书库（${selectedCount()} 章）`}
          </button>
        </div>
      </Show>
    </div>
  );
};

export default Download;
