// 阅读设置：localStorage 持久化（key: shuku.reader.settings）
// 2026-11-11 改名 legado-server -> shuku：旧键 legado.* 仍读一次并迁移。
// 2026-11-13 阅读器改瀑布流：刪 mode（仿真翻页按章分頁，與瀑布流衝突），只留滾動。
export type ReaderTheme = "light" | "dark" | "sepia";
export type ReaderScript = "orig" | "trad" | "simp";

export interface ReaderSettings {
  fontSize: number; // px
  lineHeight: number;
  indent: number; // em 首行缩进
  theme: ReaderTheme;
  script: ReaderScript;
}

const KEY = "shuku.reader.settings";
const LEGACY_KEY = "legado.reader.settings";

export const DEFAULT_SETTINGS: ReaderSettings = {
  fontSize: 18,
  lineHeight: 1.9,
  indent: 2,
  theme: "dark",
  script: "orig",
};

/** 校验任意来源的设置对象：逐字段查类型/范围/枚举，坏字段回落默认值，
 * 未知字段（旧存档的 mode 等）一律丢弃。localStorage 里可能是旧版本、
 * 手改或损坏的脏数据，原样展开进渲染会崩（fontSize 是字符串/对象、
 * theme 不在枚举内等）。数值范围与阅读器设置 UI 一致。 */
function sanitizeSettings(v: unknown): ReaderSettings {
  const o = (v && typeof v === "object" && !Array.isArray(v) ? v : {}) as Record<string, unknown>;
  const num = (x: unknown, fallback: number, min: number, max: number) =>
    typeof x === "number" && Number.isFinite(x) ? Math.min(max, Math.max(min, x)) : fallback;
  return {
    fontSize: num(o.fontSize, DEFAULT_SETTINGS.fontSize, 12, 32),
    lineHeight: num(o.lineHeight, DEFAULT_SETTINGS.lineHeight, 1.2, 3),
    indent: num(o.indent, DEFAULT_SETTINGS.indent, 0, 4),
    theme: o.theme === "light" || o.theme === "dark" || o.theme === "sepia" ? o.theme : DEFAULT_SETTINGS.theme,
    script: o.script === "orig" || o.script === "trad" || o.script === "simp" ? o.script : DEFAULT_SETTINGS.script,
  };
}

export function loadSettings(): ReaderSettings {
  try {
    const raw = localStorage.getItem(KEY) ?? localStorage.getItem(LEGACY_KEY);
    if (!raw) return { ...DEFAULT_SETTINGS };
    const s = sanitizeSettings(JSON.parse(raw));
    if (localStorage.getItem(KEY) === null) {
      try {
        localStorage.setItem(KEY, JSON.stringify(s));
        localStorage.removeItem(LEGACY_KEY);
      } catch {
        /* 忽略 */
      }
    }
    return s;
  } catch {
    return { ...DEFAULT_SETTINGS };
  }
}

export function saveSettings(s: ReaderSettings) {
  try {
    localStorage.setItem(KEY, JSON.stringify(sanitizeSettings(s)));
  } catch {
    /* 存储满/禁用时静默失败 */
  }
}

// 批注高亮：按书+章节存选中的原文片段与备注（localStorage）
export interface Highlight {
  text: string;
  note?: string;
  created_at: number;
}

export function highlightKey(bookId: string, chapterIdx: number) {
  return `shuku.highlights.${bookId}.${chapterIdx}`;
}

function legacyHighlightKey(bookId: string, chapterIdx: number) {
  return `legado.highlights.${bookId}.${chapterIdx}`;
}

/** 校验批注列表形状：非数组回落空表，逐条只留 text 为非空字符串的，
 * note/created_at 类型不对就丢/补 0。脏数据原样返回会在渲染期
 * h.text.slice / indexOf 处崩。 */
function sanitizeHighlights(v: unknown): Highlight[] {
  if (!Array.isArray(v)) return [];
  const out: Highlight[] = [];
  for (const item of v) {
    if (!item || typeof item !== "object") continue;
    const o = item as Record<string, unknown>;
    if (typeof o.text !== "string" || o.text.length === 0) continue;
    out.push({
      text: o.text,
      note: typeof o.note === "string" && o.note ? o.note : undefined,
      created_at: typeof o.created_at === "number" && Number.isFinite(o.created_at) ? o.created_at : 0,
    });
    if (out.length >= 1000) break;
  }
  return out;
}

export function loadHighlights(bookId: string, chapterIdx: number): Highlight[] {
  try {
    const raw = localStorage.getItem(highlightKey(bookId, chapterIdx))
      ?? localStorage.getItem(legacyHighlightKey(bookId, chapterIdx));
    const list = sanitizeHighlights(JSON.parse(raw ?? "[]"));
    if (raw !== null && localStorage.getItem(highlightKey(bookId, chapterIdx)) === null) {
      try {
        localStorage.setItem(highlightKey(bookId, chapterIdx), JSON.stringify(list));
        localStorage.removeItem(legacyHighlightKey(bookId, chapterIdx));
      } catch {
        /* 忽略 */
      }
    }
    return list;
  } catch {
    return [];
  }
}

export function saveHighlights(bookId: string, chapterIdx: number, list: Highlight[]) {
  try {
    localStorage.setItem(highlightKey(bookId, chapterIdx), JSON.stringify(sanitizeHighlights(list)));
  } catch {
    /* 忽略 */
  }
}
