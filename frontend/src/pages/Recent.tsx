import { createSignal, onCleanup, onMount, For, Show, type Component } from "solid-js";
import { api, type RecentBook } from "../lib/api";

// 最近阅读的一行：左滑移除。Pointer Events 统一触摸/鼠标；
// touch-action: pan-y（样式）让浏览器只接管竖向滚动，横向滑动交给这里。
// 滑过 80px 松手即移除（先滑出动画，再调接口删进度并从列表去掉）；
// 没滑够则回弹。一次横向滑动不会触发点开（suppressClick 挡住随后的 click）。
function RecentRow(props: { book: RecentBook; onRemove: (id: string) => void }) {
  const [offsetX, setOffsetX] = createSignal(0);
  const [sliding, setSliding] = createSignal(false);
  let rowEl: HTMLDivElement | undefined;
  let startX = 0;
  let startY = 0;
  let tracking = false;
  let isSwipe = false;
  let suppressClick = false;

  const onPointerDown = (e: PointerEvent) => {
    if (e.pointerType === "mouse" && e.button !== 0) return;
    tracking = true;
    isSwipe = false;
    suppressClick = false;
    startX = e.clientX;
    startY = e.clientY;
    setSliding(false);
  };
  const onPointerMove = (e: PointerEvent) => {
    if (!tracking) return;
    const dx = e.clientX - startX;
    const dy = e.clientY - startY;
    if (!isSwipe) {
      if (Math.abs(dy) > 12 && Math.abs(dy) > Math.abs(dx)) {
        // 竖向滚动：交给浏览器，停止跟手。
        tracking = false;
        return;
      }
      if (Math.abs(dx) > 12) {
        isSwipe = true;
        suppressClick = true;
        try {
          rowEl?.setPointerCapture(e.pointerId);
        } catch {
          /* 指针已释放 */
        }
      }
    }
    if (isSwipe) {
      // 只允许向左，夹在 [-160, 0]。
      setOffsetX(Math.min(0, Math.max(-160, dx)));
    }
  };
  const finish = (remove: boolean) => {
    tracking = false;
    setSliding(true);
    if (remove) {
      setOffsetX(-(rowEl?.offsetWidth ?? 320));
      window.setTimeout(() => props.onRemove(props.book.id), 200);
    } else {
      setOffsetX(0);
    }
  };
  const onPointerUp = () => {
    if (!tracking) return;
    finish(isSwipe && offsetX() < -80);
  };
  const onPointerCancel = () => {
    if (!tracking) return;
    finish(false);
  };
  const onClick = () => {
    if (suppressClick) {
      suppressClick = false;
      return;
    }
    location.hash = `#/read/${encodeURIComponent(props.book.id)}/${props.book.last_chapter_idx}`;
  };

  return (
    <div class="recent-swipe">
      <div class="recent-swipe-bg">移除</div>
      <div
        ref={rowEl}
        class="recent-row recent-swipe-row"
        classList={{ sliding: sliding() }}
        style={{ transform: `translateX(${offsetX()}px)` }}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerCancel={onPointerCancel}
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

  const loadRecent = async () => {
    try {
      const res = await api.recentBooks();
      setRecent(res.items);
    } catch {
      // 拉不到就显示空。
    } finally {
      setLoaded(true);
    }
  };
  onMount(() => {
    void loadRecent();
    // 刚从阅读器返回时，阅读器的退出保存可能比这次拉取晚到；
    // 0.6 秒后再拉一次兜底。
    const t = setTimeout(() => void loadRecent(), 600);
    onCleanup(() => clearTimeout(t));
  });

  // 左滑移除：先从列表去掉（即时反馈），再调接口删进度；接口失败则加回去。
  const removeRecent = async (id: string) => {
    const prev = recent();
    setRecent(prev.filter((r) => r.id !== id));
    try {
      await api.deleteProgress(id);
    } catch {
      setRecent(prev);
    }
  };

  return (
    <div>
      <div class="card">
        <h3 style={{ margin: "0 0 8px" }}>最近阅读</h3>
        <Show
          when={recent().length > 0}
          fallback={
            <p class="muted">{loaded() ? "还没有阅读记录，去书库打开一本吧。" : "加载中…"}</p>
          }
        >
          <For each={recent()}>{(r) => <RecentRow book={r} onRemove={removeRecent} />}</For>
        </Show>
      </div>
    </div>
  );
};

export default Recent;
