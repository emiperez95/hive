// Runs the phone page's own message box, outbox, fetching and Attention list code against a
// stand-in DOM and dashboard. Started by tests/phone_page.rs with the path of src/serve/web.html.
'use strict';
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const page = fs.readFileSync(process.argv[2], 'utf8');
function section(from, to) {
  const start = page.indexOf(from);
  const end = page.indexOf(to, start);
  assert.ok(start >= 0 && end > start, `web.html has no section from ${from} to ${to}`);
  return page.slice(start, end);
}
const code = section('// --- The open chat ---', '// Back gesture / back button')
  + section('// --- The message box ---', '// --- Polling ---');

const user = text => ({ role: 'user', text });
const claude = text => ({ role: 'assistant', text });
const tick = () => new Promise(r => setImmediate(r));

// The server's side of a chat (serve/wire.rs): what a request that holds `asked` gets for `list`.
const nameOf = value => JSON.stringify(value);
const checkpoint = (list, n) => `${n}:${nameOf(list.slice(0, n))}`;
function chatAnswer(list, asked) {
  const etag = nameOf(list), n = Math.max(0, list.length - 1);
  const headers = { ETag: etag, 'X-Hive-Have': n ? checkpoint(list, n) : '' };
  if (asked['If-None-Match'] === etag) return { status: 304, headers };
  const have = parseInt(asked['X-Hive-Have'], 10) || 0;
  if (!have || asked['X-Hive-Have'] !== checkpoint(list, have)) return { status: 200, headers, body: list };
  return { status: 200, headers: { ...headers, 'X-Hive-From': String(have) }, body: list.slice(have) };
}

// A page on the conversation `hive`, pane %1, whose transcript holds `messages`.
function open(messages = [], { loaded = true } = {}) {
  const element = () => ({
    value: '', style: {}, scrollTop: 0, scrollHeight: 0, clientHeight: 0, selectionStart: 0,
    addEventListener() {},
  });
  const elements = { msgInput: element(), chatArea: element() };
  const world = {
    server: { messages, send: 'ok', hold: false }, clock: 1000, ticks: [],
    calls: [], alerts: [], timers: new Map(), box: elements.msgInput,
  };
  let timerId = 0;
  const answer = ({ status, headers, body }) => ({
    ok: status === 200, status,
    headers: { get: name => (name in headers ? headers[name] : null) },
    json: async () => { if (status === 304) throw new SyntaxError('no body'); return body; },
    text: async () => (status === 304 ? '' : JSON.stringify(body)),
  });
  const context = vm.createContext({
    document: { getElementById: id => elements[id] },
    window: { addEventListener() {} },
    console, JSON, Math, Map, Number, Date: { now: () => world.clock },
    setInterval: f => world.ticks.push(f), clearInterval() {}, String, Array, encodeURIComponent, Promise,
    alert: m => world.alerts.push(m),
    setTimeout: f => { world.timers.set(++timerId, f); return timerId; },
    clearTimeout: id => world.timers.delete(id),
    micCancel() {},
    renderMessages() {},
    fetch(url, options) {
      const asked = (options && options.headers) || {};
      const call = { url, asked, body: options && options.body ? JSON.parse(options.body) : null };
      world.calls.push(call);
      return new Promise((resolve, reject) => {
        call.answer = body => {
          call.got = Array.isArray(body) && url.startsWith('/api/messages')
            ? chatAnswer(body, asked) : { status: 200, headers: {}, body };
          resolve(answer(call.got));
        };
        call.drop = () => reject(new Error('no network'));
        if (world.server.hold) return;
        if (!url.startsWith('/api/send')) return call.answer(world.server.messages.slice());
        if (world.server.send === 'down') return call.drop();
        if (world.server.send === 'ok') return call.answer({ ok: true });
        call.answer({ error: world.server.send });
      });
    },
  });
  vm.runInContext(`
    var msgPollTimer = null, selectedSession = 'hive', selectedWindow = '%1', currentMessages = [], wasAtBottom = true;
    var sessions = [{ name: 'hive', pane: ['hive', '0', '%1'] }, { name: 'other', pane: ['other', '0', '%2'] }];
  ` + code, context);
  world.run = js => vm.runInContext(js, context);
  // Objects made in the page belong to another realm: compare what they print as.
  world.get = js => JSON.parse(world.run(`JSON.stringify(${js})`));
  world.entries = () => world.get('(outbox.get(convKey()) || []).map(e => [e.text, e.state])');
  world.drawn = () => world.get(
    "withOutbox(currentMessages, outbox.get(convKey()) || []).map(m => (m.sent ? '+' : '') + (m.text || m.role))");
  world.load = async list => {
    if (list) world.server.messages = list;
    await world.run('fetchMessages()');
  };
  world.send = async text => { await world.run(`sendQuick(${JSON.stringify(text)})`); await tick(); };
  world.type = async text => { world.box.value = text; await world.run('sendMessage()'); await tick(); };
  world.sends = () => world.calls.filter(c => c.url === '/api/send');
  if (loaded) {
    const { headers } = chatAnswer(messages, {});
    const chat = { messages, etag: headers.ETag, have: headers['X-Hive-Have'] };
    world.run(`shownChat = ${JSON.stringify(chat)}; currentMessages = shownChat.messages; holdChat(convKey(), shownChat)`);
  }
  return world;
}

const waitCode = section('const WAIT_LIMIT_MS', "// Where the open conversation's messages are read.");
const pollCode = waitCode + section('// --- Polled lists ---', '// --- Connection state ---');
const sessionsCode = pollCode
  + section("// Numbered like the chat's fetches", '// Fetch closed/resumable conversations for the Resume tab');
const agesCode = section('function fmtSecs(n)', 'function tickCache()')
  + section('function relativeTime(ts)', '\n}\n') + '\n}\n'
  + section('// Blocked and working rows show how long', "// The info sheet's Cache line");

// The page's `fetchSessions`, each request answered by the test, in the order they were made.
function openSessions() {
  const calls = [];
  const context = vm.createContext({
    Map, Error, JSON, Date,
    fetch: url => new Promise((resolve, reject) => {
      const call = { url, open: true };
      call.reply = (status, text) => {
        call.open = false;
        resolve({ status, ok: status === 200, headers: { get: () => null }, text: async () => text });
      };
      call.fail = () => { call.open = false; reject(new Error('no network')); };
      calls.push(call);
    }),
  });
  vm.runInContext(`
    var lastSessionsJson = '', lastFrozenJson = '', sessions = [], frozenList = [], listTab = 'attention';
    var auxTick = 1, selectedSession = null, lastSyncAt = 0, online = 0, offline = 0, draws = 0, follows = 0, broken = false;
    const markOnline = () => { online++; lastSyncAt = 1; }, markOffline = () => { offline++; };
    const renderList = () => { draws++; if (broken) throw new Error('an old page, a new list'); }, tickAges = () => {}, refreshInfoMode = () => {};
    const checkPendingOpen = () => {}, checkPendingLink = () => {}, followBuild = () => { follows++; }, fetchAux = () => {}, fetchConversations = () => {};
  ` + sessionsCode, context);
  return {
    fetch: () => vm.runInContext('fetchSessions()', context),
    run: js => vm.runInContext(js, context),
    get: js => JSON.parse(vm.runInContext(`JSON.stringify(${js})`, context)),
    waiting: url => calls.filter(c => c.open && c.url === url),
    // Requests go out as frozen, active, frozen, active: number them as active first.
    answer: (i, text) => {
      const [f1, a1, , a2] = calls;
      [a1, f1, a2][i].reply(200, text);
    },
  };
}

// The page's row ages: a row is drawn, then `tickAges` runs over what was drawn.
function openAges() {
  const now = { clock: 0 };
  class Clock extends Date { static now() { return now.clock; } }
  const found = { ago: [], since: [] };
  const context = vm.createContext({
    Date: Clock, Math, Number, isNaN,
    document: { querySelectorAll: q => found[q.slice('[data-'.length, -1)] },
  });
  vm.runInContext('var sessionsAt = 0; const esc = t => String(t);' + agesCode, context);
  return {
    set({ clock, readAt }) {
      now.clock = clock;
      if (readAt) vm.runInContext(`sessionsAt = ${readAt}`, context);
    },
    row(w, silent = false) {
      const html = vm.runInContext(`rowAge(${JSON.stringify(w)}, ${silent})`, context);
      const dataset = Object.fromEntries([...html.matchAll(/data-(\w+)="([^"]*)"/g)].map(m => [m[1], m[2]]));
      return { dataset, textContent: html.replace(/<[^>]*>/g, '') };
    },
    tick(elements) {
      for (const k of ['ago', 'since']) found[k] = elements.filter(e => k in e.dataset);
      vm.runInContext('tickAges()', context);
    },
  };
}

// The notes of the info sheet and the wait for a worktree, over timers and answers that the test sets.
function openWork() {
  const w = { timers: [], replies: [] };
  const box = { value: 'n', dataset: {} }, reply = () => w.replies.shift()();
  const c = vm.createContext({
    Error, setTimeout: f => w.timers.push(f), clearTimeout() {}, infoConv: () => ({ id: 'a' }),
    document: { getElementById: id => (id === 'infoNotes' ? box : null) },
    postJson: async () => reply(), sleep: async () => {}, formMsg() {}, fetch: async () => ({ json: async () => reply() }),
  });
  vm.runInContext('let notesTimer = null;' + section('let jobsAwaited', '// --- New conversation ---')
    + section('function scheduleNotesSave()', 'function renderDoneTodos()'), c);
  return Object.assign(w, { run: js => vm.runInContext(js, c) });
}

// The page's `pollText`, over a clock and an answer that the test sets.
function openPolls() {
  const world = { clock: 1000, asked: [], reply: null };
  const context = vm.createContext({
    Map, Error, Date: { now: () => world.clock },
    fetch: async (url, options) => {
      assert.equal(options.cache, 'no-store');
      world.asked.push(options.headers['If-None-Match']);
      const { status, etag, text } = world.reply;
      return { status, ok: status === 200, headers: { get: () => etag }, text: async () => text };
    },
  });
  vm.runInContext(pollCode, context);
  world.poll = last => vm.runInContext(`pollText('/api/active', ${last}, SESSIONS_FULL_EVERY_MS)`, context);
  return world;
}

const listCode = section('// --- Attention order ---', 'async function fetchProjects()')
  + section('// --- The list tabs ---', 'function esc(s)')
  + section('function projectInfo()', 'function toggleProject(k)')
  + section('function renderList()', '// A frozen Claude window');

// The session list of a page that just loaded, over `stored` (its localStorage). Rows are drawn as
// their titles, headings as `# Name · n`.
function openList(sessions, stored = new Map(), { loaded = true, storage = true } = {}) {
  const element = () => ({
    innerHTML: '', textContent: '', scrollTop: 0, attributes: {},
    setAttribute(name, value) { this.attributes[name] = value; },
    classList: { toggle() {} },
  });
  const elements = Object.fromEntries(['sessionList', 'attentionTab', 'attentionArrow', 'asleepBtn', 'asleepLine', 'silentLine']
    .map(id => [id, element()]));
  const context = vm.createContext({
    document: { getElementById: id => elements[id], querySelectorAll: () => [] },
    localStorage: {
      getItem: k => {
        if (!storage) throw new Error('storage is off');
        return stored.has(k) ? stored.get(k) : null;
      },
      setItem: (k, v) => {
        if (!storage) throw new Error('storage is off');
        stored.set(k, String(v));
      },
    },
    JSON, String,
  });
  vm.runInContext(`
    var listTab = 'attention', lastSyncAt = ${loaded ? 1 : 0}, sessions = ${JSON.stringify(sessions)};
    const extractEmoji = name => ({ emoji: '', rest: name });
    const renderConvRow = (s, w, place, why) => w.title + (why ? ' (' + why + ')' : '') + ';';
    var renderFolds = () => '';
    const fetchConversations = () => {}, fetchProjects = () => {}, renderResumeList = () => {};
    const renderFrozenItem = f => f.key + ';', esc = s => s, waitsFrozen = () => false, modeOf = () => null, isFlat = () => ['attention', 'recent'].includes(listTab);
    var selectedSession = null, selectedWindow = null, frozenList = [], ambient = {}, showArchived = false;
    var projectsData = null, expandedProjects = new Set();
  ` + listCode + (loaded ? 'renderList();' : ''), context);
  const run = js => vm.runInContext(js, context);
  return {
    stored,
    run,
    tap: tab => run(`switchListTab('${tab}')`),
    rows: () => elements.sessionList.innerHTML
      .replace(/<div class="section-header">(.*?)<\/div>/g, '# $1;').split(';').filter(Boolean),
    label: () => elements.attentionTab.attributes['aria-label'],
    arrow: () => elements.attentionArrow.textContent,
    list: elements.sessionList,
    quiet: () => elements.asleepLine.hidden ? null : elements.asleepLine.innerHTML.replace(/<.*?>/g, ' ').trim(),
    pressed: () => elements.asleepBtn.attributes['aria-pressed'],
  };
}

// Ranks run across sessions, so the order inside a tier is not the order of arrival.
const row = (title, attention, attention_rank) => ({ title, attention, attention_rank });
const live = () => [
  { name: 'a', windows: [row('idle new', 2, 6), row('blocked new', 0, 1), row('working', 3, 7)] },
  { name: 'b', windows: [row('blocked old', 0, 0), row('idle old', 2, 4), row('idle mid', 2, 5)] },
  { name: 'c', windows: [row('review new', 1, 3), row('review old', 1, 2)] },
  { name: 'muted', skipped: true, windows: [row('skipped', 0, null)] },
];
const oldestFirst = [
  '# Needs you · 2', 'blocked old', 'blocked new',
  '# Ready for review · 2', 'review old', 'review new',
  '# Idle · 3', 'idle old', 'idle mid', 'idle new',
  '# Working · 1', 'working',
];
const newestFirstRows = [
  '# Needs you · 2', 'blocked new', 'blocked old',
  '# Ready for review · 2', 'review new', 'review old',
  '# Idle · 3', 'idle new', 'idle mid', 'idle old',
  '# Working · 1', 'working',
];

// `nap`: asleep, and the server says that it may be hidden.
const used = (title, recent_rank, recent_day, nap) => ({
  title, recent_rank, recent_day, pane_id: '%' + recent_rank, attention: 2, attention_rank: recent_rank,
  ...(nap ? { asleep: '', hideable: true } : {}),
});
// As one from a dashboard that tells the groups apart.
const grouped = (title, recent_rank, recent_group) => ({ ...used(title, recent_rank, 0), recent_group });
const mixed = () => [
  { name: 'a', windows: [used('fourth', 3, 3), used('first', 0, 0)] },
  { name: 'b', windows: [used('third nap', 2, 1, true), used('second', 1, 0)] },
  { name: 'c', windows: [used('last nap', 4, 3, true)] },
  { name: 'muted', skipped: true, windows: [{ ...used('skipped', null, 0, true) }] },
];

const tests = {
  async 'Recent stands under the headings the server gives, in its order'() {
    const p = openList([
      { name: 'a', windows: [{ ...grouped('works', 0, 0), active_why: [] }, grouped('at noon', 3, 2), grouped('long ago', 6, 4)] },
      { name: 'b', windows: [grouped('just now', 2, 1), { ...grouped('waits', 1, 0), active_why: ['1 child working', 'wakes at 15:40'] }, grouped('last night', 4, 2)] },
      { name: 'c', windows: [grouped('on monday', 5, 3), grouped('from a newer one', 7, 9)] },
    ]);
    p.tap('recent');
    assert.deepEqual(p.rows(), [
      '# Active', 'works', 'waits (1 child working)', '# Last hour', 'just now', '# Last 24 hours', 'at noon',
      'last night', '# Last 7 days', 'on monday', '# Older', 'long ago', 'from a newer one',
    ]);
  },

  async 'Recent follows an older server day by day, with the sleeping ones in it'() {
    const p = openList(mixed());
    p.tap('recent');
    const want = ['# Today', 'first', 'second', '# Yesterday', 'third nap', '# Older', 'fourth', 'last nap'];
    assert.deepEqual(p.rows(), want);
    p.run(`sessions = ${JSON.stringify(mixed().reverse())}; renderList()`);
    assert.deepEqual(p.rows(), want);
    assert.equal(p.quiet(), null);
  },

  async 'the switch hides what sleeps in every list, says how many, and a second tap brings them back'() {
    const p = openList(mixed());
    assert.equal(p.pressed(), false);
    p.run('toggleHideAsleep()');
    assert.equal(p.pressed(), true);
    assert.deepEqual(p.rows(), ['# Idle · 3', 'first', 'second', 'fourth']);
    assert.equal(p.quiet(), '2 asleep Show');
    p.tap('recent');
    assert.deepEqual(p.rows(), ['# Today', 'first', 'second', '# Older', 'fourth']);
    assert.equal(p.quiet(), '2 asleep Show');
    p.tap('active');
    assert.deepEqual(p.rows(), ['# 💻 a', 'fourth', 'first', '# 💻 b', 'second', '<div class="proj-empty">All asleep: c 1</div>']);
    // Closed conversations are another list: nothing is hidden there.
    p.tap('resume');
    assert.equal(p.quiet(), null);
    p.tap('recent');
    p.run('toggleHideAsleep()');
    assert.equal(p.quiet(), null);
    assert.equal(p.rows().length, 8);
  },

  async 'finished children are one line under their manager, which a tap opens and closes'() {
    const child = (title, rank, manager) => ({ ...used(title, rank, 0), session_id: 'id ' + title,
      finished: { manager: 'id ' + manager, project: 'hive' } });
    const list = () => [
      { name: 'hive', windows: [{ ...used('boss', 0, 0), session_id: 'id boss' }, used('beside', 1, 0)] },
      { name: 'wt', windows: [child('done', 2, 'boss')] },
      { name: 'wt2', windows: [child('leaf', 3, 'done')] },
      { name: 'ended', windows: [], finished: { manager: 'id boss', project: 'hive' } },
    ];
    const text = p => p.list.innerHTML.replace(/<div class="section-header">(.*?)<\/div>/g, '# $1;')
      .replace(/<button.*?>(.*?)<\/button>/g, '$1;').split(';').filter(Boolean);
    const p = openList(list());
    assert.deepEqual(text(p), ['# Idle · 2', 'boss', '▸ 3 finished', 'beside']);
    p.tap('recent');
    assert.deepEqual(text(p), ['# Today', 'boss', '▸ 3 finished', 'beside']);
    p.run("toggleFinished('id%20boss')");
    assert.deepEqual(text(p), ['# Today', 'boss', '▾ 2 finished', 'done', '▸ 1 finished', 'ended', 'beside']);
    p.run("toggleFinished('id%20done')");
    assert.deepEqual(text(p).slice(3, 6), ['done', '▾ 1 finished', 'leaf']);
    // In Live each stands under its project.
    p.tap('active');
    assert.deepEqual(text(p), ['# 💻 hive', 'boss', '▾ 2 finished', 'done', '▾ 1 finished', 'leaf', 'ended', 'beside']);
    p.run("toggleFinished('id%20boss')");
    assert.deepEqual(text(p), ['# 💻 hive', 'boss', '▸ 3 finished', 'beside']);
    // The one that is open here keeps its row.
    p.tap('attention');
    p.run("selectedSession = 'wt'; renderList()");
    assert.deepEqual(text(p), ['# Idle · 3', 'boss', '▸ 1 finished', 'beside', 'done', '▾ 1 finished', 'leaf']);
  },

  async 'without a row for their manager they end its project, or the list'() {
    const text = p => p.list.innerHTML.replace(/<button class="asleep-line.*?>(.*?)<\/button>/g, '[$1]');
    const gone = { ...used('done', 2, 0), hideable: true, session_id: 'x', finished: { manager: 'gone', project: 'hv' } };
    const p = openList([{ name: 'hive', windows: [used('a', 0, 0)] }, { name: 'wt', windows: [gone] }],
      new Map([['hive.hideAsleep', '1']]));
    assert.equal(p.quiet(), null, 'not counted as hidden');
    assert.match(text(p), /a;\[▸ 1 finished · hv\]$/);
    p.run("projectsData = [{ key: 'hv', display_name: 'Hive', session_name: 'hive', worktrees: [{ branch: 'b', session_name: 'wt' }] }];");
    p.tap('recent');
    assert.match(text(p), /\[▸ 1 finished · Hive\]$/);
    p.tap('projects');
    assert.doesNotMatch(text(p), /finished/, 'the project is closed');
    p.run("expandedProjects.add('hv'); renderList()");
    assert.match(text(p), /\[▸ 1 finished\]/);
    assert.doesNotMatch(text(p), /done|No conversations/);
    p.run("toggleFinished('p%3Ahv')");
    assert.match(text(p), /\[▾ 1 finished\]done;/);
  },

  async 'one the server does not mark, or that is open here, is never hidden'() {
    const list = mixed();
    delete list[1].windows[0].hideable; // it sleeps, and something is open
    const p = openList(list, new Map([['hive.hideAsleep', '1']]));
    p.run("selectedSession = 'c'; selectedWindow = '%4'");
    p.tap('recent');
    assert.equal(p.rows().length, 8);
    p.run("selectedWindow = '%9'; renderList()");
    assert.equal(p.rows().length, 7);
    // A session opened as a whole has no window named.
    p.run('selectedWindow = null; renderList()');
    assert.equal(p.rows().length, 8);
  },

  async 'a project with all of its conversations asleep keeps its place and says so'() {
    const p = openList(mixed(), new Map([['hive.hideAsleep', '1']]));
    const project = (key, name, archived) => ({ key, display_name: name, session_name: name, archived });
    p.run(`projectsData = ${JSON.stringify([
      project('e', 'empty'), project('c', 'c', true), project('b', 'b'), project('m', 'muted')])};
      expandedProjects.add('c'); expandedProjects.add('e')`);
    p.tap('projects');
    const html = p.list.innerHTML;
    assert.deepEqual([...html.matchAll(/proj-name.*?>(.*?)<.*?\n.*?proj-count">(.*?)</g)].map(m => [m[1], m[2]]),
      [['a', '2'], ['b', '1 · 1 asleep'], ['c', 'archived · 1 asleep'], ['muted', '1 asleep'], ['empty', '']]);
    assert.deepEqual([...html.matchAll(/proj-empty">(.*?)</g)].map(m => m[1]), ['1 asleep', 'No conversations']);
    // Projects lists the skipped ones with the others, so it hides one more.
    assert.equal(p.quiet(), '3 asleep Show');
    // What runs outside of a project is listed like one (`a` above), without what needs a project.
    p.run("expandedProjects.add('a'); renderList()");
    const a = p.list.innerHTML.split('class="proj-head"')[1];
    assert.ok(a.includes('fourth;first;') && !/proj-mute|New conversation/.test(a));
    assert.match(p.list.innerHTML.split('class="proj-head"')[3], /proj-mute[^]*New conversation/);
  },

  async 'with all of them asleep the list says that, and the choice survives a reload'() {
    const stored = new Map(), naps = [{ name: 'c', windows: [used('nap', 0, 0, true)] }];
    openList(naps, stored).run('toggleHideAsleep()');
    assert.equal(stored.get('hive.hideAsleep'), '1');
    const p = openList(naps, stored);
    for (const tab of ['attention', 'recent']) {
      if (tab !== 'attention') p.tap(tab);
      assert.match(p.list.innerHTML, /Nothing awake/);
    }
    assert.match(openList([]).list.innerHTML, /No live conversations/);
    const off = openList(naps, new Map(), { storage: false });
    off.run('toggleHideAsleep()');
    assert.match(off.list.innerHTML, /Nothing awake/);
  },

  async 'a tap on the open Attention tab mirrors each tier, and a second one goes back'() {
    const p = openList(live());
    assert.deepEqual(p.rows(), oldestFirst);
    assert.equal(p.label(), 'Attention, oldest first');
    assert.equal(p.arrow(), 'arrow_upward');
    p.list.scrollTop = 300;
    p.tap('attention');
    assert.deepEqual(p.rows(), newestFirstRows);
    assert.equal(p.label(), 'Attention, newest first');
    assert.equal(p.arrow(), 'arrow_downward');
    assert.equal(p.list.scrollTop, 0);
    p.tap('attention');
    assert.deepEqual(p.rows(), oldestFirst);
    assert.equal(p.arrow(), 'arrow_upward');
  },

  async 'the reversed order holds between renders, and a render leaves the scroll alone'() {
    const p = openList(live());
    p.tap('attention');
    p.list.scrollTop = 120;
    p.run('renderList()');
    p.run('renderList()');
    assert.deepEqual(p.rows(), newestFirstRows);
    assert.equal(p.list.scrollTop, 120);
  },

  async 'a refresh that lists the sessions in another order moves nothing'() {
    const p = openList(live());
    p.tap('attention');
    const refreshed = live().reverse().map(s => ({ ...s, windows: s.windows.reverse() }));
    p.run(`sessions = ${JSON.stringify(refreshed)}; renderList()`);
    assert.deepEqual(p.rows(), newestFirstRows);
    // A newer arrival goes to the top of its tier, the others stay as they were.
    refreshed.push({ name: 'd', windows: [row('idle newest', 2, 8)] });
    p.run(`sessions = ${JSON.stringify(refreshed)}; renderList()`);
    assert.deepEqual(p.rows(), newestFirstRows.flatMap(r =>
      r === '# Idle · 3' ? ['# Idle · 4', 'idle newest'] : [r]));
  },

  async 'the rows of a machine that does not answer get no rank, and Attention leaves them out'() {
    const silent = { name: 'away', windows: [row('gone one', 0, null), row('gone two', 0)] };
    const p = openList([silent, ...live()]);
    assert.deepEqual(p.rows(), oldestFirst);
    const line = down => p.run(`ambient.remotes_down = ${JSON.stringify(down)}; renderSilentLine(); document.getElementById('silentLine')`);
    assert.equal(line(['attic']).textContent, "attic doesn't answer");
    assert.equal(line(['attic', 'mini']).textContent, "attic, mini don't answer");
    assert.equal(line([]).hidden, true);
    assert.equal(line(undefined).hidden, true);
  },

  async 'a tap before the first answer keeps the loading text and still counts'() {
    const p = openList([], new Map(), { loaded: false });
    p.list.innerHTML = 'Loading sessions...';
    p.tap('attention');
    assert.equal(p.list.innerHTML, 'Loading sessions...');
    assert.equal(p.label(), 'Attention, newest first');
    p.run(`lastSyncAt = 1; sessions = ${JSON.stringify(live())}; renderList()`);
    assert.deepEqual(p.rows(), newestFirstRows);
  },

  async 'without storage the tap still flips'() {
    const p = openList(live(), new Map(), { storage: false });
    assert.deepEqual(p.rows(), oldestFirst);
    p.tap('attention');
    assert.deepEqual(p.rows(), newestFirstRows);
    p.tap('attention');
    assert.deepEqual(p.rows(), oldestFirst);
  },

  // The stand-in DOM makes up its elements, so the real markup is read here: the script
  // dereferences both ids as it loads.
  async 'the Attention tab, and no other, carries the order mark'() {
    const tabs = page.match(/<button class="list-tab[^>]*>.*?<\/button>/g);
    const marked = tabs.filter(t => t.includes('tab-order'));
    assert.equal(marked.length, 1);
    assert.match(marked[0], /id="attentionTab"/);
    assert.match(marked[0], /data-tab="attention"/);
    assert.match(marked[0], /aria-label="Attention, oldest first"/);
    assert.match(marked[0], /id="attentionArrow" aria-hidden="true"/);
  },

  async 'coming from another tab only switches to Attention'() {
    const p = openList(live());
    p.tap('projects');
    p.tap('projects');
    p.tap('attention');
    assert.deepEqual(p.rows(), oldestFirst);
    p.tap('attention');
    p.tap('active');
    p.tap('attention');
    assert.deepEqual(p.rows(), newestFirstRows);
  },

  async 'the order survives a reload'() {
    const stored = new Map();
    openList(live(), stored).tap('attention');
    assert.equal(stored.get('hive.attentionNewestFirst'), '1');
    const reloaded = openList(live(), stored);
    assert.deepEqual(reloaded.rows(), newestFirstRows);
    assert.equal(reloaded.label(), 'Attention, newest first');
    reloaded.tap('attention');
    assert.deepEqual(openList(live(), stored).rows(), oldestFirst);
  },

  async 'an older identical message does not count as the new one'() {
    const w = open([user('go'), claude('done')]);
    await w.send('go');
    assert.deepEqual(w.entries(), [['go', 'sent']]);
    await w.load([user('go'), claude('done'), user('  go ')]);
    assert.deepEqual(w.entries(), []);
  },

  async 'one copy in the transcript stands for one message'() {
    const w = open([claude('hi')]);
    await w.send('yes');
    await w.send('yes');
    await w.load([claude('hi'), user('yes')]);
    assert.equal(w.entries().length, 1);
    await w.load([claude('hi'), user('yes'), user('yes')]);
    assert.deepEqual(w.entries(), []);
  },

  async 'a text that answered a prompt does not take the place of a later equal one'() {
    const w = open([claude('allow?')]);
    await w.send('yes');
    for (const fire of w.timers.values()) fire();
    await w.send('yes');
    await w.load([claude('allow?'), user('yes')]);
    assert.deepEqual(w.entries(), [['yes', 'unseen']]);
  },

  async 'a later message stays below the earlier one that landed first'() {
    const w = open([claude('hi')]);
    await w.send('first');
    await w.send('second');
    await w.load([claude('hi'), user('first')]);
    assert.deepEqual(w.drawn(), ['hi', 'first', '+second']);
  },

  async 'a reply that comes before the transcript has the message is drawn after it'() {
    const w = open([claude('hi')]);
    await w.send('a question');
    await w.load([claude('hi'), claude('still working'), { role: 'workflow' }]);
    assert.deepEqual(w.drawn(), ['hi', '+a question', 'still working', 'workflow']);
  },

  async 'another transcript says nothing about what was sent'() {
    const w = open([user('old start'), claude('x')]);
    await w.send('go');
    await w.load([user('new start'), user('go')]);
    assert.deepEqual(w.entries(), [['go', 'sent']]);
    assert.deepEqual(w.drawn(), ['new start', 'go', '+go']);
  },

  async 'sent before the first load: what was there is read before the send'() {
    const w = open([user('go')], { loaded: false });
    await w.send('go');
    assert.deepEqual(w.calls.slice(0, 2).map(c => c.url.split('?')[0]), ['/api/messages', '/api/send']);
    // The first list the page applies already holds the new message.
    await w.load([user('go'), user('go')]);
    assert.deepEqual(w.entries(), []);
  },

  async 'leaving while the first read is pending does not redirect the send'() {
    const w = open([], { loaded: false });
    w.server.hold = true;
    const done = w.run("sendQuick('for hive')");
    w.run("selectedSession = 'other'; selectedWindow = '%2'");
    w.server.hold = false;
    w.calls[0].answer([]);
    await done;
    assert.deepEqual(w.sends()[0].body, { session: 'hive', text: 'for hive', window: '%1' });
  },

  async 'a slash command and a ! line are matched as the transcript keeps them'() {
    const w = open([]);
    await w.send('/review 28');
    await w.send('!ls');
    await w.load([
      user('<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>28</command-args>'),
      user('<bash-input>ls</bash-input>'),
    ]);
    assert.deepEqual(w.entries(), []);
  },

  async 'a failed send keeps the bubble and gives the text back'() {
    const w = open([]);
    w.server.send = 'no pane';
    await w.type('keep me');
    assert.deepEqual(w.entries(), [['keep me', 'failed']]);
    assert.equal(w.box.value, 'keep me');
    assert.deepEqual(w.alerts, []);
  },

  async 'a failed send leaves newer text in the box alone'() {
    const w = open([]);
    w.server.hold = true;
    w.box.value = 'first';
    const done = w.run('sendMessage()');
    w.box.value = 'something new';
    w.calls[0].drop();
    await done;
    assert.equal(w.box.value, 'something new');
    assert.deepEqual(w.entries(), [['first', 'failed']]);
  },

  async 'a send that fails after the conversation was left says so and writes nothing there'() {
    const w = open([]);
    w.server.hold = true;
    w.box.value = 'for hive';
    const done = w.run('sendMessage()');
    w.run("selectedSession = 'other'; selectedWindow = '%2'");
    w.calls[0].drop();
    await done;
    assert.equal(w.box.value, '');
    assert.equal(w.alerts.length, 1);
    assert.match(w.alerts[0], /hive/);
  },

  async 'text given back goes when its conversation is left, other text stays'() {
    const w = open([]);
    w.server.send = 'down';
    await w.type('keep me');
    w.run('takeBackFailedText()');
    assert.equal(w.box.value, '');
    assert.deepEqual(w.entries(), [['keep me', 'failed']]);
    w.box.value = 'a draft';
    w.run('takeBackFailedText()');
    assert.equal(w.box.value, 'a draft');
  },

  async 'retry leaves one bubble, and gives the text back when it fails again'() {
    const w = open([]);
    w.server.send = 'down';
    await w.type('again');
    const id = () => w.get('outbox.get(convKey())[0].id');
    await w.run(`retrySend(${id()})`);
    assert.deepEqual(w.entries(), [['again', 'failed']]);
    assert.equal(w.box.value, 'again');
    w.server.send = 'ok';
    await w.run(`retrySend(${id()})`);
    assert.deepEqual(w.entries(), [['again', 'sent']]);
    assert.equal(w.box.value, '');
  },

  async 'a failed send the transcript shows after all goes, with the text given back'() {
    const w = open([claude('hi')]);
    w.server.send = 'down';
    await w.type('it did arrive');
    await w.load([claude('hi'), user('it did arrive')]);
    assert.deepEqual(w.entries(), []);
    assert.equal(w.box.value, '');
  },

  async 'unseen ones are dropped on entering again, failed and sending ones are not'() {
    const w = open([]);
    await w.send('answered a prompt');
    for (const fire of w.timers.values()) fire();
    w.server.send = 'down';
    await w.send('lost');
    w.server.hold = true;
    w.run("sendQuick('on its way')");
    w.run('outboxDropUnseen(convKey())');
    assert.deepEqual(w.entries(), [['lost', 'failed'], ['on its way', 'sending']]);
  },

  async 'an answer that is late, for another conversation, or not a list changes nothing'() {
    const w = open([claude('old')]);
    w.server.hold = true;
    const first = w.run('fetchMessages()');
    const second = w.run('fetchMessages()');
    w.calls[1].answer([claude('newer')]);
    await second;
    w.calls[0].answer([claude('older')]);
    await first;
    assert.equal(w.get('currentMessages')[0].text, 'newer');

    const third = w.run('fetchMessages()');
    w.run("selectedSession = 'other'");
    w.calls[2].answer([claude('not yours')]);
    await third;
    assert.equal(w.get('currentMessages')[0].text, 'newer');

    const fourth = w.run('fetchMessages()');
    w.calls[3].answer({ error: 'nope' });
    await fourth;
    assert.equal(w.get('currentMessages')[0].text, 'newer');
  },

  async 'a poll that finds nothing new gets no messages and draws nothing'() {
    const w = open([user('go'), claude('done')]);
    w.run('var draws = 0; renderMessages = () => { draws++; }');
    await w.load();
    assert.equal(w.calls[0].got.status, 304);
    assert.equal(w.get('draws'), 0);
    assert.equal(w.get('currentMessages').length, 2);
  },

  async 'a chat that grew gets only what comes after what it holds'() {
    const w = open([user('one'), claude('two'), claude('three')]);
    const grown = [user('one'), claude('two'), claude('three, with its link'), claude('four')];
    await w.load(grown);
    assert.equal(w.calls[0].got.body.length, 2);
    assert.deepEqual(w.get('currentMessages'), grown);
    await w.load(grown.concat({ role: 'workflow' }));
    assert.deepEqual(w.get('currentMessages').map(m => m.text || m.role),
      ['one', 'two', 'three, with its link', 'four', 'workflow']);
    await w.load(grown);
    assert.deepEqual(w.get('currentMessages'), grown);
  },

  async 'a transcript that changed further back, or shrank, is read whole'() {
    const w = open([user('one'), claude('two'), claude('three')]);
    for (const other of [
      [user('one, edited'), claude('two'), claude('three'), claude('four')],
      [user('one, edited')],
      [],
      [user('new start'), claude('hi')],
    ]) {
      await w.load(other);
      assert.deepEqual(w.get('currentMessages'), other);
      assert.equal('X-Hive-From' in w.calls.at(-1).got.headers, false);
    }
  },

  async 'answers that cross are put on the messages they were asked with'() {
    const w = open([user('one'), claude('two')]);
    w.server.hold = true;
    const slow = w.run('fetchMessages()');
    const fast = w.run('fetchMessages()');
    w.calls[0].answer([user('one'), claude('two'), claude('three')]);
    await slow;
    // The page now holds three; this answer goes on after the first one.
    w.calls[1].answer([user('one'), claude('two'), claude('three'), claude('four')]);
    await fast;
    assert.deepEqual(w.get('currentMessages').map(m => m.text), ['one', 'two', 'three', 'four']);
  },

  async 'a chat opened again is drawn from what the page kept'() {
    const w = open([user('one'), claude('two')]);
    w.run("selectedSession = 'other'; selectedWindow = '%2'; currentMessages = []; shownChat = null");
    await w.load([user('elsewhere')]);
    assert.equal(w.calls[0].asked['If-None-Match'], undefined);
    w.run("selectedSession = 'hive'; selectedWindow = '%1'; currentMessages = []; shownChat = null");
    await w.load([user('one'), claude('two')]);
    assert.equal(w.calls[1].got.status, 304);
    assert.deepEqual(w.get('currentMessages').map(m => m.text), ['one', 'two']);
  },

  async 'only a few chats are kept, the ones used last'() {
    const w = open([user('one')]);
    for (const k of ['a', 'b', 'c', 'd']) w.run(`holdChat('${k}', {})`);
    w.run("holdChat('a', {}); holdChat('e', {})");
    assert.deepEqual(w.get('[...heldChats.keys()]'), ['c', 'd', 'a', 'e']);
  },

  async 'a timer does not ask again while an answer is awaited, but not for ever'() {
    for (const [loaded, limit] of [[true, 5000], [false, 15000]]) {
      const w = open([user('one')], { loaded });
      w.server.hold = true;
      w.run('startMessagePolling()');
      const tickAt = clock => { w.clock = clock; w.ticks[0](); return w.calls.length; };
      assert.equal(tickAt(1000), 1);
      assert.equal(tickAt(1000 + limit - 1), 1);
      assert.equal(tickAt(1000 + limit), 2);
      // The first one ends: the second is still awaited.
      w.calls[0].drop();
      await tick();
      assert.equal(tickAt(1000 + limit + 1), 2);
      w.run('forgetWaits()');
      assert.equal(tickAt(1000 + limit + 2), 3);
    }
  },

  async 'a late "nothing changed" does not bring back the chat it was asked with'() {
    const w = open([user('one')]);
    w.server.hold = true;
    const newer = w.run('fetchMessages()');
    const late = w.run('fetchMessages()');
    w.calls[0].answer([user('one'), claude('two')]);
    await newer;
    w.calls[1].answer([user('one')]);
    assert.equal(w.calls[1].got.status, 304);
    await late;
    assert.equal(w.get('currentMessages').length, 2);
  },

  // --- Polled lists ---
  async 'a list is asked for whole at first, when it is forced, and after a while'() {
    const w = openPolls();
    w.reply = { status: 200, etag: 'A', text: '[1]' };
    assert.equal(await w.poll("''"), '[1]');
    assert.equal(w.asked.at(-1), undefined);
    w.reply = { status: 304, etag: 'A', text: '' };
    assert.equal(await w.poll("'[1]'"), '[1]');
    assert.equal(w.asked.at(-1), 'A');
    // '' is how the page asks for a redraw, and a text it never got from here is no match.
    w.reply = { status: 200, etag: 'B', text: '[2]' };
    assert.equal(await w.poll("''"), '[2]');
    assert.equal(w.asked.at(-1), undefined);
    await w.poll("'[1]'");
    assert.equal(w.asked.at(-1), undefined);
    w.clock += 14999;
    await w.poll("'[2]'");
    assert.equal(w.asked.at(-1), 'B');
    w.clock += 15000;
    await w.poll("'[2]'");
    assert.equal(w.asked.at(-1), undefined);
  },

  async 'the session list: a late answer, a failed one and a frozen list that fails change nothing'() {
    const w = openSessions();
    const first = w.fetch(), second = w.fetch();
    w.answer(2, '[{"name":"new"}]');
    await second;
    w.answer(0, '[{"name":"old"}]');
    await first;
    assert.equal(w.get('sessions')[0].name, 'new');
    w.answer(1, '[{"key":"f"}]');
    await tick();
    assert.equal(w.get('frozenList')[0].key, 'f');
    // A request asked earlier that fails says nothing about the connection now.
    const early = w.fetch(), later = w.fetch();
    const [a, b] = w.waiting('/api/active');
    b.reply(200, '[{"name":"newer"}]');
    await later;
    a.fail();
    await early;
    assert.deepEqual(w.get('[online, offline]'), [2, 0]);
    // The frozen poll fails while the sessions answer.
    for (const c of w.waiting('/api/frozen')) c.reply(500, 'broken');
    await tick();
    assert.equal(w.get('frozenList')[0].key, 'f');
    assert.equal(w.get('sessions')[0].name, 'newer');
  },

  async 'a frozen list that does not answer holds nothing back'() {
    const w = openSessions();
    const done = w.fetch();
    w.waiting('/api/active')[0].reply(200, '[{"name":"a"}]');
    await done;
    assert.equal(w.get('sessions')[0].name, 'a');
    assert.equal(w.get('draws'), 1);
  },

  async 'the ages in the list count on between two answers'() {
    const w = openAges();
    // On a machine that doesn't answer a state may be over: then only the last use is known.
    w.set({ clock: 1000000, readAt: 1000000 });
    for (const attention of [0, 3]) {
      const held = { attention, status: 'Working', state_secs: 2400, last_activity: new Date(1000000 - 300000).toISOString() };
      assert.match(w.row(held).textContent, /(waiting|for) 40m/);
      assert.equal(w.row(held, true).textContent, '5m ago');
      assert.ok(!('held' in w.row(held, true).dataset));
    }
    const age = (attention, more) => w.row({ attention, last_activity: '2026-12-01T00:00:00Z', ...more });
    w.set({ clock: Date.parse('2026-12-01T00:10:00Z'), readAt: Date.parse('2026-12-01T00:10:00Z') });
    const blocked = age(0, { status: 'NeedsPermission', state_secs: 0 });
    const working = age(3, { status: 'Working', state_secs: 50 });
    const idle = age(2, { status: 'Waiting', state_secs: 5 });
    const unknown = age(3, { status: 'Working' });
    assert.deepEqual([blocked, working, idle, unknown].map(e => e.textContent),
      ['waiting 0s', 'for 50s', '10m ago', '10m ago']);
    w.set({ clock: Date.parse('2026-12-01T00:11:05Z') });
    w.tick([blocked, working, idle, unknown]);
    assert.deepEqual([blocked, working, idle, unknown].map(e => e.textContent),
      ['waiting 1m', 'for 1m', '11m ago', '11m ago']);
  },

  async 'a failed poll of a list is an error, not an empty list'() {
    const w = openPolls();
    w.reply = { status: 500, etag: null, text: 'no' };
    await assert.rejects(w.poll("''"), /HTTP 500/);
  },

  async 'line breaks become spaces'() {
    const w = open([]);
    await w.type('two\nlines \r\n\n pasted\n');
    assert.equal(w.sends()[0].body.text, 'two lines pasted');
  },

  async 'starting Claude draws nothing and says when it failed'() {
    const w = open([]);
    w.server.send = 'down';
    await w.run('startClaude()');
    assert.deepEqual(w.entries(), []);
    assert.equal(w.alerts.length, 1);
  },
};

// The mode icon of a row, on the page and on the board, and the words that go with it.
const modeCode = section('// The hive mode of a conversation', 'function convTitle(s, w)')
  + section('function renderModeRow(c)', 'function refreshInfoMode()') + 'const esc = s => s;';
const board = fs.readFileSync(process.argv[2].replace(/web\.html$/, 'board.html'), 'utf8');
const boardModes = board.slice(board.indexOf('const MODES = ['), board.indexOf('// The card as the latest poll has it'));
const shown = html => ({
  icon: html.replace(/<[^>]*>/g, ''), dimmed: / untold"/.test(html), says: (/title="Mode: ([^"]*)"/.exec(html) || [])[1],
});
tests['a mode Claude was not told of is dimmed and named, the same on both pages'] = () => {
  const web = vm.createContext({ Date }), card = vm.createContext({});
  vm.runInContext(modeCode, web);
  vm.runInContext(boardModes, card);
  const nothing = { icon: '', dimmed: false, says: undefined };
  for (const [marks, want] of [
    [{}, nothing],
    [{ mode: 'ship' }, { icon: '⇡', dimmed: false, says: 'Ship' }],
    [{ mode: 'ship', mode_untold: 'ship' }, { icon: '⇡', dimmed: true, says: 'Ship · not told yet' }],
    [{ mode_untold: 'ship' }, { icon: '⇡', dimmed: true, says: 'Ship off · not told yet' }],
  ]) {
    const x = JSON.stringify(marks);
    assert.deepEqual(shown(vm.runInContext(`modeMark({ session_id: 'a', marks: ${x} })`, web)), want);
    assert.deepEqual(shown(vm.runInContext(`modeMark(${x})`, card)), want);
    // In words: the info sheet's button, and the board's menu.
    const said = want.says || 'None';
    const row = host => vm.runInContext(`renderModeRow({ id: 'a', s: { host: ${host} }, w: { marks: ${x} } })`, web);
    assert.ok(row('null').includes(`>${want.icon ? want.icon + ' ' : ''}${said} · Change<`), row('null'));
    assert.ok(row("'mini'").includes('>Set on mini<'));
    assert.equal(vm.runInContext(`modeText(${x})`, card), said);
  }
  assert.ok(board.includes('Mode<span class="sub">${modeText(now)} ▸</span>'));
  // Picked on the page, before the server's marks say so: not told either.
  const picked = (mode, marks) => shown(vm.runInContext(
    `modePending.a = { mode: ${JSON.stringify(mode)}, busy: true, until: 0 }; modeMark({ session_id: 'a', marks: ${JSON.stringify(marks)} })`, web));
  assert.deepEqual(picked('discuss', { mode: 'ship' }), { icon: '✎', dimmed: true, says: 'Discuss · not told yet' });
  assert.deepEqual(picked(null, { mode: 'ship' }), { icon: '⇡', dimmed: true, says: 'Ship off · not told yet' });
};

// What a card's move does to its window. `asleep` with a view of it is live, without one closed.
tests['a card that is moved on the board takes its window along'] = async () => {
  const from = board.indexOf('async function moveCard'), to = board.indexOf('async function resumeCard');
  assert.ok(from >= 0 && to > from);
  const did = async (card, stage) => {
    const calls = [];
    const call = name => async () => { calls.push(name); };
    const c = vm.createContext({
      elsewhere: () => false, isBusy: () => false, toast() {}, askReason: call('reason'),
      setStage: async () => true, resumeCard: call('resume'), wakeCard: call('wake'),
      thawCard: call('thaw'), freezeCard: call('freeze'), closeCard: call('close'),
    });
    vm.runInContext(board.slice(from, to), c);
    await vm.runInContext(`moveCard(${JSON.stringify({ stage: 'waiting', ...card })}, '${stage}')`, c);
    return calls.join();
  };
  const placement = { session: 's' };
  const napping = { kind: 'live', placement, asleep: 'x' }, unseen = { kind: 'closed', asleep: 'x' };
  assert.equal(await did(napping, 'now'), 'wake');
  assert.equal(await did(unseen, 'now'), 'wake');
  assert.equal(await did(napping, 'later'), 'freeze');
  assert.equal(await did(unseen, 'later'), '');
  assert.equal(await did(unseen, 'done'), 'close');
  assert.equal(await did({ kind: 'live', placement }, 'now'), '');
  assert.equal(await did({ kind: 'frozen' }, 'now'), 'thaw');
  assert.equal(await did({ kind: 'closed' }, 'now'), 'resume');
};

// Why automatic sleep leaves one alone: a line in the info sheet, and a word on its row.
tests['an unsent draft is named on its row, and the info sheet says why it stays awake'] = () => {
  const c = vm.createContext({ Date, JSON });
  vm.runInContext(section('function relativeTime(ts)', '\n}\n') + '\n}\n' + 'const esc = s => s, renderCacheRow = () => "";'
    + section('// Why automatic sleep leaves it alone', 'function renderConvRow('), c);
  const text = (f, kept) => vm.runInContext(`${f}({ kept_awake: ${JSON.stringify(kept)} })`, c).replace(/<[^>]*>/g, ' ').trim();
  const seen_ms = Date.now() - 12 * 60000;
  assert.equal(text('draftMark', { why: 'unsent draft', seen_ms, draft: true }), 'Unsent draft');
  assert.match(text('infoCacheRows', { why: 'unsent draft', seen_ms }), /^Stays awake\s+unsent draft · seen 12m ago$/);
  // Looked at since, another reason, or an older dashboard.
  for (const kept of [{ why: 'unsent draft', seen_ms }, null, undefined]) assert.equal(text('draftMark', kept), '');
  assert.equal(text('infoCacheRows', undefined), '');
  // Why it is active: all of it in the sheet.
  const waits = why => vm.runInContext(`infoCacheRows({ active_why: ${JSON.stringify(why)} })`, c).replace(/<[^>]*>/g, ' ').trim();
  assert.match(waits(['1 child working', 'wakes at 15:40']), /^Waits\s+1 child working · wakes at 15:40$/);
  for (const none of [[], undefined]) assert.equal(waits(none), '');
  // What a Monitor watches is free text.
  assert.match(page, /\$\{why\.map\(esc\)\.join\(' · '\)\}/);
  assert.match(page, /conv-detail\$\{.*?\}">\$\{esc\(detail\)\}</);
  // On its row it stands where a busy one says what it runs, and only where a list hands it over.
  vm.runInContext('var selectedSession, selectedWindow, listTab; const isFlat = () => false, msgMark = () => "", placeOf = () => ({ emoji: "" }),'
    + ' statusInfo = () => ({}), statusDetail = w => w.detail || "", modeMark = () => "", convTitle = () => "t", rowAge = () => "";'
    + section('function renderConvRow(', 'function foldHead('), c);
  const line = (w, why) => (/conv-detail[^"]*">(.*?)</.exec(vm.runInContext(
    `renderConvRow({ name: 's' }, ${JSON.stringify({ pane_id: '%1', ...w })}, 'place', ${JSON.stringify(why)})`, c)) || [])[1];
  assert.equal(line({}, 'wakes at 15:40'), 'wakes at 15:40');
  assert.equal(line({ detail: 'render clips' }, undefined), 'render clips');
  assert.equal(line({}, undefined), undefined);
  // Both are drawn where the rest of the row and the sheet is.
  assert.match(page, /\$\{draftMark\(w\)\}\$\{rowAge\(w, s\.unreachable\)\}/);
  assert.equal(page.split('infoCacheRows(c.w)').length, 3);
};

// A row as its list draws it, for a page that holds `sessions` and, on the board, `cards`.
function drawRow(w, { tab = 'recent', sessions = [], cards = {} } = {}) {
  const c = vm.createContext({ sessions, boardById: cards, listTab: tab, w, selectedSession: null, selectedWindow: null });
  vm.runInContext('const esc = s => s.replace(/</g, "&lt;"), rowAge = () => "<i>5m ago</i>", statusInfo = () => ({}), statusDetail = () => "",'
    + ' modeMark = () => "", placeOf = () => ({ emoji: "" }), extractEmoji = name => ({ rest: name }), windowLabel = () => "w", relativeTime = () => "now";'
    + section('// What is open between it', '// Blocked and working rows show') + section('const draftMark', '// Why one is active')
    + section('function renderConvRow(', 'function foldHead('), c);
  return vm.runInContext('renderConvRow({ name: "s" }, w, "Hive")', c).split('<div class="meta">')[1].split('</div>')[0];
}

tests['a message mark stands before the draft and the time, and says what it is'] = () => {
  const marked = (mark, more) => drawRow({ pane_id: '%1', marks: { mark, ...more }, kept_awake: { draft: true, seen_ms: 1 } });
  const said = html => [...html.matchAll(/class="msg-mark (\w+)" role="img" title="(.*?)" aria-label="(.*?)">(.)/g)].map(m => m.slice(1));
  for (const [mark, more, label, glyph] of [
    ['owes', {}, 'Owes an answer', '?'], ['unread', {}, 'Unread message', '✉'],
    ['waiting_reply', { waiting: 'reply' }, 'Waits for an answer', '⧗'], ['waiting_reply', { waiting: 'all' }, 'Waits for a report', '⧗'],
  ]) {
    const html = marked(mark, more);
    assert.deepEqual(said(html), [[mark, label, label, glyph]]);
    assert.ok(html.indexOf('msg-mark') < html.indexOf('draft-mark') && html.indexOf('draft-mark') < html.indexOf('5m ago'), html);
  }
  // None, one that only a newer dashboard knows, and an older dashboard.
  for (const w of [{ marks: { mode: 'ship' } }, { marks: { mark: 'shouts' } }, {}]) assert.deepEqual(said(drawRow(w)), []);
  // Every other kind of row: a skipped session, a frozen one.
  for (const use of ['${windows.map(msgMark).join(\'\')}', '${msgMark(w)}', ': msgMark(f)}']) assert.ok(page.includes(use), use);
};

tests['a child says who started it in the flat lists, by a title, and opens nothing for it'] = () => {
  const child = { pane_id: '%2', marks: { reports_to: 'b055b055-1111' } };
  const sessions = [{ name: 'hive', windows: [{ session_id: 'b055b055-1111', title: 'The <boss>' }] }];
  const by = (w, o) => drawRow(w, o).split('</span>').slice(0, 2).join(' · ').replace(/<.*?>/g, '').trim();
  assert.equal(by(child, { sessions }), 'Hive · ↰ The &lt;boss>');
  assert.equal(by(child, { sessions, tab: 'attention' }), 'Hive · ↰ The &lt;boss>');
  // In no list: as the board knows it, else by its id.
  assert.equal(by(child, { cards: { 'b055b055-1111': { title: 'Boss, closed' } } }), 'Hive · ↰ Boss, closed');
  assert.equal(by(child), 'Hive · ↰ b055b055');
  for (const [w, tab] of [[child, 'active'], [child, 'projects'], [{ marks: {} }, 'recent']]) assert.ok(!drawRow(w, { tab, sessions }).includes('↰'));
  const html = drawRow(child, { sessions });
  assert.ok(!html.includes('onclick') && html.includes('aria-label="started by"'));
};

tests['an open fold of finished children is open after a reload, until its children are gone'] = () => {
  const list = manager => [{ name: 'hive', windows: [{ ...used('boss', 0, 0), session_id: 'boss' }] },
    { name: 'wt', windows: [{ ...used('done', 1, 0), session_id: 'kid', finished: { manager, project: 'hive' } }] }];
  const stored = new Map();
  openList(list('boss'), stored).run("toggleFinished('boss'); toggleFinished('p%3Ahive')");
  assert.match(openList(list('boss'), stored).list.innerHTML, /▾ 1 finished.*done;/);
  // Another manager's now. That of a project stays.
  openList(list('other'), stored).run("toggleFinished('other')");
  assert.deepEqual(JSON.parse(stored.get('hive.finishedOpen')), ['p:hive', 'other']);
  for (const bad of ['{', '7']) assert.match(openList(list('boss'), new Map([['hive.finishedOpen', bad]])).list.innerHTML, /▸ 1 finished/);
  const off = openList(list('boss'), new Map(), { storage: false });
  off.run("toggleFinished('boss')");
  assert.match(off.list.innerHTML, /▾ 1 finished/);
};

tests['a row in Live opens, is skipped by a swipe and carries the todos of its session once'] = () => {
  const c = vm.createContext({ sessions: [], boardById: {}, listTab: 'active', frozenList: [], projectsData: [], selectedSession: null, selectedWindow: null,
    hideAsleep: false, finishedBy: new Map(), openFinished: new Set() });
  vm.runInContext('const esc = s => String(s).replace(/</g, "&lt;"), rowAge = () => "", statusInfo = () => ({}), statusDetail = () => "", modeMark = () => "", modeOf = w => w.marks && w.marks.mode,'
    + ' isFinished = () => false, awake = s => s.windows, msgMark = () => "", draftMark = () => "", waitsFrozen = () => false, isFlat = () => false, windowLabel = () => "w";'
    + section('function extractEmoji', '// A session that is set aside') + section('const todoBadge', 'function renderList()') + section('function convTitle(', '// Blocked and working rows show')
    + section('function renderConvRow(', 'function foldHead(') + section('// --- Where a conversation lives ---', "// A silent machine's rows are not")
    + section('const startedOf', 'function renderLiveList()'), c);
  const rows = s => vm.runInContext(`entriesOf(${JSON.stringify(s)}).map(e => entryRow(e, 0, true))`, c);
  const [one, two] = rows({ name: '🐝 hive', todo_count: 3, windows: [{ pane_id: '%1' }, { pane_id: '%2' }] });
  assert.match(one, /class="conv-row-wrap session-item-wrapper" data-session-name="🐝 hive"/);
  assert.match(one, /swipe-action skip-action">Skip</);
  assert.match(one, /onclick="selectWindow\('.*?','%251'\)"/);
  assert.match(one, /checklist<\/span>3</);
  assert.ok(two.includes('%252') && !two.includes('checklist'));
  const [bare] = rows({ name: '🧰 3d prints', todo_count: 1 });
  assert.match(bare, /onclick="selectSession\('.*?'\)"/);
  assert.match(bare, /class="name">3d prints</);
  assert.match(bare, /checklist/);
  // What stands before the bracket is anything, and no markup.
  const [odd] = rows({ name: '<img src=x> [gone] try', windows: [{ pane_id: '%1' }] });
  assert.ok(odd.includes('&lt;img') && !odd.includes('<img'));
  // An emoji of several parts is one, and a digit is none.
  const parts = name => vm.runInContext(`Object.values(extractEmoji(${JSON.stringify(name)}))`, c).join('|');
  assert.deepEqual(['👩‍💻 me', '🇦🇷 ar', '3d prints', 'plain', '🗃️ Old'].map(parts), ['👩‍💻|me', '🇦🇷|ar', '|3d prints', '|plain', '🗃️|Old']);
};

tests['a frozen child stands once in Live, and every worktree of an open project says whether it runs'] = () => {
  const p = openList([{ name: 'hive', windows: [{ ...used('boss', 0, 0), session_id: 'boss' }] }, { name: 'x [hive] full', windows: [used('full', 1, 0)] },
    { name: 'x [hive] bare', windows: [] }], new Map([['hive.folds', '{"frozen":true}']]));
  p.run('frozenList = [{ key: "kid", session_name: "x [hive] kid", marks: { reports_to: "boss" } }, { key: "idea", session_name: "hive" }];'
    + 'renderFolds = set => "fold " + set.map(f => f.key) + ";";');
  p.tap('active');
  assert.deepEqual(p.rows().filter(r => /kid|idea/.test(r)), ['kid', 'fold idea']);
  p.run(`projectsData = [{ key: 'hive', display_name: 'hive', session_name: 'hive', worktrees: [
    { branch: 'bare', session_name: 'x [hive] bare' }, { branch: 'none', session_name: 'x [hive] none' }] }]; expandedProjects.add('hive')`);
  p.tap('projects');
  assert.deepEqual([...p.list.innerHTML.matchAll(/account_tree<\/span>(.*?)<span.*?>(.*?)</g)].map(m => m.slice(1)),
    [['full', 'running'], ['bare', 'running'], ['kid', 'not running'], ['none', 'not running']]);
};

tests['what the lists decorate themselves with is drawn when it comes'] = async () => {
  const c = vm.createContext({ JSON, draws: 0, listTab: 'recent', lastSyncAt: 1, lastProjectsJson: '', projectsData: null, ambient: {}, silent: 0, auxTick: 2, boardById: {}, lastBoardJson: 'b' });
  vm.runInContext('const renderList = () => { draws++; }, renderMuteBtn = () => {}, renderSilentLine = () => { silent = ambient.remotes_down.length; }, waitingForList = () => false;'
    + 'let answer = "[1]"; const pollText = async url => url === "/api/board" ? "b" : answer, fetch = async () => ({ json: async () => ({ remotes_down: ["attic"] }) });'
    + section('async function fetchProjects() {', '// Every project, and what runs') + section('async function fetchAmbient()', '// After starting a conversation, open it'), c);
  const draws = async js => { await vm.runInContext(js, c); return vm.runInContext('draws', c); };
  assert.equal(await draws('fetchProjects()'), 1);
  assert.equal(await draws('fetchProjects()'), 1);
  assert.equal(await draws('answer = "[2]"; listTab = "resume"; fetchProjects()'), 1);
  assert.equal(await draws('answer = "[3]"; listTab = "recent"; lastSyncAt = 0; fetchProjects()'), 1);
  // Known once, they are asked for again from time to time.
  const again = async tick => { await vm.runInContext(`lastSyncAt = 1; lastProjectsJson = ""; auxTick = ${tick}; fetchAux()`, c); await tick_(); };
  const tick_ = () => new Promise(r => setImmediate(r));
  const before = await draws('0');
  await again(4);
  assert.equal(await draws('0'), before);
  await again(31);
  assert.equal(await draws('0'), before + 1);
  assert.equal(vm.runInContext('silent', c), 1);
};

// An open page and the dashboard's newer one. `mine` and `theirs` are their ids; `tab` is what the
// browser tab keeps over a reload, and `world.page` what hive gives for a page.
const followCode = section('// --- The page follows the build ---', '// --- Jump to bottom button ---');
const [OLD, NEW, NEWER] = ['0123456789abcdef', 'fedcba9876543210', '00000000ffffffff'];
function openFollower({ mine = OLD, theirs = NEW, tab = new Map(), storage = true } = {}) {
  const world = { clock: 100000, reloads: 0, asked: 0, page: theirs, listeners: {}, confirms: [], yes: true, entered: [] };
  const element = () => ({ hidden: true, scrollTop: 0, clientHeight: 500, children: [], offsetHeight: 100, on: {},
    addEventListener(what, f) { this.on[what] = f; }, getBoundingClientRect: () => ({ top: 0 }),
    classList: { contains() { return world.sheet === true; } } });
  const elements = {}, lines = [element(), element()];
  const need = () => { if (!storage) throw new Error('storage is off'); };
  const c = vm.createContext({
    JSON, Math, Map, Set, Error, Date: { now: () => world.clock },
    document: {
      hidden: false, activeElement: null,
      addEventListener: (what, f) => { world.listeners[what] = f; },
      getElementById: id => (elements[id] ||= element()), querySelectorAll: () => lines,
    },
    window: { matchMedia: () => ({ matches: false }) },
    sessionStorage: {
      getItem: k => { need(); return tab.has(k) ? tab.get(k) : null; },
      setItem: (k, v) => { need(); tab.set(k, v); }, removeItem: k => { need(); tab.delete(k); },
    },
    history: { state: { view: 'list' }, replaceState(st) { this.state = st; } },
    location: { reload: () => { world.reloads++; } },
    confirm: m => { world.confirms.push(m); return world.yes; },
    sleep: async ms => { world.clock += ms; if (world.tick) world.tick(); },
    fetch: async url => {
      world.asked++;
      assert.equal(url, '/');
      if (world.during) world.during();
      if (world.page === 'down') throw new Error('no network');
      return { ok: world.page !== 'broken', text: async () => `const PAGE_ID = '${world.page}';` };
    },
    enterConversation: (...to) => { world.entered.push(to); vm.runInContext(`selectedSession = ${JSON.stringify(to[0])}`, c); },
  });
  vm.runInContext(`var serverPage = '${theirs}', msgBox = { value: '', focus() {} }, outbox = new Map(), micState = 'idle', voiceSpeaking = false,
    ttsGenerating = false, ttsActiveBtn = null, notesTimer = null, pendingOpen = null, pendingLink = null, jobsAwaited = 0,
    listTab = 'attention', selectedSession = null, selectedWindow = null, sessions = [], lastSyncAt = 0, showArchived = false,
    expandedProjects = new Set(), atEnd = true;
    const OVERLAY_IDS = ['infoModal'], navState = () => history.state, navBase = st => st.view === 'overlay' ? st.base : st;
    const fitBox = () => {}, paintTabs = () => {}, chatAtBottom = () => atEnd, setBox = t => { msgBox.value = t; };
    const startAtLink = async () => { lastSyncAt = 1; };` + followCode.replace('__HIVE_PAGE__', mine), c);
  const run = js => vm.runInContext(js, c);
  return Object.assign(world, { run, tab, elements, document: c.document, history: c.history,
    poll: () => run('followBuild()'), line: () => !lines[0].hidden && !lines[1].hidden,
    touch: () => world.listeners.pointerdown() });
}

tests['an open page loads the new one once, and never twice for the same'] = async () => {
  const w = openFollower();
  await w.poll();
  assert.deepEqual([w.reloads, w.line()], [1, false]);
  // The new page is there: nothing more to do.
  const next = openFollower({ mine: NEW, tab: w.tab });
  await next.poll();
  assert.deepEqual([next.reloads, next.asked, next.line()], [0, 0, false]);
  // The old one came again, from some cache: the line says so, and a tap still works.
  const again = openFollower({ tab: w.tab });
  await again.poll();
  await again.poll();
  assert.deepEqual([again.reloads, again.asked, again.line()], [0, 0, true]);
  await again.run('reloadNow()');
  assert.equal(again.reloads, 1);
  // Another build after that is another page. Two servers that take turns end it all the same.
  const third = openFollower({ tab: w.tab, theirs: NEWER });
  await third.poll();
  assert.equal(third.reloads, 1);
  for (const [mine, theirs] of [[NEWER, NEW], [NEW, NEWER]]) {
    const turn = openFollower({ tab: w.tab, mine, theirs });
    await turn.poll();
    assert.deepEqual([turn.reloads, turn.line()], [0, true]);
  }
};

tests['the same page, or no id on one of the sides, reloads nothing and says nothing'] = async () => {
  for (const ids of [{ theirs: OLD }, { theirs: '' }, { mine: '__HIVE_PAGE__' }]) {
    const w = openFollower(ids);
    await w.poll();
    assert.deepEqual([w.reloads, w.asked, w.line()], [0, 0, false], JSON.stringify(ids));
  }
};

tests['nothing that a reload would lose is lost: the line waits with it'] = async () => {
  const sheet = w => { w.sheet = !w.sheet; };
  for (const [what, on, off] of [
    ['text in the box', "msgBox.value = 'half a thought'", "msgBox.value = ''"],
    ['a message on its way', "outbox.set('a', [{ state: 'sending' }])", 'outbox.clear()'],
    ['one not in the chat yet', "outbox.set('a', [{ state: 'sent' }])", "outbox.set('a', [{ state: 'unseen' }])"],
    ['one that failed', "outbox.set('a', [{ state: 'failed' }])", "outbox.set('a', [])"],
    ['the microphone', "micState = 'listening'", "micState = 'idle'"],
    ["the phone's voice", 'voiceSpeaking = true', 'voiceSpeaking = false'],
    ["the server's voice", "ttsActiveBtn = 'ttsBtn'", 'ttsActiveBtn = null'],
    ['a sheet', sheet, sheet],
    ['a sheet, by the history', "history.state = { view: 'overlay', base: { view: 'list' }, open: [] }", "history.state = { view: 'list' }"],
    ['notes not saved yet', 'notesTimer = 7', 'notesTimer = null'],
    ['a conversation being started', 'pendingOpen = {}', 'pendingOpen = null'],
    ['one being reopened', 'pendingLink = {}', 'pendingLink = null'],
    ['a worktree being made', 'jobsAwaited = 1', 'jobsAwaited = 0'],
  ]) {
    const w = openFollower(), set = x => (typeof x === 'string' ? w.run(x) : x(w));
    set(on);
    await w.poll();
    assert.deepEqual([w.reloads, w.asked, w.line()], [0, 0, true], what);
    set(off);
    await w.poll();
    assert.deepEqual([w.reloads, w.line()], [1, false], `${what}, over`);
  }
};

tests['notes not saved yet and a worktree being made are known for as long as they last'] = async () => {
  const w = openWork();
  for (const reply of [() => ({}), () => ({ error: 'full' }), () => { throw new Error('no network'); }]) {
    w.replies.push(reply);
    w.run('scheduleNotesSave()');
    assert.ok(w.run('notesTimer'));
    await w.timers.at(-1)();
    assert.equal(w.run('notesTimer'), null);
  }
  // An older save that ends late says nothing of a newer one.
  w.run('scheduleNotesSave(); scheduleNotesSave()');
  w.replies.push(() => ({}));
  await w.timers.at(-2)();
  assert.equal(w.run('notesTimer'), w.timers.length);
  for (const [reply, want] of [[() => ({ state: 'ok', session: 's' }), 's'], [() => ({ state: 'error' }), 'Failed'], [() => { throw new Error('down'); }, 'down']]) {
    w.replies.push(reply);
    const wait = w.run('waitJob(1)').catch(e => e.message);
    assert.equal(w.run('jobsAwaited'), 1);
    assert.equal(await wait, want);
    assert.equal(w.run('jobsAwaited'), 0);
  }
};

tests['every list that was read asks for the newer page, also when it cannot be drawn'] = async () => {
  const w = openSessions(), follows = () => w.get('follows');
  const poll = async f => { const p = w.fetch(); f(w.waiting('/api/active')[0]); await p; };
  await poll(c => c.reply(200, '[]'));
  await poll(c => c.reply(200, '[]'));
  assert.equal(follows(), 2);
  await poll(c => c.fail());
  assert.equal(follows(), 2);
  w.run('broken = true');
  await poll(c => c.reply(200, '[{"name":"a"}]'));
  assert.equal(follows(), 3);
  // And the page starts with what the one before it left.
  assert.match(page, /\/\/ Start polling\nfetchAux\(\);\nstartPage\(\);/);
};

tests['not under a finger, not in the background, and at once on coming back'] = async () => {
  const w = openFollower();
  w.touch();
  await w.poll();
  assert.deepEqual([w.reloads, w.line()], [0, false]);
  w.clock += 10000;
  w.document.hidden = true;
  await w.poll();
  assert.equal(w.reloads, 0);
  w.document.hidden = false;
  await w.poll();
  assert.equal(w.reloads, 1);
  // What `visibilitychange` does before it asks for the list.
  assert.match(page, /touchedAt = 0;\s*fetchSessions\(\);/);
};

tests['a page that cannot be read stays, and what happens while it is read counts'] = async () => {
  const w = openFollower();
  w.page = 'down';
  await w.poll();
  await w.poll();
  assert.deepEqual([w.reloads, w.asked], [0, 1], 'not at every poll');
  w.clock += 10000;
  w.page = NEW;
  w.during = () => w.run("msgBox.value = 'typed meanwhile'");
  await w.poll();
  assert.equal(w.reloads, 0);
  w.run("msgBox.value = ''");
  w.during = () => w.touch();
  await w.poll();
  assert.equal(w.reloads, 0);
  w.clock += 10000;
  w.during = () => { w.document.hidden = true; };
  await w.poll();
  assert.equal(w.reloads, 0);
  w.document.hidden = false;
  w.during = null;
  w.page = 'broken';
  await w.poll();
  await w.poll();
  assert.deepEqual([w.reloads, w.asked], [0, 5], 'an error is no page, and not tried again at once');
  w.clock += 10000;
  w.page = NEW;
  await Promise.all([w.poll(), w.poll()]);
  assert.deepEqual([w.reloads, w.asked], [1, 6]);
  // It names one page and gives another: read once, and left at that.
  const odd = openFollower();
  odd.page = NEWER;
  await odd.poll();
  await odd.poll();
  assert.deepEqual([odd.reloads, odd.asked, odd.line()], [0, 1, true]);
};

tests['without storage only a tap reloads, since nothing would end a circle'] = async () => {
  const w = openFollower({ storage: false });
  await w.poll();
  assert.deepEqual([w.reloads, w.line()], [0, true]);
  await w.run('reloadNow()');
  assert.deepEqual([w.reloads, w.confirms.length], [1, 0]);
  // Text in the box can't be kept then: that is asked.
  w.run("msgBox.value = 'half a thought'");
  w.yes = false;
  await w.run('reloadNow()');
  assert.equal(w.reloads, 1);
  assert.match(w.confirms[0], /text in the message box/);
};

tests['a tap with a message under way asks first, and keeps what stands in the box'] = async () => {
  const w = openFollower();
  w.run("msgBox.value = 'half a thought'; outbox.set('a', [{ state: 'failed' }])");
  w.yes = false;
  await w.run('reloadNow()');
  assert.deepEqual([w.reloads, w.confirms.length], [0, 1]);
  assert.ok(!w.tab.has('hive.viewToShow'), 'nothing is left for a later load');
  // Begun while the page was read: the tap didn't know of it.
  w.yes = true;
  w.during = () => w.touch();
  await w.run('reloadNow()');
  assert.equal(w.reloads, 0);
  w.during = null;
  await w.run('reloadNow()');
  assert.equal(w.reloads, 1);
  const next = openFollower({ mine: NEW, tab: w.tab });
  await next.run('startPage()');
  assert.equal(next.run('msgBox.value'), 'half a thought');
};

tests['the next page shows the same tab, conversation and place, once'] = async () => {
  const w = openFollower();
  const list = w.run("document.getElementById('sessionList')");
  list.scrollTop = 300;
  list.on.scroll({ target: list });
  // Behind a conversation it has no size, and says 0.
  list.on.scroll({ target: { clientHeight: 0, scrollTop: 0 } });
  w.run("sessions = [{ name: 'hive', windows: [{ pane_id: '%2', session_id: 'c1' }] }]; selectedWindow = '%2';"
    + "listTab = 'recent'; selectedSession = 'hive'; atEnd = false; expandedProjects.add('hive'); showArchived = true;"
    + "history.state = { view: 'detail', session: 'hive', window: '%2' }");
  // The third message is cut by the upper edge, 40 of its 100 above it.
  const rows = at => [0, 1, 2, 3].map(i => ({ offsetHeight: 100, getBoundingClientRect: () => ({ top: i * 100 - at() }) }));
  w.run("document.getElementById('chatArea')").children = rows(() => 240);
  await w.poll();
  assert.equal(w.reloads, 1);
  const show = async (tab, before = '') => {
    const n = openFollower({ mine: NEW, tab });
    const chat = n.run("document.getElementById('chatArea')");
    chat.children = rows(() => chat.scrollTop);
    n.run("sessions = [{ name: 'hive', windows: [{ pane_id: '%2', session_id: 'c1' }] }];" + before);
    await n.run('startPage()');
    return { n, chat, state: n.run("JSON.stringify([listTab, [...expandedProjects], showArchived, document.getElementById('sessionList').scrollTop])") };
  };
  const kept = new Map(w.tab);
  const { n, chat, state } = await show(w.tab);
  assert.equal(state, '["recent",["hive"],true,300]');
  assert.deepEqual(n.entered, [['hive', '%2']]);
  assert.equal(JSON.stringify(n.history.state), '{"view":"detail","session":"hive","window":"%2"}');
  assert.equal(chat.scrollTop, 240);
  // Taken: the next load, which a person asked for, starts as ever.
  assert.deepEqual((await show(w.tab)).n.entered, []);
  // A hive that has just started lists nothing at first. The conversation may be in another pane by then.
  const later = openFollower({ mine: NEW, tab: new Map(kept) });
  let polls = 0;
  later.tick = () => { if (++polls === 40) later.run("sessions = [{ name: 'moved', windows: [{ pane_id: '%9', session_id: 'c1' }] }]"); };
  await later.run('startPage()');
  assert.deepEqual(later.entered, [['moved', '%9']]);
  // Another conversation in that pane is not the one that was open.
  assert.deepEqual((await show(new Map(kept), "sessions = [{ name: 'hive', windows: [{ pane_id: '%2', session_id: 'c2' }] }];")).n.entered, []);
  // A touch ends it, and a conversation that a link opened stays.
  const held = openFollower({ mine: NEW, tab: new Map(kept) });
  held.tick = () => held.touch();
  await held.run('startPage()');
  assert.ok(held.clock < 100000 + 200);
  assert.deepEqual((await show(new Map(kept), "history.state = { view: 'detail', session: 'other' };")).n.entered, []);
  // One that was read at its end is at its end.
  const end = new Map(kept);
  end.set('hive.viewToShow', JSON.stringify({ ...JSON.parse(kept.get('hive.viewToShow')), chat: null }));
  const tail = await show(end, "document.getElementById('chatArea').scrollHeight = 900;");
  assert.equal(tail.chat.scrollTop, 900);
  // Its session has ended, or the load never came through until now.
  assert.deepEqual((await show(new Map(kept), 'sessions = [];')).n.entered, []);
  const late = JSON.parse(kept.get('hive.viewToShow'));
  kept.set('hive.viewToShow', JSON.stringify({ ...late, when: late.when - 90000 }));
  assert.deepEqual((await show(kept)).n.entered, []);
};

tests['the list says which page hive has, also when nothing changed'] = async () => {
  const answers = [[200, { 'X-Hive-Page': OLD, ETag: 'e' }], [304, { 'X-Hive-Page': NEW }], [200, {}]];
  const c = vm.createContext({ Map, Error, Date, fetch: async () => {
    const [status, h] = answers.shift();
    return { status, ok: status === 200, headers: { get: k => h[k] || null }, text: async () => '[]' };
  } });
  vm.runInContext(pollCode, c);
  const seen = [];
  for (const last of ['', '[]', '']) {
    await vm.runInContext(`pollText('/api/active', '${last}')`, c);
    seen.push(vm.runInContext('serverPage', c));
  }
  assert.deepEqual(seen, [OLD, NEW, '']);
};

// Links to conversations: what is one, and what a tap on it does.
const LINKED = '38139292-442c-47ff-8169-51a81aae73fa';
const linkTo = id => `http://localhost:8375/c/${id}`;
function openLinks({ sessions = [], conversations = [], host = '10.0.0.5', at = null, path = '/', alone = null, reply = { ok: true, session: 's' } } = {}) {
  const calls = [], shown = [], said = [], elements = {};
  const entries = [at || { view: 'list' }];
  const world = { reply, alone, clock: 1000, hold: null };
  const c = vm.createContext({
    URL, RegExp, JSON, Date: { now: () => world.clock }, sessions, conversations, calls, shown,
    location: { href: `http://${host}:8375/`, hostname: host, pathname: path },
    history: { state: entries[0], pushState(st) { entries.push(st); this.state = st; },
      replaceState(st, _, url) { calls.push(['address', url]); this.state = st; },
      go(n) { entries.length += n; this.state = entries[entries.length - 1]; } },
    document: { getElementById: id => (elements[id] ||= { classList: { toggle() {}, contains: () => false } }) },
    relativeTime: () => '3h ago',
    enterConversation: (name, pane) => shown.push([name, pane]),
    openSheet(title) { shown.push(['sheet', title]); c.openOverlay('sheetModal'); },
    fetchConversations: async () => { calls.push(['lists']); if (world.hold) await world.hold; },
    fetchSessions: async () => { calls.push(['sessions']); },
    fetch: async url => {
      calls.push([url]);
      if (world.alone === 'down') throw new Error('no network');
      return { json: async () => world.alone };
    },
    postJson: async (path, body) => {
      calls.push([path, body]);
      if (world.reply === 'down') throw new Error('no network');
      return world.reply;
    },
    formMsg: (text, bad) => said.push([text, !!bad]),
  });
  vm.runInContext('var selectedSession = null, selectedWindow = null, lastSessionsJson = "x", lastFrozenJson = "x", conversationsFailed = false;'
    + 'const esc = s => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/"/g, "&quot;");'
    + section('const LOOPBACK', '// --- Tool rendering ---')
    + section('function navState()', 'function closeOverlay(id)').replace('function openOverlay', 'const OVERLAY_IDS = []; function openOverlay')
    + section('function closeAllOverlays()', '// Leave the conversation too')
    + section('const inForeman', 'function renderResumeItem')
    + section('// --- Links to conversations ---', '// --- The page follows the build ---'), c);
  const run = js => vm.runInContext(js, c);
  return { run, calls, shown, said, entries, world, go: n => c.history.go(n), button: () => elements.sheetGo, sheet: () => (elements.sheetContent || {}).innerHTML || '' };
}

tests['only the exact address of a conversation becomes a link to one'] = () => {
  const { run } = openLinks();
  const html = text => run(`inlineMarkdown(${JSON.stringify(text)})`);
  const ours = `<a href="/c/${LINKED}" onclick="return followLink(event, '${LINKED}')">`;
  assert.equal(html(`see [Fix it](${linkTo(LINKED)}).`), `see ${ours}Fix it</a>.`);
  assert.equal(html(linkTo(LINKED)), `${ours}${linkTo(LINKED)}</a>`);
  for (const no of [
    `https://evil.example/c/${LINKED}`, `http://localhost:8375.evil.example/c/${LINKED}`,
    `http://localhost:8375/c/${LINKED}/x`, `http://localhost:8375/c/${LINKED}?x=1`,
    `http://localhost:8375/c/${LINKED}'+alert(1)+'`, 'http://localhost:8375/c/38139292',
    `http://localhost:8375/c/..%2F${LINKED}`, `hive://c/${LINKED}`, `javascript:followLink(0,'${LINKED}')`,
  ]) assert.ok(!html(`[x](${no})`).includes('onclick'), no);
};

tests['a tap on a link shows the conversation in place, and Back returns'] = async () => {
  const sessions = [{ name: 'a', windows: [{ pane_id: '%1', session_id: 'x' }, { pane_id: '%2', session_id: LINKED }] }];
  const w = openLinks({ sessions, at: { view: 'detail', session: 'b', window: '%9' } });
  const tap = keys => w.run(`followLink(${JSON.stringify(keys)}, '${LINKED}')`);
  assert.equal(tap({ metaKey: true }), true); // the browser opens its own tab
  assert.deepEqual(w.shown, []);
  assert.equal(tap({}), false);
  assert.deepEqual(w.shown, [['a', '%2']]);
  assert.deepEqual(w.calls, []);
  assert.deepEqual(JSON.parse(JSON.stringify(w.entries)), [
    { view: 'detail', session: 'b', window: '%9' }, { view: 'detail', session: 'a', window: '%2' }]);
};

tests['a link to one that is in no window starts nothing until its button is tapped'] = async () => {
  for (const [row, state, button] of [
    [{ last_activity: 'x' }, 'Closed · last used 3h ago', 'Resume'],
    [{ frozen: true }, 'Frozen', 'Thaw'],
    [{ asleep: 'x' }, 'Asleep', 'Wake'],
    [{ host: 'pc' }, 'Closed · on pc', 'Resume'],
    [{ foreman: 'hive/x' }, 'In foreman', null],
    [null, 'knows no conversation', null],
  ]) {
    const conversations = row ? [{ id: LINKED, title: '<b>Fix</b>', ...row }] : [];
    const w = openLinks({ conversations });
    await w.run(`openLinked('${LINKED}')`);
    assert.deepEqual(w.shown, [['sheet', 'Conversation']]);
    assert.deepEqual(w.calls, row ? [['lists']] : [['lists'], [`/api/conversation?id=${LINKED}`]]);
    assert.ok(w.sheet().includes(state) && !w.sheet().includes('<b>'), w.sheet());
    assert.equal((/<button[^>]*>(\w+)</.exec(w.sheet()) || [])[1] || null, button);
    if (!button) continue;
    await w.run(`resumeLinked('${LINKED}')`);
    assert.deepEqual(JSON.parse(JSON.stringify(w.calls[1])), ['/api/resume', { id: LINKED }]);
    assert.equal(w.entries.length, 1); // the sheet is closed
    // Shown once it has a window.
    w.run('checkPendingLink()');
    assert.equal(w.shown.length, 1);
    w.run(`sessions.push({ name: 's', windows: [{ pane_id: '%3', session_id: '${LINKED}' }] }); checkPendingLink(); checkPendingLink()`);
    assert.deepEqual(w.shown.slice(1), [['s', '%3']]);
  }
};

tests['a link to an old or archived one is looked up by its id, and a failed list is no unknown one'] = async () => {
  const old = openLinks({ alone: { id: LINKED, title: 'Old one' } });
  await old.run(`openLinked('${LINKED}')`);
  assert.ok(old.sheet().includes('Old one') && old.sheet().includes('Resume'), old.sheet());
  const down = openLinks({ alone: 'down' });
  await down.run(`openLinked('${LINKED}')`);
  assert.match(down.sheet(), /could not be loaded.*Try again/s);
  down.world.alone = { id: LINKED, title: 'Old one' };
  await down.run(`retryLinked('${LINKED}'); new Promise(r => r())`);
  await tick();
  assert.ok(down.sheet().includes('Old one'), down.sheet());
};

tests['a reopened one is shown only to who still waits for it'] = async () => {
  const closed = () => openLinks({ conversations: [{ id: LINKED, title: 'x' }] });
  const window = `sessions.push({ name: 's', windows: [{ pane_id: '%3', session_id: '${LINKED}' }] }); checkPendingLink()`;
  const sheet = [['sheet', 'Conversation']];
  const ask = async w => { await w.run(`openLinked('${LINKED}')`); await w.run(`resumeLinked('${LINKED}')`); };
  // Refused, or no answer: said in the sheet, and the button works again.
  for (const [reply, why] of [[{ error: 'in foreman' }, 'in foreman'], ['down', 'no network']]) {
    const w = closed();
    w.world.reply = reply;
    await ask(w);
    assert.deepEqual(w.said[w.said.length - 1], [why, true]);
    assert.equal(w.button().disabled, false);
    w.run(window);
    assert.deepEqual(w.shown, sheet);
  }
  // Too late, or another conversation was opened meanwhile.
  const late = closed();
  await ask(late);
  late.world.clock += 46000;
  late.run(window);
  assert.deepEqual(late.shown, sheet);
  const gone = closed();
  await ask(gone);
  gone.run(`history.pushState({ view: 'detail', session: 'other', window: '%8' }); checkPendingLink()`);
  gone.go(-1);
  gone.run(window);
  assert.deepEqual(gone.shown, sheet);
};

tests['a slow answer does not replace what a later tap shows'] = async () => {
  const w = openLinks({ conversations: [{ id: LINKED, title: 'first' }] });
  let free;
  w.world.hold = new Promise(r => { free = r; });
  const first = w.run(`openLinked('${LINKED}')`);
  w.world.hold = null;
  await w.run(`openLinked('${LINKED.replace('3', '4')}')`);
  free();
  await first;
  assert.equal(w.shown.length, 1);
  assert.ok(!w.sheet().includes('first'), w.sheet());
};

tests['the page opened at the address of a conversation shows it, and starts nothing'] = async () => {
  const sessions = [{ name: 'a', windows: [{ pane_id: '%2', session_id: LINKED }] }];
  const live = openLinks({ sessions, path: `/c/${LINKED}` });
  await live.run('startAtLink()');
  assert.deepEqual(live.calls, [['address', '/'], ['sessions']]);
  assert.deepEqual(live.shown, [['a', '%2']]);
  const closed = openLinks({ conversations: [{ id: LINKED }], path: `/c/${LINKED}` });
  await closed.run('startAtLink()');
  assert.deepEqual(closed.shown, [['sheet', 'Conversation']]);
  assert.ok(!closed.calls.some(c => c[0] === '/api/resume'));
  for (const path of ['/', '/c/38139292', `/c/${LINKED}/x`]) {
    const w = openLinks({ sessions, path });
    await w.run('startAtLink()');
    assert.deepEqual([w.calls, w.shown], [[['sessions']], []]);
  }
};

(async () => {
  let failed = 0;
  for (const [name, test] of Object.entries(tests)) {
    try {
      await test();
      console.log(`ok   ${name}`);
    } catch (e) {
      failed += 1;
      console.log(`FAIL ${name}\n${e.stack}`);
    }
  }
  // A test that awaits something never answered ends the process here without this line.
  console.log(`${Object.keys(tests).length - failed} passed, ${failed} failed`);
  process.exit(failed ? 1 : 0);
})();
