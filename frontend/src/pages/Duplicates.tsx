import { createSignal, onMount, For, Show } from "solid-js";
import { api, type DuplicateGroup } from "../lib/api";
import { errMsg } from "../lib/common";

/** Duplicate books: same title + author. Keep one copy, delete the rest. */
const Duplicates = () => {
  const [groups, setGroups] = createSignal<DuplicateGroup[]>([]);
  const [keep, setKeep] = createSignal<Record<string, string>>({});
  const [error, setError] = createSignal("");
  const [loading, setLoading] = createSignal(false);
  const [loaded, setLoaded] = createSignal(false);
  const [pruning, setPruning] = createSignal(false);

  // 组键：标题+作者拼起来当 key。不能用 `::` 拼接——标题里若有 `::`
  // 会撞键（《A::B》/C 与《A》/B::C 拼出来一样）；JSON 数组序列化无歧义。
  const groupKey = (g: DuplicateGroup) => JSON.stringify([g.title, g.author]);

  const load = async () => {
    setLoading(true);
    try {
      const gs = await api.listDuplicates();
      setGroups(gs);
      setLoaded(true);
      // Default-keep the first book of each group (most chapters, then
      // largest size — the backend already sorts that way). 刷新时用户
      // 已选的保留副本若还在组里就保留选择，不重置。
      const prev = keep();
      setKeep(
        Object.fromEntries(
          gs.map((g) => {
            const k = groupKey(g);
            const kept = prev[k];
            return [k, kept && g.books.some((b) => b.id === kept) ? kept : (g.books[0]?.id ?? "")];
          }),
        ),
      );
    } catch (e) {
      setError(errMsg(e));
    } finally {
      setLoading(false);
    }
  };
  onMount(load);

  const pruneGroup = async (g: DuplicateGroup) => {
    if (pruning()) return;
    const keepId = keep()[groupKey(g)];
    const doomed = g.books.filter((b) => b.id !== keepId);
    if (doomed.length === 0) return;
    if (!confirm(`删除《${g.title}》的其余 ${doomed.length} 个副本？保留的副本不受影响。`)) return;
    setPruning(true);
    setError("");
    let deleted = 0;
    let failure = "";
    try {
      for (const b of doomed) {
        await api.deleteBook(b.id);
        deleted++;
      }
    } catch (e) {
      failure = errMsg(e);
    } finally {
      setPruning(false);
    }
    // 中途失败也要刷新：已删的副本不能还显示在列表里，否则重试会
    // 撞上已删的那个再次失败、后面的永远删不掉。刷新后再报失败，
    // 免得 load 把错误清掉/盖住。
    await load();
    if (failure) {
      setError(`删除中途失败（已删 ${deleted}/${doomed.length} 个）：${failure}。列表已刷新，可重试删剩下的。`);
    }
  };

  return (
    <div>
      <h2>书库去重</h2>
      <p class="muted">按书名 + 作者分组，疑似重复的书列在这里。选一个保留，删掉其余副本（书签和进度跟着副本一起删）。</p>
      <Show when={error()}><p class="error">{error()}</p></Show>
      <Show when={loading()}><p class="muted">加载中…</p></Show>
      <Show when={loaded() && !loading() && groups().length === 0}>
        <p class="muted">没有重复的书。</p>
      </Show>
      <For each={groups()}>
        {(g) => (
          <div class="card">
            <strong>{g.title}</strong> <span class="muted">{g.author || "未知作者"} · {g.books.length} 个副本</span>
            <For each={g.books}>
              {(b) => (
                <label class="row">
                  <input
                    type="radio"
                    name={groupKey(g)}
                    checked={keep()[groupKey(g)] === b.id}
                    onChange={() => setKeep({ ...keep(), [groupKey(g)]: b.id })}
                  />
                  <span>{b.source === "cached" ? "缓存" : "本地"} · {b.chapter_count} 章 · {((b.size ?? 0) / 1024).toFixed(0)} KB</span>
                  <a href={`#/read/${encodeURIComponent(b.id)}`}>打开</a>
                </label>
              )}
            </For>
            <button class="primary" onClick={() => void pruneGroup(g)} disabled={pruning()}>{pruning() ? "删除中…" : "删除其余副本"}</button>
          </div>
        )}
      </For>
    </div>
  );
};

export default Duplicates;
