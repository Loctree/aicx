// A page small enough to run the served dashboard script in Node, without a
// browser or a dependency. It parses the real HTML, so markup and script are
// tested together. Layout does not exist here: that needs a real browser.
'use strict';
const VOID = new Set(['meta', 'link', 'input', 'br', 'hr', 'img', 'path', 'circle', 'rect', 'line', 'stop']);
const decode = s => s.replace(/&#10;/g, '\n').replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"').replace(/&amp;/g, '&');

class El {
  constructor(tag, doc) { Object.assign(this, { tagName: tag.toUpperCase(), tag, doc, attrs: {}, kids: [], parent: null, on: {}, style: {}, dataset: {}, scrollTop: 0 }); }
  getAttribute(n) { return n in this.attrs ? this.attrs[n] : null; }
  setAttribute(n, v) { this.attrs[n] = String(v); }
  removeAttribute(n) { delete this.attrs[n]; }
  hasAttribute(n) { return n in this.attrs; }
  get textContent() { return this.kids.map(k => typeof k === 'string' ? k : k.textContent).join(''); }
  set textContent(v) { this.kids = [String(v)]; }
  set innerHTML(v) { this.kids = []; parse(String(v), this); }
  get innerHTML() { return this.textContent; }
  get children() { return this.kids.filter(k => typeof k !== 'string'); }
  get options() { return this.querySelectorAll('option'); }
  get elements() { return Object.fromEntries(this.querySelectorAll('[name]').map(e => [e.attrs.name, e])); }
  get value() {
    if (this.set !== undefined) return this.set;
    if (this.tag === 'textarea') return this.textContent;
    if (this.tag === 'select') return this.options[0] ? this.options[0].value : '';
    return this.attrs.value ?? (this.tag === 'option' ? this.textContent : '');
  }
  set value(v) { this.set = String(v); }
  get classList() {
    const read = () => (this.attrs.class || '').split(/\s+/).filter(Boolean);
    const write = list => { this.attrs.class = list.join(' '); };
    const api = { contains: c => read().includes(c), add: c => write([...new Set([...read(), c])]), remove: c => write(read().filter(x => x !== c)),
      toggle: (c, on = !api.contains(c)) => { api[on ? 'add' : 'remove'](c); return on; } };
    return api;
  }
  append(...kids) { kids.forEach(k => { if (k instanceof El) { k.remove(); k.parent = this; } this.kids.push(k); }); }
  appendChild(k) { this.append(k); return k; }
  prepend(...kids) { this.append(...kids); }
  insertBefore(k) { return this.appendChild(k); }
  replaceChildren(...kids) { this.kids = []; this.append(...kids); }
  remove() { if (this.parent) this.parent.kids = this.parent.kids.filter(k => k !== this); this.parent = null; }
  focus() { this.doc.activeElement = this; }
  setSelectionRange() {}
  scrollIntoView() {}
  addEventListener(t, f) { (this.on[t] ||= []).push(f); }
  dispatch(type, more = {}) {
    const event = { type, target: this, currentTarget: this, preventDefault() {}, stopPropagation() {}, ...more };
    for (let node = this; node; node = node.parent) (node.on[type] || []).forEach(f => f(event));
  }
  click() { if (!this.disabled) this.dispatch('click'); }
  *walk() { for (const k of this.children) { yield k; yield* k.walk(); } }
  querySelectorAll(q) { return [...this.walk()].filter(e => q.split(',').some(one => matches(e, one.trim()))); }
  querySelector(q) { return this.querySelectorAll(q)[0] || null; }
  closest(q) { for (let n = this; n; n = n.parent) if (matches(n, q)) return n; return null; }
  get shown() { for (let n = this; n; n = n.parent) if (n.hidden) return false; return true; }
}
for (const name of ['hidden', 'disabled', 'checked', 'open']) {
  Object.defineProperty(El.prototype, name, { get() { return name in this.attrs; }, set(v) { if (v) this.attrs[name] = ''; else delete this.attrs[name]; } });
}
for (const [prop, name] of [['id', 'id'], ['className', 'class'], ['href', 'href'], ['type', 'type'], ['title', 'title'], ['tabIndex', 'tabindex'], ['name', 'name']]) {
  Object.defineProperty(El.prototype, prop, { get() { return prop === 'tabIndex' ? Number(this.attrs[name] ?? 0) : this.attrs[name] || ''; }, set(v) { this.attrs[name] = String(v); } });
}

function matches(e, selector) {
  const parts = selector.split(/\s+/);
  const simple = (node, s) => (s.match(/[#.]?[\w-]+|\[[^\]]+\]|:[\w-]+|\*/g) || []).every(p =>
    p === '*' ? true : p[0] === '#' ? node.id === p.slice(1) : p[0] === '.' ? node.classList.contains(p.slice(1))
      : p[0] === '[' ? (([n, v]) => v === undefined ? n in node.attrs : node.attrs[n] === v.replace(/["']/g, ''))(p.slice(1, -1).split('='))
        : p === ':checked' ? node.checked : p[0] === ':' ? (() => { throw new Error('selector ' + selector); })() : node.tag === p);
  if (!simple(e, parts.pop())) return false;
  for (let n = e.parent; parts.length && n; n = n.parent) if (simple(n, parts[parts.length - 1])) parts.pop();
  return !parts.length;
}

function parse(html, root) {
  const scripts = []; let at = root;
  const token = /<!--[\s\S]*?-->|<!doctype[^>]*>|<(script|style|title)\b([^>]*)>([\s\S]*?)<\/\1>|<\/([\w-]+)\s*>|<([\w-]+)((?:\s+[^\s=>\/]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?)*)\s*(\/?)>|[^<]+/gi;
  for (let m; (m = token.exec(html));) {
    if (m[1]) { if (m[1].toLowerCase() === 'script' && !/\bsrc=/.test(m[2])) scripts.push(m[3]); }
    else if (m[4]) { let n = at; while (n && n.tag !== m[4].toLowerCase()) n = n.parent; if (n && n.parent) at = n.parent; }
    else if (m[5]) {
      const e = new El(m[5].toLowerCase(), root.doc);
      for (const a of m[6].matchAll(/([^\s=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?/g)) {
        const v = decode(a[2] ?? a[3] ?? a[4] ?? ''); e.attrs[a[1]] = v;
        if (a[1].startsWith('data-')) e.dataset[a[1].slice(5).replace(/-(\w)/g, (_, c) => c.toUpperCase())] = v;
      }
      at.append(e);
      if (!m[7] && !VOID.has(e.tag)) at = e;
    } else if (m[0][0] !== '<') at.kids.push(decode(m[0]));
  }
  return scripts;
}

// Load the page the way a signed-in browser does. `machine.state` is what the
// state endpoint answers; `routes` may answer or change it.
function open(html, machine, hash = '', routes = {}) {
  const doc = new El('#document'); doc.doc = doc;
  const scripts = parse(html, doc);
  const posts = [], asked = [];
  const listeners = {};
  const location = { protocol: 'http:', hostname: '127.0.0.1', host: '127.0.0.1:1', origin: 'http://127.0.0.1:1', pathname: '/', search: '', hash, replace(to) { asked.push('left for ' + to); } };
  const visit = url => { const u = new URL(url, 'http://127.0.0.1:1' + location.pathname + location.search); location.hash = u.hash; location.search = u.search; };
  const history = { replaceState: (_, __, url) => visit(url), pushState: (_, __, url) => visit(url) };
  const reply = (body, status = 200) => new Response(typeof body === 'string' ? body : JSON.stringify(body), { status });
  const fetch = async (url, options = {}) => {
    const path = String(url).split('?')[0]; asked.push(path);
    if (options.method && options.method !== 'GET') posts.push([path, options.body]);
    if (routes[path]) return routes[path](reply, options);
    if (path === '/api/status') return reply({ ok: true, survey_required: machine.state.survey_required, scan_status: 'scanned' });
    if (path === '/api/onboarding/state') return reply(machine.state);
    if (path === '/api/onboarding/phrase-suggestions') return reply({ matched_samples: [], candidate_openers: [] });
    if (path === '/api/phrases') return reply('');
    if (path === '/api/onboarding/source-counts') return reply(machine.state.sources);
    return reply({ ok: true, items: [], results: [], records: [], projects: [] });
  };
  Object.assign(doc, { activeElement: null, getElementById: id => [...doc.walk()].find(e => e.id === id) || null, createElement: tag => new El(tag, doc),
    createTextNode: text => text, createDocumentFragment: () => new El('fragment', doc) });
  doc.body = doc.querySelector('body'); doc.documentElement = doc.querySelector('html');
  const storage = { getItem: () => null, setItem() {}, removeItem() {} };
  const window = { addEventListener: (t, f) => (listeners[t] ||= []).push(f), location, history, matchMedia: () => ({ matches: false, addEventListener() {} }), scrollTo() {} };
  const quick = (f, ms) => setTimeout(f, Math.min(ms || 0, 5));
  const names = { window, document: doc, location, history, navigator: {}, localStorage: storage, sessionStorage: storage, fetch, setTimeout: quick, requestAnimationFrame: f => quick(f), HTMLElement: El };
  const at = id => { const e = doc.getElementById(id); if (!e) throw new Error('no #' + id); return e; };
  const tabs = () => doc.querySelectorAll('[role=tab]');
  scripts.forEach(code => new Function(...Object.keys(names), code)(...Object.values(names)));
  const settle = () => new Promise(r => setTimeout(r, 60));
  return {
    posts, asked, location, at, settle,
    async click(id) { if (!at(id).shown) throw new Error('#' + id + ' is not visible'); at(id).click(); await settle(); },
    async key(key) { doc.activeElement.dispatch('keydown', { key }); await settle(); },
    async type(id, value) { at(id).value = value; at(id).dispatch('input'); at(id).dispatch('change'); await settle(); },
    async go(to) { location.hash = to; (listeners.hashchange || []).forEach(f => f({})); await settle(); },
    step: () => tabs().filter(t => t.getAttribute('aria-selected') === 'true').map(t => t.id.slice(4)).join(),
    panels: () => doc.querySelectorAll('[role=tabpanel]').filter(p => p.shown).map(p => p.getAttribute('aria-labelledby').slice(4)).join(),
    badges: () => tabs().map(t => t.querySelector('span').textContent),
    summary: () => at('ctx-ob-summary').shown,
  };
}
const ready = state => { // everything done, on top of what the live server reported
  const done = structuredClone(state);
  Object.assign(done, { survey_required: false, phrases_configured: true, embedder_configured: true, service_configured: true, ready: true, rebuilding: false });
  done.sources[0].session_files = 3; done.sources[0].detected = true;
  done.index = { catalog_exists: true, catalog_sessions: 3, index_exists: true, indexed_documents: 3 };
  return done;
};
const equal = (got, want, what = '') => {
  try { require('node:assert').deepStrictEqual(got, want); } catch (e) { e.message = what + '\n' + e.message; throw e; }
};
