// API 层：与 docs/API.md 契约一一对应。前端只做展示与调用，
// 不做全文检索、不做爬虫 HTML 解析、不做后端排版。

export interface Page<T> {
  items: T[];
  total: number;
  page: number;
  page_size: number;
}

export interface Book {
  id: string;
  title: string;
  author?: string;
  source?: "local" | "cached";
  status?: string;
  chapter_count?: number;
  size?: number;
  has_update?: boolean;
  last_update_check?: number;
  cover_mime?: string;
  path?: string;
  updated_at?: string;
  tags?: string[];
  [k: string]: unknown;
}

/// 最近阅读里的一本书：书目字段 + 上次打开的位置。
export interface RecentBook extends Book {
  last_read_at: number;
  last_chapter_idx: number;
}

export interface ChapterMeta {
  idx: number;
  title: string;
  char_count?: number;
}

export interface Paragraph {
  text?: string;
  img?: string;
}

export interface Chapter {
  book_id: string;
  chapter_idx: number;
  title: string;
  paragraphs: Paragraph[];
}

export interface SearchHit {
  book_id: string;
  book_title: string;
  author?: string;
  chapter_idx: number;
  chapter_title: string;
  snippet: string;
  score?: number;
  match_count?: number;
}

/// One literal occurrence of the query in a chapter, for the flat
/// in-book match list (tap one to jump to that exact spot).
export interface BookMatch {
  chapter_idx: number;
  chapter_title: string;
  offset: number;
  snippet: string;
}

export type SearchScope = "local" | "cached" | "all";

export interface Source {
  id?: string;
  bookSourceUrl: string;
  bookSourceName: string;
  bookSourceGroup?: string;
  bookSourceType?: number;
  searchUrl?: string;
  exploreUrl?: string;
  bookUrlPattern?: string;
  ruleSearch?: unknown;
  ruleExplore?: unknown;
  ruleBookInfo?: unknown;
  ruleToc?: unknown;
  ruleContent?: unknown;
  jsLib?: string;
  enabled?: boolean;
  weight?: number;
  lastCheckTime?: number;
  health?: string;
  healthError?: string;
  subscriptionUrl?: string;
  customOrder?: number;
  [k: string]: unknown;
}

export type TestKind = "search" | "explore" | "toc" | "content" | "login";

export interface TestLog {
  level: string;
  module: string;
  msg: string;
  ms?: number;
}

export interface TestResult {
  ok: boolean;
  elapsed_ms: number;
  raw_status?: number;
  raw_body_truncated?: string;
  extracted?: unknown;
  js_output?: unknown;
  error?: string;
  logs: TestLog[];
}

export interface PickerFetchResult {
  ok: boolean;
  status: number;
  body: string;
  elapsed_ms: number;
}

export interface TaskItem {
  id: string;
  type?: "scan" | "crawl";
  status?: string;
  path?: string;
  source_id?: string;
  book_url?: string;
  error?: string;
  result?: string;
  created_at?: string;
  updated_at?: string;
  [k: string]: unknown;
}

export interface DuplicateGroup {
  title: string;
  author: string;
  books: Book[];
}

export interface ReadingStats {
  total_books: number;
  reading_books: number;
  finished_books: number;
  total_seconds: number;
  active_days: number;
  finished_by_month: [string, number][];
  recent_finished: [string, string, string, number][];
  top_books_by_time: [string, string, string, number][];
}

export interface ChapterIssue {
  idx: number;
  title: string;
  kind: string;
  detail: string;
}

export interface BookWithIssues {
  id: string;
  title: string;
  author: string;
  issues: number;
}

export interface Suggestion {
  id: string;
  title: string;
  author: string;
}

export interface SemanticStatus {
  available: boolean;
  dims?: number;
  chunk_count?: number;
  book_count?: number;
}

export interface SemanticHit {
  book_id: string;
  book_title: string;
  chapter_idx: number;
  chapter_title: string;
  chunk_idx: number;
  snippet: string;
  score: number;
}

export interface TaskStats {
  scan_pending?: number;
  crawl_pending?: number;
  [k: string]: unknown;
}

export interface Progress {
  chapter_idx: number;
  offset: number;
}

async function req<T>(path: string, init?: RequestInit, timeoutMs = 15000): Promise<T> {
  let res: Response;
  try {
    res = await fetch(path, {
      ...init,
      // 默认 15 秒超时：以前没设 signal，网络挂住时请求永远不回，
      // 前端一直转圈。慢接口（书源测试、picker 抓站、导入等要等后端
      // 去抓外部站点的）由调用处传更长的 timeoutMs，免得后端还没
      // 回、前端先掐断。调用方自带 signal 时不覆盖。
      signal: init?.signal ?? AbortSignal.timeout(timeoutMs),
      // 只在有 body 时发 Content-Type: application/json；以前 GET 也带，
      // 无意义且可能触发不必要的 CORS 预检。
      headers: { ...(init?.body ? { "Content-Type": "application/json" } : {}), ...(init?.headers ?? {}) },
    });
  } catch (e) {
    // 超时/断网给中文信息：以前直接把英文 TimeoutError /
    // "Failed to fetch" 抛到页面上。调用方主动取消（AbortError）
    // 原样抛出，不冒充网络错误。
    if (e instanceof DOMException && e.name === "TimeoutError") {
      throw new Error(`请求超时（${Math.round(timeoutMs / 1000)} 秒），网络或服务器响应太慢，请稍后重试`);
    }
    if (e instanceof TypeError) {
      throw new Error("网络连接失败，请检查网络后重试");
    }
    throw e;
  }
  if (!res.ok) {
    let msg = `HTTP ${res.status}`;
    try {
      const body = await res.json();
      msg = (body as { error?: string }).error ?? (body as { message?: string }).message ?? msg;
    } catch {
      /* 保留状态码 */
    }
    throw new Error(msg);
  }
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

const qs = (o: Record<string, string | number | undefined>) =>
  "?" +
  Object.entries(o)
    .filter(([, v]) => v !== undefined && v !== "")
    .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(String(v))}`)
    .join("&");

export const api = {
  listBooks: (p: { q?: string; author?: string; tag?: string; sort?: string; page?: number; page_size?: number }) =>
    req<Page<Book>>("/api/books" + qs(p)),
  recentBooks: () => req<{ items: RecentBook[] }>("/api/books/recent"),
  getBook: (id: string) => req<Book>(`/api/books/${encodeURIComponent(id)}`),
  listChapters: (id: string, page = 1, page_size = 200) =>
    req<Page<ChapterMeta>>(`/api/books/${encodeURIComponent(id)}/chapters${qs({ page, page_size })}`),
  getChapter: (id: string, idx: number) =>
    req<Chapter>(`/api/books/${encodeURIComponent(id)}/chapters/${idx}`),

  search: (q: string, scope: SearchScope = "all", page = 1, page_size = 20, bookId?: string) =>
    req<Page<SearchHit>>("/api/search" + qs({ q, scope, page, page_size, book_id: bookId }), undefined, 60000),
  listMatches: (bookId: string, q: string, page = 1, page_size = 500) =>
    req<Page<BookMatch>>(`/api/books/${encodeURIComponent(bookId)}/matches${qs({ q, page, page_size })}`, undefined, 60000),
  suggest: (q: string) =>
    req<{ items: Suggestion[] }>("/api/suggest" + qs({ q })),
  semanticStatus: () => req<SemanticStatus>("/api/semantic/status"),
  semanticSearch: (vector: number[], top_k = 10) =>
    req<{ items: SemanticHit[]; total: number }>(
      "/api/semantic/search",
      { method: "POST", body: JSON.stringify({ vector, top_k }) },
      60000,
    ),

  listSources: async (): Promise<Source[]> =>
    (await req<{ items: Source[]; total: number }>("/api/sources")).items,
  getSource: (id: string) => req<Source>(`/api/sources/${encodeURIComponent(id)}`),
  createSource: (s: Source) => req<{ id: string }>("/api/sources", { method: "POST", body: JSON.stringify(s) }),
  updateSource: (id: string, s: Source) =>
    req<{ id: string }>(`/api/sources/${encodeURIComponent(id)}`, { method: "PUT", body: JSON.stringify(s) }),
  deleteSource: (id: string) => req<void>(`/api/sources/${encodeURIComponent(id)}`, { method: "DELETE" }),
  importSources: (sources: Source[]) =>
    req<{ imported?: number }>("/api/sources/import", { method: "POST", body: JSON.stringify({ sources }) }, 120000),
  exportSources: () => req<Source[]>("/api/sources/export", undefined, 60000),
  testSource: (id: string, body: { kind: TestKind; keyword?: string; book_url?: string; chapter_url?: string; force_refresh?: boolean; page?: number; max_pages?: number }) =>
    req<TestResult>(`/api/sources/${encodeURIComponent(id)}/test`, { method: "POST", body: JSON.stringify(body) }, 180000),
  healthCheck: (id: string) =>
    req<TaskItem>(`/api/sources/${encodeURIComponent(id)}/health-check`, { method: "POST" }),
  subscribe: (url: string) =>
    req<TaskItem>("/api/sources/subscribe", { method: "POST", body: JSON.stringify({ url }) }, 120000),
  pickerFetch: (body: { url: string; keyword?: string; headers?: Record<string, string> }) =>
    req<PickerFetchResult>("/api/picker/fetch", { method: "POST", body: JSON.stringify(body) }, 120000),

  getProgress: (id: string) => req<Progress>(`/api/books/${encodeURIComponent(id)}/progress`),
  saveProgress: (id: string, p: Progress) =>
    req<Progress>(`/api/books/${encodeURIComponent(id)}/progress`, { method: "PUT", body: JSON.stringify(p) }),
  deleteProgress: (id: string) =>
    req<{ ok: boolean }>(`/api/books/${encodeURIComponent(id)}/progress`, { method: "DELETE" }),
  listTasks: (type?: "scan" | "crawl", status?: string, page = 1, page_size = 20) =>
    req<Page<TaskItem>>("/api/tasks" + qs({ type, status, page, page_size })),
  taskStats: () => req<TaskStats>("/api/tasks/stats"),
  triggerScan: (path?: string) => req<TaskItem>("/api/tasks/scan", { method: "POST", body: JSON.stringify({ path }) }),
  enqueueCrawl: (source_id: string, book_url: string) =>
    req<TaskItem>("/api/tasks/crawl", { method: "POST", body: JSON.stringify({ source_id, book_url }) }),
  listDuplicates: () => req<DuplicateGroup[]>("/api/books/duplicates"),
  deleteBook: (id: string) =>
    req<{ deleted: boolean }>(`/api/books/${encodeURIComponent(id)}`, { method: "DELETE" }),
  deleteBookFile: (id: string) =>
    req<{ deleted: boolean }>(`/api/books/${encodeURIComponent(id)}?delete_file=true`, {
      method: "DELETE",
    }),
  renameBook: (id: string, name: string) =>
    req<{ ok: boolean; title: string; path: string }>(
      `/api/books/${encodeURIComponent(id)}/rename`,
      { method: "POST", body: JSON.stringify({ name }) },
    ),
  addReadingTime: (id: string, seconds: number) =>
    req<{ ok: boolean }>(`/api/books/${encodeURIComponent(id)}/reading-time`, { method: "POST", body: JSON.stringify({ seconds }) }),
  readingStats: () => req<ReadingStats>("/api/stats"),
  checkChapterIssues: (id: string) =>
    req<{ issues: ChapterIssue[] }>(`/api/books/${encodeURIComponent(id)}/chapter-issues`, undefined, 120000),
  listBooksWithChapterIssues: () =>
    req<{ books: BookWithIssues[] }>("/api/books/chapter-issues", undefined, 180000),
  triggerChapterCheck: () =>
    req<TaskItem>("/api/tasks/chapter-check", { method: "POST" }),
  retryTask: (id: string) => req<void>(`/api/tasks/${encodeURIComponent(id)}/retry`, { method: "POST" }),
  pauseTask: (id: string) => req<void>(`/api/tasks/${encodeURIComponent(id)}/pause`, { method: "POST" }),
  resumeTask: (id: string) => req<void>(`/api/tasks/${encodeURIComponent(id)}/resume`, { method: "POST" }),
  rebuildIndex: (pause_crawl: boolean) =>
    req<{ ok?: boolean }>(`/api/tasks/rebuild-index`, { method: "POST", body: JSON.stringify({ pause_crawl }) }),
  // 解析下载：预览先抓取提取（多链接可能慢，给足超时），确认后入队下载。
  downloadPreview: (urls: string[], selector?: string, regex?: string) =>
    // Pixiv series previews fetch chapters at a throttled pace.
    req<{ groups: DownloadPreviewGroup[]; warnings: string[] }>(
      "/api/download/preview",
      {
        method: "POST",
        body: JSON.stringify({ urls, selector: selector || undefined, regex: regex || undefined }),
      },
      600000,
    ),
  downloadFetchOne: (body: {
    url: string;
    selector?: string;
    regex?: string;
    pixiv?: PixivItemRef | null;
    cool18?: string | null;
    sis001?: string | null;
  }) =>
    req<DownloadPreviewItem>(
      "/api/download/fetch-one",
      { method: "POST", body: JSON.stringify(body) },
      180000,
    ),
  downloadCreate: (job: DownloadJobReq) =>
    req<TaskItem>("/api/download", { method: "POST", body: JSON.stringify(job) }),
  pixivCookieStatus: () =>
    req<{ configured: boolean; interval_min_s: number; interval_max_s: number }>(
      "/api/settings/pixiv",
    ),
  pixivCookieSet: (body: { cookie?: string; interval_min_s?: number; interval_max_s?: number }) =>
    req<{ configured: boolean; interval_min_s: number; interval_max_s: number }>(
      "/api/settings/pixiv",
      { method: "POST", body: JSON.stringify(body) },
    ),
};

export interface PixivItemRef {
  novel_id: string;
  page: number | null;
}

export interface DownloadPreviewItem {
  url: string;
  ok: boolean;
  title: string;
  author: string;
  char_count: number;
  snippet: string;
  paragraphs: string[];
  cached: boolean;
  error: string;
  script: string;
  checked: boolean;
  pixiv: PixivItemRef | null;
  pages: DownloadPreviewPage[];
  page_count: number;
  cool18: string | null;
  sis001: string | null;
}

export interface DownloadPreviewPage {
  label: string;
  char_count: number;
  snippet: string;
  paragraphs: string[];
  script: string;
  checked: boolean;
  pixiv: PixivItemRef | null;
}

export interface DownloadPreviewGroup {
  name: string;
  rows: DownloadPreviewItem[];
}

export interface DownloadJobReq {
  files: {
    filename: string;
    sections: {
      subtitle: string;
      items: {
        url: string;
        title: string;
        pixiv?: PixivItemRef | null;
        cool18?: string | null;
        sis001?: string | null;
      }[];
    }[];
  }[];
  selector?: string;
  regex?: string;
}
