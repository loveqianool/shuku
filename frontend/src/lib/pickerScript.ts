// Injected into the fetched page inside the picker iframe (srcdoc).
// Runs in the page: hover-highlight, click-to-pick, selector generation
// (CSS / XPath), list scoping, client-side preview evaluation. Talks to
// the parent via postMessage. Plain JS inside a template literal: no
// backticks, no ${...}, no literal </script> anywhere in the script.
export const PICKER_SCRIPT = `(function(){
  var FORMAT = 'css';
  var armed = null;
  var listCtx = null;
  var hlEls = [];
  function post(msg){ msg.type = 'shuku-picker'; try { parent.postMessage(msg, '*'); } catch(e){} }
  function clearHl(){ for (var i=0;i<hlEls.length;i++){ hlEls[i].classList.remove('shuku-pick-hover','shuku-pick-sel','shuku-pick-item'); } hlEls = []; }
  function mark(el, cls){ if(!el || !el.classList) return; el.classList.add(cls); hlEls.push(el); }
  function qsa(sel, root){ try { return Array.prototype.slice.call((root||document).querySelectorAll(sel)); } catch(e){ return []; } }
  function qsaCount(sel){ return qsa(sel, document).length; }
  function xpathNodes(expr, ctx){
    var out = [];
    try {
      var res = document.evaluate(expr, ctx||document, null, XPathResult.ORDERED_NODE_ITERATOR_TYPE, null);
      var n; while ((n = res.iterateNext())) out.push(n);
    } catch(e){}
    return out;
  }
  function clsOf(el){
    if (!el.className || typeof el.className !== 'string') return [];
    return el.className.trim().split(/\\s+/).filter(function(c){ return c && c.indexOf('shuku-pick') !== 0; });
  }
  function escIdent(id){ return (window.CSS && CSS.escape) ? CSS.escape(id) : id.replace(/([^a-zA-Z0-9_-])/g, '\\\\$1'); }
  function seg(el){
    var s = el.tagName.toLowerCase();
    // 类名必须 CSS.escape：原子化类名（w-1/2、md:flex、bg-[...]）原样
    // 拼进去是非法选择器，qsa 恒空、后端也解析不了。含 @ 的类名直接
    // 丢弃：后端规则解析按第一个 @ 切 @attr，转义后的 \\@ 也会被误切。
    var cls = clsOf(el).filter(function(c){ return c.indexOf('@') < 0; });
    if (cls.length) s += '.' + cls.map(escIdent).join('.');
    return s;
  }
  function cssSelector(el){
    if (el.id && qsaCount('#' + escIdent(el.id)) === 1) return '#' + escIdent(el.id);
    var parts = [];
    var cur = el;
    while (cur && cur.nodeType === 1 && cur !== document.documentElement) {
      var s = seg(cur);
      parts.unshift(s);
      var cand = parts.join(' > ');
      if (qsaCount(cand) === 1) return cand;
      var parent = cur.parentElement;
      if (parent) {
        var same = 0, idx = 0;
        var kids = parent.children;
        for (var i=0;i<kids.length;i++){
          if (kids[i].tagName === cur.tagName) { same++; if (kids[i] === cur) idx = same; }
        }
        if (same > 1) {
          // idx 是同 tag 兄弟里的序号，必须用 nth-of-type；nth-child
          // 数全部兄弟，混排时静默选错元素（且 qsaCount 可能恰为 1，
          // 错的选择器被当唯一命中直接返回）。
          parts[0] = s + ':nth-of-type(' + idx + ')';
          cand = parts.join(' > ');
          if (qsaCount(cand) === 1) return cand;
          parts[0] = s;
        }
      }
      cur = parent;
    }
    return parts.join(' > ');
  }
  function xpathFor(el){
    if (el.id) return "//*[@id='" + el.id + "']";
    var parts = [];
    var cur = el;
    while (cur && cur.nodeType === 1) {
      var idx = 1, sib = cur.previousElementSibling;
      while (sib) { if (sib.tagName === cur.tagName) idx++; sib = sib.previousElementSibling; }
      parts.unshift(cur.tagName.toLowerCase() + '[' + idx + ']');
      cur = cur.parentElement;
    }
    return '/' + parts.join('/');
  }
  function xpathList(el){
    var cls = clsOf(el);
    var tag = el.tagName.toLowerCase();
    if (cls.length) return '//' + tag + "[contains(concat(' ', normalize-space(@class), ' '), ' " + cls[0] + " ')]";
    return '//' + tag;
  }
  function listSelector(el){
    var parent = el.parentElement;
    var s = seg(el);
    if (parent) {
      var cand = cssSelector(parent) + ' > ' + s;
      var n = qsaCount(cand);
      if (n >= 1) return { css: cand, xpath: xpathList(el), count: n };
    }
    return { css: cssSelector(el), xpath: xpathFor(el), count: 1 };
  }
  function relSelector(from, to){
    var parts = [];
    var cur = to;
    while (cur && cur !== from) { parts.unshift(seg(cur)); cur = cur.parentElement; }
    if (!cur) return cssSelector(to);
    // to 就是列表条目本身：返回空串，拼上 @text/@href 即后端支持的
    // 「对条目自身取值」写法。
    return parts.join(' > ');
  }
  function relXpath(from, to){
    var parts = [];
    var cur = to;
    while (cur && cur !== from) {
      var idx = 1, sib = cur.previousElementSibling;
      while (sib) { if (sib.tagName === cur.tagName) idx++; sib = sib.previousElementSibling; }
      parts.unshift(cur.tagName.toLowerCase() + '[' + idx + ']');
      cur = cur.parentElement;
    }
    if (!cur) return xpathFor(to);
    if (!parts.length) return '.';
    return './/' + parts.join('/');
  }
  function suffixOf(field){
    if (field === 'name' || field === 'author' || field === 'chapterName' || field === 'intro') return '@text';
    if (field === 'bookUrl' || field === 'chapterUrl' || field === 'nextTocUrl' || field === 'nextContentUrl') return '@href';
    // 封面取 img 的 src：不加后缀后端按文本提取，img 文本为空，封面恒空。
    if (field === 'coverUrl') return '@src';
    return '';
  }
  // 后缀拼法分格式：CSS 规则是 sel@attr；XPath 后端不剥 @attr 后缀，
  // 必须写成路径步 /@href、/text()（.//a[1]@href 是非法 XPath）。
  function withSuffix(base, suf){
    if (!suf) return base;
    if (FORMAT === 'xpath') return base + (suf === '@text' ? '/text()' : '/' + suf);
    return base + suf;
  }
  function textOf(el){ return (el.textContent || '').trim().replace(/\\s+/g, ' '); }
  function hrefOf(el){
    var a = el.tagName === 'A' ? el : (el.closest ? el.closest('a') : null);
    return a ? (a.getAttribute('href') || '') : '';
  }
  document.addEventListener('mouseover', function(e){
    if (!armed) return;
    var t = e.target;
    if (!t || t === document.documentElement || t === document.body) return;
    clearHl(); mark(t, 'shuku-pick-hover');
  }, true);
  document.addEventListener('click', function(e){
    if (!armed) return;
    e.preventDefault(); e.stopPropagation();
    var t = e.target;
    if (!t || t === document.documentElement || t === document.body) return;
    clearHl();
    var field = armed.field, mode = armed.mode;
    var isList = field === 'bookList' || field === 'chapterList';
    if (isList) {
      var ls = listSelector(t);
      var rule = FORMAT === 'xpath' ? ls.xpath : ls.css;
      listCtx = { css: ls.css, xpath: ls.xpath };
      var items = qsa(ls.css, document);
      for (var i=0;i<items.length;i++) mark(items[i], 'shuku-pick-item');
      post({ kind:'pick', mode:mode, field:field, rule:rule, count:ls.count, value:textOf(t).slice(0,80) });
      return;
    }
    // 列表上下文认被点元素所在的那个条目，不能只认第一个：点第 2 条
    // 的字段时 scope=all[0] 不含它，会生成绝对路径，套到每条上都取
    // 同一个值。
    var scope = null;
    if (listCtx) {
      var all = FORMAT === 'xpath' ? xpathNodes(listCtx.xpath, document) : qsa(listCtx.css, document);
      for (var j=0;j<all.length;j++) { if (all[j].contains(t)) { scope = all[j]; break; } }
    }
    var suf = suffixOf(field);
    var target = t, value;
    if (suf === '@href') {
      var link = t.tagName === 'A' ? t : (t.closest ? t.closest('a') : null);
      target = link || t;
      value = hrefOf(target);
    } else if (field === 'coverUrl') {
      target = t.tagName === 'IMG' ? t : ((t.querySelector ? t.querySelector('img') : null) || t);
      value = target.getAttribute('src') || target.getAttribute('data-src') || '';
      // 懒加载图 src 为空、真地址在 data-src：规则也改取 data-src。
      if (!target.getAttribute('src') && target.getAttribute('data-src')) suf = '@data-src';
    } else if (field === 'content') {
      value = textOf(t).slice(0, 120);
    } else {
      value = textOf(t).slice(0, 80);
    }
    // target 可能在条目外（如包住整个条目的 a）：此时相对路径不成立，
    // 退回绝对选择器。
    var inside = !!(scope && scope.contains(target));
    var base = inside ? relSelector(scope, target) : cssSelector(target);
    if (FORMAT === 'xpath') base = inside ? relXpath(scope, target) : xpathFor(target);
    mark(t, 'shuku-pick-sel');
    post({ kind:'pick', mode:mode, field:field, rule: withSuffix(base, suf), value:value, scoped: inside });
  }, true);
  function evalRule(rule, ctx){
    if (!rule) return [];
    var isXpath = rule.indexOf('@xpath:') === 0 || rule.charAt(0) === '/' || rule.indexOf('./') === 0;
    if (isXpath) {
      var expr = rule.replace(/^@xpath:/, '');
      // 旧版拾取生成的 .//a[1]@href 式后缀不是合法 XPath，预览时
      // 归一成 /@href、/text() 再求值（新生成的已是路径步写法）。
      expr = expr.replace(/([^/])@(text|href|src|data-src)$/, function(m, p1, a){ return p1 + (a === 'text' ? '/text()' : '/@' + a); });
      return xpathNodes(expr, ctx);
    }
    var at = rule.lastIndexOf('@');
    // at===0 是 @text/@href 自引用（对条目本身取值），sel 为空。
    var sel = at >= 0 ? rule.slice(0, at) : rule;
    var attr = at >= 0 ? rule.slice(at + 1) : null;
    var parts = sel.split('&&').map(function(s){ return s.trim(); }).filter(Boolean);
    var cur = [ctx];
    parts.forEach(function(p){
      var next = [];
      cur.forEach(function(c){ next = next.concat(qsa(p, c)); });
      cur = next;
    });
    if (!attr) return cur;
    return cur.map(function(n){
      if (attr === 'text') return { _text: textOf(n) };
      if (attr === 'html') return { _text: n.innerHTML };
      return { _text: (n.getAttribute ? n.getAttribute(attr) : '') || '' };
    });
  }
  function fieldVal(item, rule){
    var vals = evalRule(rule, item);
    if (!vals.length) return '';
    var v = vals[0];
    if (v && v._text !== undefined) return v._text;
    if (v && (v.nodeType === 2 || v.nodeType === 3)) return v.nodeValue || '';
    if (v && v.textContent !== undefined) return textOf(v);
    return '';
  }
  function doPreview(rules, mode){
    try {
      if (mode === 'content') {
        var cvals = evalRule(rules.content || '', document);
        var text = '';
        if (cvals.length) text = cvals[0]._text !== undefined ? cvals[0]._text : textOf(cvals[0]);
        post({ kind:'preview', mode:mode, rows:[{ text: String(text).slice(0, 300) }] });
        return;
      }
      var listKey = mode === 'search' ? 'bookList' : 'chapterList';
      var items = evalRule(rules[listKey] || '', document).slice(0, 3);
      var rows = items.map(function(item){
        var row = {};
        Object.keys(rules).forEach(function(k){
          if (k === listKey) return;
          row[k] = fieldVal(item, rules[k]);
        });
        return row;
      });
      post({ kind:'preview', mode:mode, rows:rows });
    } catch(e){
      post({ kind:'preview', mode:mode, error: String(e) });
    }
  }
  window.addEventListener('message', function(e){
    var d = e.data || {};
    if (d.type !== 'shuku-picker-cmd') return;
    if (d.cmd === 'arm') { armed = d.armed; if (d.format) FORMAT = d.format; }
    if (d.cmd === 'disarm') { armed = null; clearHl(); }
    if (d.cmd === 'clear') { armed = null; listCtx = null; clearHl(); }
    if (d.cmd === 'preview') { doPreview(d.rules || {}, d.mode); }
  });
  var st = document.createElement('style');
  st.textContent = '.shuku-pick-hover{outline:2px solid #f59e0b !important;outline-offset:1px;cursor:pointer} .shuku-pick-sel{outline:2px solid #22c55e !important} .shuku-pick-item{outline:2px dashed #3b82f6 !important}';
  document.head.appendChild(st);
  post({ kind:'ready' });
})();`;
