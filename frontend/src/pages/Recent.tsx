import { createSignal, onCleanup, onMount, For, Show, type Component } from "solid-js";
import { api, type RecentBook } from "../lib/api";
import { createSwipe } from "../lib/swipe";
import { createSeq, errMsg } from "../lib/common";

// 最近阅读的一行：左滑移除。滑过 80px 松手即移除（先滑出动画，再调
// 接口删进度并从列表去掉）；没滑够则回弹。一次横向滑动不会触发点开
// （consumeClick 挡住随后的 click）。
function RecentRow(props: { book: RecentBook; onRemove: (id: string) => void }) {
  const swipe = createSwipe({
    min: -160,
    onRelease: (offset, el) =>
      offset < -80
        ? { rest: -(el.offsetWidth || 320), after: () => props.onRemove(props.book.id) }
        : { rest: 0 },
    onCancel: () => 0,
  });
  const onClick = () => {
    if (swipe.consumeClick()) return;
    location.hash = `#/read/${encodeURIComponent(props.book.id)}/${props.book.last_chapter_idx}`;
  };

  return (
    <div class="recent-swipe">
      <div class="recent-swipe-bg">移除</div>
      <div
        class="recent-row recent-swipe-row"
        classList={{ sliding: swipe.sliding() }}
        style={{ transform: `translateX(${swipe.offsetX()}px)` }}
        {...swipe.handlers}
        onClick={onClick}
      >
        <strong>{props.book.title}</strong>
        <span class="muted"> {props.book.author ?? ""}</span>
        <span class="muted"> · 第 {props.book.last_chapter_idx + 1} 章</span>
      </div>
    </div>
  );
}

const Recent: Component = () => {
  const [recent, setRecent] = createSignal<RecentBook[]>([]);
  const [loaded, setLoaded] = createSignal(false);
  const [error, setError] = createSignal("");
  // 拉取序号：两次 loadRecent（挂载 + 600ms 兜底）谁后发谁算数，
  // 慢的旧响应不覆盖；左滑移除时 invalidate，让在途拉取失效，
  // 兜底拉取不能把刚移除的行 resurrect 回来。
  const seq = createSeq();
  // 已移除（或正在移除）的 id：兜底拉取即使在移除之后发出、服务端
  // 还没删完，回来也要滤掉这些行。
  const removedIds = new Set<string>();

  const loadRecent = async () => {
    const my = seq.next();
    try {
      const res = await api.recentBooks();
      if (!seq.isCurrent(my)) return;
      const items = res.items.filter((r) => !removedIds.has(r.id));
      // 内容没变就不整表替换：新数组 + 新对象会让 For 整批重挂，
      // 正在左滑的行状态被重置。按 id 序列和关键字段比对。
      const cur = recent();
      const same =
        cur.length === items.length &&
        cur.every(
          (r, i) =>
            r.id === items[i].id &&
            r.title === items[i].title &&
            r.author === items[i].author &&
            r.last_chapter_idx === items[i].last_chapter_idx,
        );
      if (!same) setRecent(items);
      setError("");
    } catch (e) {
      if (!seq.isCurrent(my)) return;
      // 拉取失败和「没有阅读记录」分开显示，别误报空状态。
      setError(`最近阅读加载失败：${errMsg(e)}`);
    } finally {
      if (seq.isCurrent(my)) setLoaded(true);
    }
  };
  onMount(() => {
    void loadRecent();
    // 刚从阅读器返回时，阅读器的退出保存可能比这次拉取晚到；
    // 0.6 秒后再拉一次兜底。
    const t = setTimeout(() => void loadRecent(), 600);
    onCleanup(() => clearTimeout(t));
  });

  // 左滑移除：先从列表去掉（即时反馈），再调接口删进度；接口失败
  // 只把这一行按原位置加回去，不整表回滚（免得带回并发移除的另一行）。
  const removeRecent = async (id: string) => {
    const idx = recent().findIndex((r) => r.id === id);
    const row = idx >= 0 ? recent()[idx] : undefined;
    removedIds.add(id);
    seq.invalidate();
    setRecent(recent().filter((r) => r.id !== id));
    try {
      await api.deleteProgress(id);
    } catch (e) {
      removedIds.delete(id);
      setError(`移除失败：${errMsg(e)}`);
      if (row && !recent().some((r) => r.id === id)) {
        const next = [...recent()];
        next.splice(Math.min(idx, next.length), 0, row);
        setRecent(next);
      }
    }
  };

  return (
    <div>
      <div class="card">
        <h3 style={{ margin: "0 0 8px" }}>最近阅读</h3>
        <Show when={error()}>
          <p class="error">{error()}</p>
        </Show>
        <Show
          when={recent().length > 0}
          fallback={
            <Show when={!error()}>
              <p class="muted">{loaded() ? "还没有阅读记录，去书库打开一本吧。" : "加载中…"}</p>
            </Show>
          }
        >
          <For each={recent()}>{(r) => <RecentRow book={r} onRemove={removeRecent} />}</For>
        </Show>
      </div>
    </div>
  );
};

export default Recent;
