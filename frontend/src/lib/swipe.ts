import { createSignal, onCleanup } from "solid-js";

// 左滑手势 hook（书库行 / 最近阅读行共用）：Pointer Events 统一触摸/鼠标，
// touch-action: pan-y（样式）让浏览器只接管竖向滚动，横向滑动交给这里。
// 只跟第一个 pointerId：第二根手指落下/移动不干扰正在滑的行。
// 松手停在哪由调用方 onRelease 决定（展开停住 / 回弹 / 滑出后回调移除）。
export type SwipeRelease = {
  /** 松手后停住的 offsetX（带滑动动画）。 */
  rest: number;
  /** 停住后延迟执行的回调（如滑出动画后真正移除行）；给了就视为终局，
   *  之后这行不再响应手势和点击。 */
  after?: () => void;
  afterMs?: number;
};

export function createSwipe(opts: {
  /** offsetX 下限（最左能滑到哪，负数）。 */
  min: number;
  onRelease: (offset: number, el: HTMLElement) => SwipeRelease;
  /** 手势被取消（pointercancel）时停在哪；默认回到按下时的位置。 */
  onCancel?: (startOffset: number) => number;
}) {
  const [offsetX, setOffsetX] = createSignal(0);
  const [sliding, setSliding] = createSignal(false);
  let activeId: number | null = null;
  let startX = 0;
  let startY = 0;
  let startOffset = 0;
  let isSwipe = false;
  let suppressClick = false;
  let finished = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(timer));

  const onPointerDown = (e: PointerEvent) => {
    if (finished || activeId !== null) return;
    if (e.pointerType === "mouse" && e.button !== 0) return;
    activeId = e.pointerId;
    isSwipe = false;
    suppressClick = false;
    startX = e.clientX;
    startY = e.clientY;
    startOffset = offsetX();
    setSliding(false);
  };
  const onPointerMove = (e: PointerEvent) => {
    if (e.pointerId !== activeId) return;
    const dx = e.clientX - startX;
    const dy = e.clientY - startY;
    if (!isSwipe) {
      if (Math.abs(dy) > 12 && Math.abs(dy) > Math.abs(dx)) {
        // 竖向滚动：交给浏览器，停止跟手。
        activeId = null;
        return;
      }
      if (Math.abs(dx) > 12) {
        isSwipe = true;
        suppressClick = true;
        try {
          (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
        } catch {
          /* 指针已释放 */
        }
      }
    }
    if (isSwipe) setOffsetX(Math.min(0, Math.max(opts.min, startOffset + dx)));
  };
  const onPointerUp = (e: PointerEvent) => {
    if (e.pointerId !== activeId) return;
    activeId = null;
    setSliding(true);
    const r = opts.onRelease(offsetX(), e.currentTarget as HTMLElement);
    setOffsetX(r.rest);
    if (r.after) {
      finished = true;
      timer = setTimeout(r.after, r.afterMs ?? 200);
    }
  };
  const onPointerCancel = (e: PointerEvent) => {
    if (e.pointerId !== activeId) return;
    activeId = null;
    // pointercancel 后不会有 click，清掉抑制标记免得误吞下一次真点击。
    suppressClick = false;
    setSliding(true);
    setOffsetX(opts.onCancel ? opts.onCancel(startOffset) : startOffset);
  };

  return {
    offsetX,
    sliding,
    /** 带动画收起（点行 / 点了展开的按钮后）。 */
    close: () => {
      setSliding(true);
      setOffsetX(0);
    },
    /** click 处理开头调用：这次点击是滑动的尾巴（或行已滑出移除）时返回
     *  true，调用方直接 return，不要当成点开。 */
    consumeClick: () => {
      if (finished) return true;
      if (suppressClick) {
        suppressClick = false;
        return true;
      }
      return false;
    },
    handlers: { onPointerDown, onPointerMove, onPointerUp, onPointerCancel },
  };
}
