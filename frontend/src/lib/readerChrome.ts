import { createSignal } from "solid-js";

// 阅读器底栏显隐，由点正文切换（Reader 专用）。App 顶栏在阅读路由
// 根本不渲染，不参与这个信号——点正文只出底栏，不显顶栏。
export const [readerChrome, setReaderChrome] = createSignal(false);
