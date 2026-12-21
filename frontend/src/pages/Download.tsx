import { createSignal, For, onCleanup, Show, type Component } from "solid-js";
import { api, type DownloadPreviewItem } from "../lib/api";

// 解析下载：贴链接（可多个）→ 预览章节列表（勾选/排序/改标题）→
// 确认后入队下载，txt 落进书库目录并自动扫描。选择器/正则都留空时
// 后端自动识别正文块；选择器支持书源规则语法（CSS 链/XPath/@regex:）。

interface Row extends DownloadPreviewItem {
  checked: boolean;
  editTitle: string;
  expanded: boolean;
}

const Download: Component = () => {
  const [links, setLinks] = createSignal("");
  const [selector, setSelector] = createSignal("");
  const [regex, setRegex] = createSignal("");
  const [filename, setFilename] = createSignal("");
  const [merge, setMerge] = createSignal(true);
  const [rows, setRows] = createSignal<Row[]>([]);
  const [busy, setBusy] = createSignal<"" | "preview" | "download">("");
  const [message, setMessage] = createSignal("");
  const [error, setError] = createSignal("");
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
      setRows(res.items.map((i) => ({ ...i, checked: i.ok, editTitle: i.title, expanded: false })));
      const first = res.items.find((i) => i.ok && i.title);
      if (first && !filename().trim()) setFilename(first.title);
      const failed = res.items.filter((i) => !i.ok).length;
      setMessage(
        failed > 0
          ? `预览完成，${failed} 个链接提取失败（可改选择器/正则后重新预览）。`
          : "预览完成，确认顺序和文件名后点下载。",
      );
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy("");
    }
  };

  const patchRow = (idx: number, patch: Partial<Row>) =>
    setRows(rows().map((r, i) => (i === idx ? { ...r, ...patch } : r)));

  const move = (idx: number, dir: -1 | 1) => {
    const list = [...rows()];
    const j = idx + dir;
    if (j < 0 || j >= list.length) return;
    [list[idx], list[j]] = [list[j], list[idx]];
    setRows(list);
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
    const selected = rows().filter((r) => r.checked);
    setError("");
    setMessage("");
    if (selected.length === 0) {
      setError("先预览并勾选要下载的部分。");
      return;
    }
    setBusy("download");
    try {
      const task = await api.downloadCreate({
        items: selected.map((r) => ({ url: r.url, title: r.editTitle.trim() })),
        selector: selector().trim() || undefined,
        regex: regex().trim() || undefined,
        filename: filename().trim(),
        merge: merge(),
      });
      setMessage("已入队下载…");
      pollTask(task.id);
    } catch (e) {
      setBusy("");
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const selectedCount = () => rows().filter((r) => r.checked).length;
  const selectedChars = () =>
    rows().filter((r) => r.checked).reduce((n, r) => n + r.char_count, 0);

  return (
    <div>
      <h2>解析下载</h2>
      <div class="card">
        <textarea
          class="download-links"
          rows={5}
          placeholder={"贴小说链接，一行一个，可多个（按顺序合并）。\n如 https://www.1006sd.com/article.php?id=2093"}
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
        </div>
        <p class="muted">
          选择器和正则都留空则自动识别正文。选择器支持书源规则语法（CSS 链 / XPath / @regex:）。
        </p>
        <div class="toolbar">
          <input
            placeholder="保存文件名（如 苏雨的丝恋人生 1-2 作者：Allen.txt）"
            value={filename()}
            onInput={(e) => setFilename(e.currentTarget.value)}
          />
          <label class="download-merge">
            <input
              type="checkbox"
              checked={merge()}
              onChange={(e) => setMerge(e.currentTarget.checked)}
            />
            合并成一个文件
          </label>
          <button disabled={busy() !== ""} onClick={preview}>
            {busy() === "preview" ? "预览中…" : "预览"}
          </button>
        </div>
      </div>

      <Show when={error()}>
        <p class="error">{error()}</p>
      </Show>
      <Show when={message()}>
        <p class="muted">{message()}</p>
      </Show>

      <Show when={rows().length > 0}>
        <div class="card">
          <p class="muted">
            共 {rows().length} 部分，已勾 {selectedCount()} 部分、约 {selectedChars()} 字。
            标题可改（写进 txt 作章节标题），顺序可调。
          </p>
          <For each={rows()}>
            {(r, i) => (
              <div class="download-row">
                <input
                  type="checkbox"
                  checked={r.checked}
                  onChange={(e) => patchRow(i(), { checked: e.currentTarget.checked })}
                />
                <div class="download-row-main">
                  <input
                    class="download-title"
                    value={r.editTitle}
                    placeholder="（无标题）"
                    onInput={(e) => patchRow(i(), { editTitle: e.currentTarget.value })}
                  />
                  <div class="muted download-url">{r.url}</div>
                  <Show when={r.ok} fallback={<div class="error">{r.error}</div>}>
                    <div
                      class="muted download-snippet"
                      title="点击看本章全文"
                      onClick={() => patchRow(i(), { expanded: !r.expanded })}
                    >
                      {r.char_count} 字{r.cached ? " · 缓存" : ""} · {r.snippet}
                      <span class="download-expand">{r.expanded ? "（收起）" : "（点击看全文）"}</span>
                    </div>
                    <Show when={r.expanded}>
                      <div class="download-content">
                        <For each={r.paragraphs}>{(para) => <p>{para}</p>}</For>
                      </div>
                    </Show>
                  </Show>
                </div>
                <div class="download-row-btns">
                  <button onClick={() => move(i(), -1)}>↑</button>
                  <button onClick={() => move(i(), 1)}>↓</button>
                  <button onClick={() => setRows(rows().filter((_, j) => j !== i()))}>✕</button>
                </div>
              </div>
            )}
          </For>
          <div class="row" style={{ "margin-top": "10px" }}>
            <button disabled={busy() !== "" || selectedCount() === 0} onClick={download}>
              {busy() === "download" ? "下载中…" : `下载到书库（${selectedCount()} 部分）`}
            </button>
            <a href="#/">去书库看看</a>
          </div>
        </div>
      </Show>
    </div>
  );
};

export default Download;
