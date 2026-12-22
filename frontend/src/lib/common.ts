import { createSignal } from "solid-js";

// 各页共用的小工具：错误消息、异步序号守卫、分页列表（搜索/任务共用）。

/** unknown 异常 → 可显示的消息。 */
export const errMsg = (e: unknown): string => (e instanceof Error ? e.message : String(e));

/** 异步序号守卫：每次发起请求 next() 拿序号，响应回来 isCurrent(序号)
 *  为假说明已有更新的请求（换源/换筛选/清空），丢弃过期响应；
 *  invalidate() 让所有在途响应失效。 */
export function createSeq() {
  let seq = 0;
  return {
    next: () => ++seq,
    isCurrent: (n: number) => n === seq,
    invalidate: () => {
      seq++;
    },
  };
}

export type PagedResult<T> = { items: T[]; total: number };

/** 分页列表状态机：第 1 页加载 + 加载更多追加，带序号守卫——
 *  重新加载（换筛选/新搜索）会让在途的加载更多失效，慢响应不覆盖新结果；
 *  loaded 区分「还没拉到/拉失败」与「真的是空列表」。 */
export function createPagedList<T>(fetchPage: (page: number) => Promise<PagedResult<T>>) {
  const [items, setItems] = createSignal<T[]>([]);
  const [total, setTotal] = createSignal(0);
  const [page, setPage] = createSignal(1);
  const [loading, setLoading] = createSignal(false);
  const [loadingMore, setLoadingMore] = createSignal(false);
  const [error, setError] = createSignal("");
  const [loaded, setLoaded] = createSignal(false);
  // gen：第 1 页的代次；moreSeq：加载更多的序号。loadFirst 同时让两者
  // 的旧请求失效（gen 递增 + moreSeq 递增）。
  let gen = 0;
  let moreSeq = 0;

  const loadFirst = async (clear = false): Promise<boolean> => {
    const my = ++gen;
    moreSeq++;
    setLoading(true);
    setLoadingMore(false);
    setError("");
    if (clear) {
      setItems([]);
      setTotal(0);
      setPage(1);
    }
    try {
      const res = await fetchPage(1);
      if (my !== gen) return false;
      setItems(res.items);
      setTotal(res.total);
      setPage(1);
      setLoaded(true);
      return true;
    } catch (e) {
      if (my !== gen) return false;
      setError(errMsg(e));
      return false;
    } finally {
      if (my === gen) setLoading(false);
    }
  };

  const loadMore = async () => {
    if (loading() || loadingMore() || items().length >= total()) return;
    const myGen = gen;
    const my = ++moreSeq;
    const next = page() + 1;
    setLoadingMore(true);
    try {
      const res = await fetchPage(next);
      if (my !== moreSeq || myGen !== gen) return;
      setItems([...items(), ...res.items]);
      setTotal(res.total);
      setPage(next);
    } catch (e) {
      if (my === moreSeq && myGen === gen) setError(errMsg(e));
    } finally {
      if (my === moreSeq && myGen === gen) setLoadingMore(false);
    }
  };

  /** 清空并让在途请求失效（换筛选条件时）。 */
  const reset = () => {
    gen++;
    moreSeq++;
    setItems([]);
    setTotal(0);
    setPage(1);
    setLoading(false);
    setLoadingMore(false);
    setError("");
    setLoaded(false);
  };

  return {
    items,
    total,
    page,
    loading,
    loadingMore,
    error,
    setError,
    loaded,
    hasMore: () => items().length > 0 && items().length < total(),
    loadFirst,
    loadMore,
    reset,
  };
}
