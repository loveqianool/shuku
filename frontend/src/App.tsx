import { createSignal, onCleanup, onMount, Show, type Component } from "solid-js";
import { readerChrome } from "./lib/readerChrome";
import Bookshelf from "./pages/Bookshelf";
import Recent from "./pages/Recent";
import SearchPage from "./pages/SearchPage";
import SemanticSearch from "./pages/SemanticSearch";
import Reader from "./pages/Reader";
import Sources from "./pages/Sources";
import Duplicates from "./pages/Duplicates";
import Stats from "./pages/Stats";
import SourceTest from "./pages/SourceTest";
import Picker from "./pages/Picker";
import Tasks from "./pages/Tasks";
import Download from "./pages/Download";

export interface Route {
  name: "books" | "recent" | "search" | "semantic" | "read" | "sources" | "test" | "picker" | "tasks" | "duplicates" | "stats" | "download";
  bookId?: string;
  chapterIdx?: number;
  sourceId?: string;
}

function parseHash(): Route {
  const h = location.hash.replace(/^#\/?/, "");
  const parts = h.split("/").filter(Boolean);
  if (parts[0] === "recent") return { name: "recent" };
  if (parts[0] === "search") return { name: "search" };
  if (parts[0] === "semantic") return { name: "semantic" };
  if (parts[0] === "read" && parts[1]) {
    const n = Number(parts[2]);
    return { name: "read", bookId: decodeURIComponent(parts[1]), chapterIdx: parts[2] && Number.isFinite(n) && n >= 0 ? Math.floor(n) : 0 };
  }
  if (parts[0] === "sources" && parts[2] === "test")
    return { name: "test", sourceId: decodeURIComponent(parts[1]) };
  if (parts[0] === "sources" && parts[2] === "pick")
    return { name: "picker", sourceId: decodeURIComponent(parts[1]) };
  if (parts[0] === "picker") return { name: "picker" };
  if (parts[0] === "sources") return { name: "sources" };
  if (parts[0] === "duplicates") return { name: "duplicates" };
  if (parts[0] === "stats") return { name: "stats" };
  if (parts[0] === "tasks") return { name: "tasks" };
  if (parts[0] === "download") return { name: "download" };
  return { name: "books" };
}

const App: Component = () => {
  const [route, setRoute] = createSignal<Route>(parseHash());
  const [dark, setDark] = createSignal(
    (localStorage.getItem("shuku.ui.theme") ?? localStorage.getItem("legado.ui.theme") ?? "dark") === "dark",
  );
  const onHash = () => setRoute(parseHash());
  const [online, setOnline] = createSignal(navigator.onLine);

  // 全部监听收进一个 onMount，对应清理放一起：hash 路由、online/offline
  // 离线横幅、定期 SW 更新检查。
  onMount(() => {
    window.addEventListener("hashchange", onHash);
    // 离线横幅：navigator.onLine 不是响应式的，首次渲染后不断网/联网
    // 横幅都不会变；监听 online/offline 事件驱动 signal。
    const up = () => setOnline(true);
    const down = () => setOnline(false);
    window.addEventListener("online", up);
    window.addEventListener("offline", down);
    // 定期检查 Service Worker 更新（2026-11-12）：阅读器翻页是 hash 跳转，
    // 不触发浏览器的 SW 更新检查，旧 SW 会一直钉住（导致章节一直吃旧版
    // 缓存）。每 30 分钟 + 每次切回前台时手动调 registration.update()，
    // 有新版时 autoUpdate 会自动接管并刷新。
    const checkSW = () => {
      navigator.serviceWorker.getRegistration().then((reg) => reg?.update()).catch(() => {});
    };
    let timer: ReturnType<typeof setInterval> | undefined;
    const onVisible = () => { if (!document.hidden) checkSW(); };
    if ("serviceWorker" in navigator) {
      checkSW();
      timer = setInterval(checkSW, 30 * 60 * 1000);
      document.addEventListener("visibilitychange", onVisible);
    }
    onCleanup(() => {
      window.removeEventListener("hashchange", onHash);
      window.removeEventListener("online", up);
      window.removeEventListener("offline", down);
      if (timer !== undefined) clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisible);
    });
  });

  const applyTheme = (d: boolean) => {
    setDark(d);
    document.documentElement.dataset.theme = d ? "dark" : "light";
    localStorage.setItem("shuku.ui.theme", d ? "dark" : "light");
    localStorage.removeItem("legado.ui.theme");
  };
  document.documentElement.dataset.theme = dark() ? "dark" : "light";

  return (
    <div class="app">
      <Show when={route().name !== "read" || readerChrome()}>
      <nav class="nav" classList={{ "nav-overlay": route().name === "read" }}>
        <a href="#/" class={route().name === "books" ? "brand active" : "brand"}>📚 书库</a>
        <a href="#/recent" class={route().name === "recent" ? "active" : ""}>最近阅读</a>
        <a href="#/search" class={route().name === "search" ? "active" : ""}>检索</a>
        <a href="#/semantic" class={route().name === "semantic" ? "active" : ""}>语义搜索</a>
        <a href="#/sources" class={route().name === "sources" || route().name === "test" ? "active" : ""}>书源</a>
        <a href="#/picker" class={route().name === "picker" ? "active" : ""}>规则拾取</a>
        <a href="#/duplicates" class={route().name === "duplicates" ? "active" : ""}>去重</a>
        <a href="#/stats" class={route().name === "stats" ? "active" : ""}>统计</a>
        <a href="#/download" class={route().name === "download" ? "active" : ""}>下载</a>
        <a href="#/tasks" class={route().name === "tasks" ? "active" : ""}>任务</a>
        <button class="theme-toggle" onClick={() => applyTheme(!dark())}>
          {dark() ? "☀️ 浅色" : "🌙 深色"}
        </button>
      </nav>
      </Show>
      <Show when={!online()}>
        <div class="offline-note">离线状态：仅可查看已缓存的静态资源与最近阅读章节。</div>
      </Show>
      <Show when={route().name === "books"}><Bookshelf /></Show>
      <Show when={route().name === "recent"}><Recent /></Show>
      <Show when={route().name === "search"}><SearchPage /></Show>
      <Show when={route().name === "semantic"}><SemanticSearch /></Show>
      <Show when={route().name === "read" && route().bookId}>
        <Reader bookId={route().bookId!} initialIdx={route().chapterIdx ?? 0} />
      </Show>
      <Show when={route().name === "sources"}><Sources /></Show>
      <Show when={route().name === "test" && route().sourceId}>
        <SourceTest sourceId={route().sourceId!} />
      </Show>
      <Show when={route().name === "picker"}>
        <Picker sourceId={route().sourceId} />
      </Show>
      <Show when={route().name === "tasks"}><Tasks /></Show>
      <Show when={route().name === "download"}><Download /></Show>
      <Show when={route().name === "duplicates"}><Duplicates /></Show>
      <Show when={route().name === "stats"}><Stats /></Show>
    </div>
  );
};

export default App;
