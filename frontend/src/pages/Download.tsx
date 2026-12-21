import { createSignal, For, onCleanup, onMount, Show, type Component } from "solid-js";
import { api, type DownloadPreviewItem } from "../lib/api";

// 解析下载：贴链接（可多个）→ 预览成两级结构：一级是文件
// （文件名.txt），二级是文件里的章节标题。章节用十字把手拖动，
// 可在文件内排序、也可拖到另一个文件（作者多本书一次下多本）。
// 选择器/正则都留空时后端自动识别正文；选择器支持书源规则语法。

interface Row extends DownloadPreviewItem {
  checked: boolean;
  editTitle: string;
  expanded: boolean;
}

interface FileGroup {
  key: number;
  name: string;
  rows: Row[];
}

interface DragState {
  fromFile: number;
  fromRow: number;
  overFile: number;
  overIdx: number; // insertion index within overFile
}

let nextKey = 1;

const Download: Component = () => {
  const [links, setLinks] = createSignal("");
  const [selector, setSelector] = createSignal("");
  const [regex, setRegex] = createSignal("");
  const [files, setFiles] = createSignal<FileGroup[]>([]);
  const [busy, setBusy] = createSignal<"" | "preview" | "download">("");
  const [message, setMessage] = createSignal("");
  const [error, setError] = createSignal("");
  const [drag, setDrag] = createSignal<DragState | null>(null);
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
          rows: g.rows.map((i) => ({ ...i, editTitle: i.title, expanded: false })),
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

  const patchRow = (fi: number, ri: number, patch: Partial<Row>) =>
    setFiles(
      files().map((f, i) =>
        i === fi
          ? { ...f, rows: f.rows.map((r, j) => (j === ri ? { ...r, ...patch } : r)) }
          : f,
      ),
    );

  const removeRow = (fi: number, ri: number) =>
    setFiles(
      files().map((f, i) =>
        i === fi ? { ...f, rows: f.rows.filter((_, j) => j !== ri) } : f,
      ),
    );

  const addFile = () => setFiles([...files(), { key: nextKey++, name: "", rows: [] }]);

  const removeFile = (fi: number) => setFiles(files().filter((_, i) => i !== fi));

  // --- drag chapters by the cross handle (pointer events, touch ok) ---
  const dropTarget = (clientY: number): { overFile: number; overIdx: number } => {
    const containers = document.querySelectorAll<HTMLElement>("[data-dl-file]");
    let bestFile = 0;
    let bestDist = Infinity;
    containers.forEach((el, fi) => {
      const r = el.getBoundingClientRect();
      const dist = clientY < r.top ? r.top - clientY : clientY > r.bottom ? clientY - r.bottom : 0;
      if (dist < bestDist) {
        bestDist = dist;
        bestFile = fi;
      }
    });
    const container = containers[bestFile];
    let overIdx = 0;
    if (container) {
      container.querySelectorAll<HTMLElement>("[data-dl-row]").forEach((el) => {
        const r = el.getBoundingClientRect();
        if (clientY > r.top + r.height / 2) overIdx += 1;
      });
    }
    return { overFile: bestFile, overIdx };
  };

  const startDrag = (e: PointerEvent, fi: number, ri: number) => {
    e.preventDefault();
    setDrag({ fromFile: fi, fromRow: ri, overFile: fi, overIdx: ri });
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
      const groups = files().map((f) => ({ ...f, rows: [...f.rows] }));
      const [moved] = groups[d.fromFile].rows.splice(d.fromRow, 1);
      if (!moved) return;
      let insertAt = d.overIdx;
      // Removing from the same file shifts later insertion points.
      if (d.overFile === d.fromFile && d.fromRow < insertAt) insertAt -= 1;
      insertAt = Math.max(0, Math.min(insertAt, groups[d.overFile].rows.length));
      groups[d.overFile].rows.splice(insertAt, 0, moved);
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
        } else if (tries > 300) {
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
        items: f.rows
          .filter((r) => r.checked)
          .map((r) => ({ url: r.url, title: r.editTitle.trim(), pixiv: r.pixiv })),
      }))
      .filter((f) => f.items.length > 0);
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
  const filterScript = (want: string) =>
    setFiles(
      files().map((f) => ({
        ...f,
        rows: f.rows.map((r) =>
          r.script && r.script !== want ? { ...r, checked: false } : r.script === want ? { ...r, checked: true } : r,
        ),
      })),
    );
  const checkAll = () =>
    setFiles(files().map((f) => ({ ...f, rows: f.rows.map((r) => ({ ...r, checked: r.ok })) })));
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
        rows: [...f.rows].sort((a, b) => chapterNo(a.editTitle) - chapterNo(b.editTitle)),
      })),
    );

  const selectedCount = () =>
    files().reduce((n, f) => n + f.rows.filter((r) => r.checked).length, 0);
  const selectedChars = () =>
    files().reduce(
      (n, f) => n + f.rows.filter((r) => r.checked).reduce((m, r) => m + r.char_count, 0),
      0,
    );
  const fileChars = (f: FileGroup) =>
    f.rows.filter((r) => r.checked).reduce((n, r) => n + r.char_count, 0);

  return (
    <div>
      <h2>解析下载</h2>
      <div class="card">
        <textarea
          class="download-links"
          rows={5}
          placeholder={"贴小说链接，一行一个，可多个。\n普通网页，或 Pixiv 系列 / 单篇 / 作者页链接"}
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
          按住 ✥ 拖动章节排序或移到另一个文件；点内容片段看全文。
        </p>
        <div class="row" style={{ "margin-bottom": "8px" }}>
          <button onClick={() => filterScript("简体")}>只取简体</button>
          <button onClick={() => filterScript("繁体")}>只取繁体</button>
          <button onClick={checkAll}>全勾</button>
          <button onClick={sortByChapter}>按章节号排序</button>
        </div>
        <For each={files()}>
          {(file, fi) => (
            <div class="card download-file" data-dl-file>
              <div class="download-file-head">
                <span class="download-file-icon">📄</span>
                <input
                  class="download-filename"
                  placeholder="文件名（如 苏雨的丝恋人生 1-2 作者：Allen）"
                  value={file.name}
                  onInput={(e) => patchFile(fi(), { name: e.currentTarget.value })}
                />
                <span class="muted">.txt</span>
                <span class="muted download-file-meta">
                  {file.rows.filter((r) => r.checked).length} 章 · {fileChars(file)} 字
                </span>
                <button
                  disabled={file.rows.length > 0}
                  title={file.rows.length > 0 ? "先把章节拖走或删掉" : "删掉这个空文件"}
                  onClick={() => removeFile(fi())}
                >
                  ✕
                </button>
              </div>
              <Show when={file.rows.length === 0}>
                <p class="muted download-empty">把章节拖到这里</p>
              </Show>
              <For each={file.rows}>
                {(r, ri) => (
                  <>
                    <Show
                      when={
                        drag() && drag()!.overFile === fi() && drag()!.overIdx === ri()
                      }
                    >
                      <div class="download-drop-line" />
                    </Show>
                    <div
                      class="download-row"
                      data-dl-row
                      classList={{
                        "download-dragging":
                          !!drag() && drag()!.fromFile === fi() && drag()!.fromRow === ri(),
                      }}
                    >
                      <span
                        class="download-handle"
                        title="拖动排序 / 移到其他文件"
                        onPointerDown={(e) => startDrag(e, fi(), ri())}
                      >
                        ✥
                      </span>
                      <input
                        type="checkbox"
                        checked={r.checked}
                        onChange={(e) =>
                          patchRow(fi(), ri(), { checked: e.currentTarget.checked })
                        }
                      />
                      <div class="download-row-main">
                        <input
                          class="download-title"
                          value={r.editTitle}
                          placeholder="（无标题）"
                          onInput={(e) =>
                            patchRow(fi(), ri(), { editTitle: e.currentTarget.value })
                          }
                        />
                        <div class="muted download-url">{r.url}</div>
                        <Show when={r.ok} fallback={<div class="error">{r.error}</div>}>
                          <div
                            class="muted download-snippet"
                            title="点击看本章全文"
                            onClick={() => patchRow(fi(), ri(), { expanded: !r.expanded })}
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
                      </div>
                      <div class="download-row-btns">
                        <button onClick={() => removeRow(fi(), ri())}>✕</button>
                      </div>
                    </div>
                  </>
                )}
              </For>
              <Show
                when={
                  drag() && drag()!.overFile === fi() && drag()!.overIdx === file.rows.length
                }
              >
                <div class="download-drop-line" />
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
