// What the phone page lists, as plain lines, for the sidebar's test to compare with its own
// (src/cli/sidebar/parity.rs). node phone_lists.js <web.html> <data.json>; the lines go out as JSON:
// { "<view>": [lines], "<view>, sleeping hidden": [lines] }.
'use strict';
const fs = require('node:fs');
const vm = require('node:vm');

const page = fs.readFileSync(process.argv[2], 'utf8');
const data = JSON.parse(fs.readFileSync(process.argv[3], 'utf8'));
const script = page.slice(page.lastIndexOf('<script>') + 8, page.indexOf('</script>', page.lastIndexOf('<script>')));

// An element that takes whatever the page does to it. Only what is written into it is kept.
function element() {
  const own = {
    innerHTML: '', value: '', style: {}, dataset: {}, children: [], paused: true, scrollTop: 0, scrollHeight: 0, clientHeight: 0,
    classList: { add() {}, remove() {}, toggle() {}, contains: () => false },
    querySelector: () => element(),
  };
  return new Proxy(own, {
    get: (o, k) => (k in o ? o[k] : () => {}),
    set(o, k, v) {
      if (k === 'textContent') o.innerHTML = String(v).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
      else o[k] = v;
      return true;
    },
  });
}
const byId = {}, never = new Promise(() => {}), store = new Map();
const storage = { getItem: k => (store.has(k) ? store.get(k) : null), setItem: (k, v) => store.set(k, v), removeItem: k => store.delete(k) };
const context = vm.createContext({
  document: {
    hidden: false, body: element(), addEventListener() {}, createElement: element,
    getElementById: id => (byId[id] ||= element()), querySelector: element, querySelectorAll: () => [],
  },
  history: { state: null, replaceState(st) { this.state = st; }, pushState(st) { this.state = st; } },
  location: { pathname: '/', hostname: 'localhost', search: '', href: 'http://localhost/' },
  localStorage: storage, sessionStorage: storage, navigator: {}, console, URL, URLSearchParams,
  addEventListener() {}, matchMedia: () => ({ matches: false }), innerHeight: 800,
  fetch: () => never, setInterval() {}, setTimeout() {}, clearTimeout() {},
});
context.window = context;
const run = js => vm.runInContext(js, context);
run(script);
run(`lastSyncAt = Date.now(); sessionsAt = Date.now(); sessions = ${JSON.stringify(data.sessions)}; frozenList = ${JSON.stringify(data.frozen)};
  projectsData = ${JSON.stringify(data.projects)}; boardById = ${JSON.stringify(data.cards)};`);

// Just enough of a parser for the page's own markup, which is well formed.
function parse(html) {
  const root = { cls: [], kids: [] }, open = [root];
  for (const [, end, tag, attrs, text] of html.matchAll(/<(\/?)([a-z]+)((?:\s[^>]*?)?)>|([^<]+)/g)) {
    const top = open[open.length - 1];
    if (text) top.kids.push(text);
    else if (end) open.pop();
    else {
      const node = { tag, attrs, cls: ((/class="([^"]*)"/.exec(attrs) || [])[1] || '').split(' '), kids: [] };
      top.kids.push(node);
      if (tag !== 'input' && tag !== 'br') open.push(node);
    }
  }
  return root;
}
const textOf = n => (typeof n === 'string' ? n : n.kids.map(textOf).join(''))
  .replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&').replace(/\uFE0E/g, '');
const clean = n => textOf(n).replace(/\s+/g, ' ').trim();
function find(n, cls) {
  if (typeof n === 'string') return null;
  if (n.cls.includes(cls)) return n;
  for (const k of n.kids) { const f = find(k, cls); if (f) return f; }
  return null;
}
const part = (n, cls) => { const f = find(n, cls); return f ? clean(f) : ''; };

// `↳ ↳ • ⇡ title ? | place ↰ who (why)`: how deep, a ping, the mode, the title, the mark, and the second line.
function rowLine(n) {
  const depth = (n.cls.join(' ').match(/tree-(\d)/) || [0, 0])[1];
  const mode = part(n, 'mode-ic');
  const title = part(n, 'name').slice(mode.length).trim();
  const mark = part(n, 'msg-mark') || (find(n, 'draft-mark') ? '❯' : '');
  const why = find(n, 'why') ? `(${part(n, 'why')})` : '';
  const place = tab === 'projects' ? '' : clean(find(n, 'meta').kids[0]);
  return ['↳ '.repeat(depth).trim(), find(n, 'ping-dot') ? '•' : '', mode, title, mark, '|', place, part(n, 'started-by'), why]
    .filter(Boolean).join(' ');
}
let tab;
function linesOf(n, out = []) {
  for (const k of n.kids) {
    if (typeof k === 'string') { if (k.trim()) out.push(k.trim()); continue; }
    const is = c => k.cls.includes(c);
    if (is('section-header')) out.push('# ' + clean(k).replace(' · ', ' ').toUpperCase());
    else if (is('fold-row')) out.push(clean(k).replace(/^\S+ /, '').replace(/(\D)(\d+)$/, '$1 $2').toUpperCase());
    else if (is('asleep-line') || is('loading') || is('proj-empty')) out.push(clean(k));
    else if (is('proj-head')) out.push(`# ${part(k, 'proj-name').toUpperCase()} ${part(k, 'proj-count')}`.trim());
    else if (is('frozen-item')) {
      const depth = (k.cls.join(' ').match(/tree-(\d)/) || [0, 0])[1];
      out.push(['↳ '.repeat(depth).trim(), '~' + /thawFrozen\('(.*?)'\)/.exec(k.attrs)[1], part(k, 'msg-mark') || (part(k, 'frozen-emoji') === '⧗' ? '⧗' : '')].filter(Boolean).join(' '));
    } else if (is('conv-row-wrap')) out.push(rowLine(k));
    else if (is('proj-wt') || is('info-actions') || is('arch-row')) continue; // only the page has these: docs/web.md
    else linesOf(k, out);
  }
  return out;
}

const answer = {};
for (const hide of [false, true]) {
  run(`hideAsleep = ${hide}`);
  for (const [id, name] of Object.entries(data.views)) {
    tab = id;
    run(`listTab = '${tab}'; expandedProjects = new Set(${JSON.stringify(data.expanded)}); openFinished = new Set(${JSON.stringify(data.finished_open)}); renderList()`);
    const quiet = byId.asleepLine.hidden ? [] : [clean(parse(byId.asleepLine.innerHTML)).replace(/Show$/, '')];
    answer[name + (hide ? ', sleeping hidden' : '')] = quiet.concat(linesOf(parse(byId.sessionList.innerHTML)));
  }
}
fs.writeFileSync(1, JSON.stringify(answer));
