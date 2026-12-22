// 整本离线：把一本书的全部章节（及封面/目录）预取进 Service Worker
// 的缓存（workbox `recent-chapters` / `book-images` / `recent-book-meta`），
// 离线时整本可读。缓存是共享的（上限 5000 章、30 天），所以状态以
// Cache Storage 里实际命中的章节数为准，不用本地标记。

const CHAPTER_CACHE = "recent-chapters";
const IMAGE_CACHE = "book-images";
const META_CACHE = "recent-book-meta";

const chapterUrl = (bookId: string, idx: number) => `/api/books/${encodeURIComponent(bookId)}/chapters/${idx}`;

/** 已缓存的章节数（实际查 Cache Storage）。无 SW/无缓存时返回 0。 */
export async function offlineChapterCount(bookId: string, total: number): Promise<number> {
  try {
    const cache = await caches.open(CHAPTER_CACHE);
    const keys = await cache.keys();
    const prefix = `/api/books/${encodeURIComponent(bookId)}/chapters/`;
    let n = 0;
    for (const req of keys) {
      const path = new URL(req.url).pathname;
      if (path.startsWith(prefix)) {
        const idx = Number(path.slice(prefix.length));
        if (Number.isInteger(idx) && idx >= 0 && idx < total) n += 1;
      }
    }
    return n;
  } catch {
    return 0;
  }
}

/** 下载整本：顺序预取全部章节（4 并发），另取书详情/目录/封面。
 * 传入 `options.signal` 可取消：进行中的章节请求会立即中断，
 * worker 循环也会停下来，不再取下一章。 */
export async function downloadBook(
  bookId: string,
  total: number,
  onProgress: (done: number) => void,
  options?: { signal?: AbortSignal },
): Promise<void> {
  const signal = options?.signal;
  // 书详情、目录、封面也进缓存（走各自的 workbox 规则）。
  await Promise.allSettled([
    fetch(`/api/books/${encodeURIComponent(bookId)}`, { signal }),
    fetch(`/api/books/${encodeURIComponent(bookId)}/chapters?page=1&page_size=1`, { signal }),
    fetch(`/api/books/${encodeURIComponent(bookId)}/cover`, { signal }),
  ]);
  if (signal?.aborted) return;
  let done = 0;
  let next = 0;
  const worker = async () => {
    while (next < total) {
      if (signal?.aborted) break;
      const idx = next;
      next += 1;
      try {
        // 用户取消信号 + 单章 15 秒超时，任一触发即中断本次请求；
        // 失败的章节不计入 done（以前 catch 后照样 +1，进度到 100%
        // 其实有章节没下下来）；15 秒超时，免得一章挂住拖死整批。
        const s = signal
          ? AbortSignal.any([signal, AbortSignal.timeout(15000)])
          : AbortSignal.timeout(15000);
        const res = await fetch(chapterUrl(bookId, idx), { signal: s });
        // fetch 只在网络层失败时 reject，404/500 照样 resolve：不查
        // res.ok 会把缺章也计入 done，进度 100% 实际没下全（且 SW
        // 只缓存 200，错误响应根本没进缓存）。读完 body 再计数，
        // 免得响应头到了、正文还没下完就报完成。
        if (res.ok) {
          await res.arrayBuffer();
          done += 1;
        } else {
          // 释放连接，错误响应体不用读。
          await res.body?.cancel().catch(() => {});
        }
      } catch {
        // 取消后直接停，不再取下一章；离线/失败的章节跳过，其余继续；
        // 已缓存数以实际为准。
        if (signal?.aborted) break;
      }
      onProgress(done);
    }
  };
  await Promise.all([worker(), worker(), worker(), worker()]);
}

/** 删除一本的离线缓存（章节 + 封面 + 书详情/目录）。 */
export async function deleteOfflineBook(bookId: string, total: number): Promise<void> {
  try {
    const [chapters, images, meta] = await Promise.all([
      caches.open(CHAPTER_CACHE),
      caches.open(IMAGE_CACHE),
      caches.open(META_CACHE),
    ]);
    const base = `/api/books/${encodeURIComponent(bookId)}`;
    // 章节删除分批并行（每批 100 个）；以前逐章串行 await，几千章的
    // 书就是几千次串行 Cache 操作。
    const urls = Array.from({ length: total }, (_, i) => chapterUrl(bookId, i));
    for (let i = 0; i < urls.length; i += 100) {
      await Promise.all(urls.slice(i, i + 100).map((u) => chapters.delete(u)));
    }
    const imgKeys = await images.keys();
    for (const req of imgKeys) {
      if (new URL(req.url).pathname.startsWith(`${base}/`)) await images.delete(req);
    }
    const metaKeys = await meta.keys();
    for (const req of metaKeys) {
      const path = new URL(req.url).pathname;
      if (path === base || path.startsWith(`${base}/`)) await meta.delete(req);
    }
  } catch {
    /* 无缓存时忽略 */
  }
}
