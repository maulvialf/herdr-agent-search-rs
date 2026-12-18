// Ctrl+K, like Slack's quick switcher. Opens on what needs you: agents waiting
// on you, then unread ones (finished while you weren't looking), then working
// and idle. Type to filter agents by name, and to search the transcripts of
// every Claude Code, Codex and OpenCode agent for the text.
// Query syntax (fzf-like, parsed the same way by agent-search): words match ANY
// of them (`a b`, also `a | b`), results that match more words rank first;
// "a phrase" is one literal term; !x drops agents/sessions that contain x;
// 'x matches x as a whole word. One-character words are ignored.
// ↑/↓ and Enter jump to the agent, Esc closes. Closed Claude Code sessions on
// this Mac that match show under "History"; Enter resumes one
// (`claude --resume <id>`) in a new space named after its project folder.
//
// Transcript search runs the native `agent-search` binary (a Rust port of the
// original search.py) installed beside this file. Remote machines need the same
// binary at ~/.local/bin/agent-search (or on their PATH).
// Based on github.com/rozium/herdr-agent-search (MIT).

import { View, div, svg } from "gpui-kit";
import { v_flex, h_flex, InputState, Input } from "gpui-base";
import { agents, terminals, run, exec, home, appHome, checking, readTextFile, knownAgents, theme, settings, props, closeOverlay } from "herdr";

const SECTIONS = [
  ["blocked", "Needs you"],
  ["done", "Unread"],
  ["working", "Working"],
  ["idle", "Idle"],
];
const ROLE = { you: "you", claude: "claude", codex: "codex", opencode: "opencode", tool: "tool", result: "output" };
const H = { head: 28, agent: 34, hit: 56, hist: 56, note: 30 };
const PICKABLE = new Set(["agent", "hit", "hist"]);
const LIST_MAX = 460;

function ago(ms) {
  if (!ms) return "";
  const s = Math.max(0, (Date.now() - ms) / 1000);
  if (s < 60) return "now";
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

function agoIso(iso) {
  const t = iso ? Date.parse(iso) : NaN;
  return Number.isNaN(t) ? "" : ago(t);
}

const BIN = () => `${appHome()}/mods/agent-search/agent-search${home().startsWith("/") ? "" : ".exe"}`;

// `--supersede` makes agent-search kill the search still running from an
// earlier keystroke (it records its pid in a per-user temp file) before it
// starts, so typing never stacks up concurrent full scans. A superseded run
// exits by signal; its caller sees a stale seq and drops the result.
function runSearch(q) {
  return exec(BIN(), ["--supersede", q], { timeout: 60000 });
}

// Kill the in-flight search without starting a new one (query cleared, popup closed).
function cancelSearch() {
  exec(BIN(), ["--cancel-search", "--supersede"], { timeout: 5000 }).catch(() => {});
}

// Mirror of agent-search's query parser (README: Query syntax), for the agent-name filter,
// demo mode and highlighting. Returns { pos: [{ text, low, exact }], neg: [...] }.
const MAX_TERMS = 16;
function parseQuery(q) {
  const cs = [...q];
  const word = (i) => i < cs.length && !/\s/.test(cs[i]);
  const pos = [], neg = [];
  const add = (text, quoted, exact, negated) => {
    const plain = !quoted && !exact;
    if (!text || (plain && (text === "|" || [...text].length < 2))) return;
    const list = negated ? neg : pos;
    const low = text.toLowerCase();
    if (list.length >= MAX_TERMS || list.some((t) => t.low === low && t.exact === exact)) return;
    list.push({ text, low, exact });
  };
  let i = 0;
  while (i < cs.length) {
    if (!word(i)) { i++; continue; }
    let negated = false, exact = false;
    if (cs[i] === "!" && word(i + 1)) { negated = true; i++; }
    if (cs[i] === "'" && word(i + 1)) { exact = true; i++; }
    if (cs[i] === '"') {
      let j = i + 1;
      while (j < cs.length && !(cs[j] === '"' && !word(j + 1))) j++;
      if (j < cs.length) {
        add(cs.slice(i + 1, j).join(""), true, exact, negated);
        i = j + 1;
        continue;
      }
    }
    const st = i;
    while (word(i)) i++;
    add(cs.slice(st, i).join(""), false, exact, negated);
  }
  // nothing usable: the whole query is one literal term (the old behaviour)
  if (!pos.length && !neg.length) pos.push({ text: q, low: q.toLowerCase(), exact: false });
  return { pos, neg };
}

const ALNUM = /[\p{L}\p{N}]/u;

// [start, end) of every non-overlapping hit of term t in the lowercased text.
function findAll(low, t) {
  const out = [];
  if (!t.low) return out;
  let at = 0;
  for (;;) {
    const i = low.indexOf(t.low, at);
    if (i < 0) break;
    const e = i + t.low.length;
    if (t.exact && ((i > 0 && ALNUM.test(low[i - 1])) || (e < low.length && ALNUM.test(low[e])))) {
      at = i + 1;
      continue;
    }
    out.push([i, e]);
    at = e;
  }
  return out;
}

const hasTerm = (low, t) => findAll(low, t).length > 0;

// Positive terms found in the lowercased text, or null when a !term is in it.
function termsIn(low, query) {
  if (query.neg.some((t) => hasTerm(low, t))) return null;
  return query.pos.filter((t) => hasTerm(low, t));
}

function nameOf(a) {
  return a.pane_name || a.title || a.tab_name || a.address;
}

function whereOf(a) {
  return `${a.space_name} / ${a.tab_name}`;
}

export default class AgentSearch extends View {
  init(_props, cx) {
    this.filter = "";
    this.at = 0;
    this.scroll = 0;
    this.seq = 0;
    this.hits = null; // null: not searched for this filter yet
    this.history = []; // closed Claude sessions that match (agent-search "history")
    this.historyPartial = false;
    this.claudeRun = ["claude"]; // how Herdr starts Claude Code (knownAgents), for --resume
    this.searching = false;
    this.inFlight = 0; // searches started and not yet returned
    this.error = null;
    this.handle = cx.focus_handle();
    this.input = InputState.new({ placeholder: "Search agents and what they said… (a b = any word, \"a b\" = phrase, !x = not, 'x = whole word)" });
    this.input.on("change", (_e, cx) => {
      this.filter = this.input.value();
      this.at = 0;
      this.scroll = 0;
      this.schedule(cx);
      cx.notify();
    });
    this.input.on("submit", (_e, cx) => this.go(this.pickable()[this.at]));
    this.input.focus();
    cx.timer.after(400, () => this.input.focus());
    this.loadDemo(cx);
    this.loadClaudeRun();
  }

  // The argv Herdr uses to start Claude Code on this machine; resuming appends to it.
  loadClaudeRun() {
    if (checking()) return;
    knownAgents({ on: null })
      .then((list) => {
        const c = (list ?? []).find((a) => a.key === "claude");
        if (Array.isArray(c?.run) && c.run.length) this.claudeRun = c.run;
      })
      .catch(() => {});
  }

  // Demo mode, for screenshots: with a demo.json beside this file, the list
  // shows its made-up agents and messages instead of yours (README: Demo mode).
  loadDemo(cx) {
    if (checking()) return;
    cx.spawn(async (cx) => {
      const text = await readTextFile(`${appHome()}/mods/agent-search/demo.json`);
      if (!text) return;
      const d = JSON.parse(text);
      const now = Date.now();
      this.demo = {
        agents: d.agents.map((a, i) => ({ pane: null, focused: false, pane_name: null, title: a.name, ...a, since: now - (a.minutes ?? 0) * 60000, seq: i })),
        hits: d.hits.map((h) => ({ ...h, snippets: h.snippets.map((x) => ({ ...x, ts: new Date(now - (x.minutes ?? 0) * 60000).toISOString() })) })),
      };
      if (d.query) {
        this.input.set_value(d.query);
        this.filter = d.query;
        this.schedule(cx);
      }
      cx.notify();
    });
  }

  agentList() {
    return this.demo ? this.demo.agents : agents();
  }

  schedule(cx) {
    const seq = ++this.seq;
    const q = this.filter.trim();
    this.hits = null;
    this.history = [];
    this.historyPartial = false;
    this.error = null;
    this.searching = q.length >= 2;
    // No new search will supersede the running one: stop it now.
    if (!this.searching && this.inFlight > 0) cancelSearch();
    if (!this.searching || checking()) return;
    if (this.demo) {
      const query = parseQuery(q);
      this.hits = this.demo.hits
        .map((h) => ({ ...h, terms_matched: termsIn(h.snippets.map((x) => x.text).join("\n").toLowerCase(), query)?.map((t) => t.text) ?? [] }))
        .filter((h) => h.terms_matched.length)
        .sort((x, y) => y.terms_matched.length - x.terms_matched.length);
      this.unreachable = [];
      this.searching = false;
      return;
    }
    cx.timer.after(300, (cx) => {
      if (seq !== this.seq) return;
      cx.spawn(async (cx) => {
        let hits = [], error = null, unreachable = [], history = [], historyPartial = false;
        this.inFlight++;
        try {
          const r = await runSearch(q);
          if (r.code === 0) {
            const d = JSON.parse(r.stdout);
            hits = d.results ?? [];
            unreachable = d.unreachable ?? [];
            history = d.history ?? [];
            historyPartial = Boolean(d.history_partial);
          }
          else error = (r.stderr || "search failed").trim().split("\n").pop();
        } catch (e) {
          error = String(e?.message ?? e);
        } finally {
          this.inFlight--;
        }
        // A newer keystroke superseded (killed) this search: drop its result.
        if (seq !== this.seq) return;
        this.hits = hits;
        this.error = error;
        this.unreachable = unreachable;
        this.history = history;
        this.historyPartial = historyPartial;
        this.searching = false;
        cx.notify();
      });
    });
  }

  close() {
    if (this.inFlight > 0) cancelSearch();
    this.seq++; // late results from a killed search are ignored
    closeOverlay(props().overlay);
  }

  go(r) {
    if (!r) return;
    // A session whose folder is gone can't be resumed (Claude finds sessions by folder).
    if (r.kind === "hist" && !r.h.folder_exists) return;
    this.close();
    if (this.demo) return;
    if (r.kind === "hist") {
      const h = r.h;
      // machine "": this computer (the history is this Mac's), not the focused space's machine
      run("space.new", { name: h.project, folder: h.cwd, argv: [...this.claudeRun, "--resume", h.session_id], machine: "", focus: true });
      return;
    }
    if (r.agent) run("pane.focus", { pane: r.agent.pane });
    else run("pane.focus", { terminal: r.address });
  }

  rows() {
    const all = this.agentList();
    const q = this.filter.trim().toLowerCase();
    const out = [];
    if (!q) {
      for (const [status, label] of SECTIONS) {
        const list = all.filter((a) => a.status === status).sort((x, y) => (y.since ?? 0) - (x.since ?? 0));
        if (!list.length) continue;
        out.push({ kind: "head", label, count: list.length });
        for (const a of list) out.push({ kind: "agent", agent: a, address: a.address });
      }
      if (!out.length) out.push({ kind: "note", text: "No agents running." });
      return out;
    }
    // same terms as the transcript search: any word, no !word, more words matched first
    const query = parseQuery(this.filter.trim());
    const named = all
      .map((a) => ({ a, n: termsIn([nameOf(a), a.tab_name, a.space_name, a.title].join(" ").toLowerCase(), query)?.length ?? 0 }))
      .filter((x) => x.n > 0)
      .sort((x, y) => y.n - x.n)
      .map((x) => x.a);
    if (named.length) {
      out.push({ kind: "head", label: "Agents", count: named.length });
      for (const a of named) out.push({ kind: "agent", agent: a, address: a.address });
    }
    if (q.length < 2) return out;
    const byAddr = new Map(all.map((a) => [a.address, a]));
    const where = new Map(terminals().map((x) => [x.address, x.labels?.where ?? x.address]));
    if (this.hits === null) {
      out.push({ kind: "head", label: "Messages" });
      out.push({ kind: "note", text: this.searching ? "Searching transcripts…" : "" });
      return out;
    }
    if (this.error) {
      out.push({ kind: "head", label: "Messages" });
      out.push({ kind: "note", text: `Search failed: ${this.error}` });
      return out;
    }
    out.push({ kind: "head", label: "Messages", count: this.hits.reduce((n, h) => n + h.count, 0) });
    if (!this.hits.length) out.push({ kind: "note", text: `No agent said "${this.filter.trim()}".` });
    const down = [...new Set((this.unreachable ?? []).map((a) => a.split("/")[0]))];
    if (down.length) out.push({ kind: "note", text: `Couldn't search ${down.join(", ")} (needs agent-search installed there).` });
    for (const h of this.hits) {
      const s = h.snippets[0];
      out.push({ kind: "hit", agent: byAddr.get(h.address), address: h.address, where: where.get(h.address), count: h.count, matched: h.terms_matched, snip: s });
    }
    const hist = this.history ?? [];
    if (hist.length || this.historyPartial) {
      out.push({ kind: "head", label: "History", count: hist.length });
      if (this.historyPartial) out.push({ kind: "note", text: "Ranked among the newest closed sessions searched in time; older ones were skipped." });
      for (const h of hist) out.push({ kind: "hist", h, address: h.session_id, count: h.count, matched: h.terms_matched, snip: h.snippets[0] });
    }
    return out;
  }

  pickable() {
    return this.rows().filter((r) => PICKABLE.has(r.kind));
  }

  glyph(t, st) {
    if (st === "working") return svg("mods/workspace-chrome/spinner.svg").size(12).flex_none().text_color(t.working).spin(900);
    return div().w(12).flex_none().text_color(t[st] ?? t.dim).child(st === "idle" ? "○" : st ? "●" : "·");
  }

  // Terms to highlight in a snippet: the ones agent-search says it holds (`terms`), else all.
  snipTerms(s) {
    const pos = parseQuery(this.filter.trim()).pos;
    if (!Array.isArray(s?.terms)) return pos;
    const have = new Set(s.terms.map((x) => String(x).toLowerCase()));
    const m = pos.filter((x) => have.has(x.low));
    return m.length ? m : pos;
  }

  // "2/3 words" when the query has more than one positive term.
  coverage(t, matched) {
    const n = parseQuery(this.filter.trim()).pos.length;
    if (n < 2 || !Array.isArray(matched)) return null;
    return div().flex_none().text_size(11).text_color(matched.length === n ? t.foreground : t.dim).child(`${matched.length}/${n} words`);
  }

  // The snippet with every term hit in bold, the first kept near the start so it stays in view.
  marked(t, s) {
    const text = s.text;
    const low = text.toLowerCase();
    const hits = this.snipTerms(s).flatMap((x) => findAll(low, x)).sort((a, b) => a[0] - b[0]);
    const ranges = [];
    for (const [a, b] of hits) {
      const last = ranges[ranges.length - 1];
      if (last && a <= last[1]) last[1] = Math.max(last[1], b);
      else ranges.push([a, b]);
    }
    if (!ranges.length) return div().flex_1().min_w(0).truncate().child(text);
    const shown = ranges.slice(0, 8);
    let pre = text.slice(0, shown[0][0]);
    if (pre.length > 48) pre = "…" + pre.slice(pre.length - 47);
    const kids = [div().flex_none().child(pre)];
    shown.forEach(([a, b], k) => {
      kids.push(div().flex_none().font_bold().text_color(t.foreground).bg(t.selection).rounded(3).child(text.slice(a, b)));
      const last = k === shown.length - 1;
      const gap = text.slice(b, last ? text.length : shown[k + 1][0]);
      kids.push(last ? div().flex_1().min_w(0).truncate().child(gap) : div().flex_none().child(gap));
    });
    return h_flex()
      .flex_1()
      .min_w(0)
      .overflow_hidden()
      .whitespace_nowrap()
      .children(kids);
  }

  row(t, r, on) {
    if (r.kind === "head") {
      return h_flex().px(10).pt(10).pb(3).gap(6).text_size(11).font_semibold().text_color(t.dim)
        .child(r.label.toUpperCase())
        .when(r.count != null, (el) => el.child(div().font_normal().child(String(r.count))));
    }
    if (r.kind === "note") return div().px(14).py(7).text_size(12).text_color(t.dim).child(r.text);
    const a = r.agent;
    const base = (id) =>
      h_flex().id(id).mx(4).px(10).rounded(7).gap(10).cursor_pointer()
        .when(on, (el) => el.bg(t.hover))
        .hover((s) => s.bg(t.hover))
        .on_click(() => this.go(r));
    if (r.kind === "agent") {
      return base(`as-a-${r.address}`).h(H.agent).items_center()
        .child(this.glyph(t, a.status))
        .child(div().flex_1().min_w(0).truncate().text_color(t.foreground).when(a.focused, (d) => d.font_semibold()).child(nameOf(a)))
        .when(a.status === "blocked", (el) => el.child(div().text_size(11).text_color(t.blocked).child("needs you")))
        .when(a.status === "done", (el) => el.child(div().text_size(11).text_color(t.done).child("unread")))
        .child(div().flex_none().text_size(11).text_color(t.dim).child(whereOf(a)))
        .child(div().w(28).flex_none().text_right().text_size(11).text_color(t.dim).child(ago(a.since)));
    }
    if (r.kind === "hist") return this.histRow(t, r, base);
    const s = r.snip;
    return base(`as-h-${r.address}`).h(H.hit).py(6).items_start()
      .child(div().pt(2).child(this.glyph(t, a?.status)))
      .child(
        v_flex().flex_1().min_w(0).gap(3)
          .child(
            h_flex().gap(8).items_center()
              .child(div().flex_1().min_w(0).truncate().text_color(t.foreground).font_semibold().child(a ? nameOf(a) : r.address))
              .child(div().flex_none().text_size(11).text_color(t.dim).child(a ? whereOf(a) : r.where ?? ""))
              .when(Boolean(this.coverage(t, r.matched)), (el) => el.child(this.coverage(t, r.matched)))
              .child(div().flex_none().text_size(11).text_color(t.dim).child(`${r.count}×`))
              .child(div().w(28).flex_none().text_right().text_size(11).text_color(t.dim).child(agoIso(s.ts))),
          )
          .child(
            h_flex().gap(6).items_center().text_size(12).text_color(t.muted)
              .child(div().flex_none().px(5).rounded(4).bg(t.hover).text_size(10.5).text_color(t.dim).child(ROLE[s.role] ?? s.role))
              .child(this.marked(t, s)),
          ),
      );
  }

  // A closed Claude session: project, title, coverage, hit count, age, and its best matching message.
  histRow(t, r, base) {
    const h = r.h, s = r.snip;
    return base(`as-y-${h.session_id}`).h(H.hist).py(6).items_start()
      .child(div().pt(2).w(12).flex_none().text_color(t.dim).child("↺"))
      .child(
        v_flex().flex_1().min_w(0).gap(3)
          .child(
            h_flex().gap(8).items_center()
              .child(div().flex_none().max_w(180).truncate().text_color(t.foreground).font_semibold().child(h.project))
              .child(div().flex_1().min_w(0).truncate().text_size(12).text_color(t.muted).child(h.title))
              .when(!h.folder_exists, (el) => el.child(div().flex_none().text_size(11).text_color(t.blocked).child("folder no longer exists")))
              .when(Boolean(this.coverage(t, r.matched)), (el) => el.child(this.coverage(t, r.matched)))
              .child(div().flex_none().text_size(11).text_color(t.dim).child(`${h.count}×`))
              .child(div().w(28).flex_none().text_right().text_size(11).text_color(t.dim).child(ago(h.mtime_ms))),
          )
          .when(Boolean(s), (el) => el.child(
            h_flex().gap(6).items_center().text_size(12).text_color(t.muted)
              .child(div().flex_none().px(5).rounded(4).bg(t.hover).text_size(10.5).text_color(t.dim).child(ROLE[s.role] ?? s.role))
              .child(this.marked(t, s)),
          )),
      );
  }

  render() {
    const t = theme();
    const rows = this.rows();
    const pickable = rows.filter((r) => PICKABLE.has(r.kind));
    this.at = Math.max(0, Math.min(this.at, pickable.length - 1));
    const sel = pickable[this.at];

    // Rows sit on one strip at fixed y; scrolling keeps the selected row in view.
    const tops = [];
    let y = 0;
    rows.forEach((r) => { tops.push(y); y += H[r.kind]; });
    const total = y;
    const height = Math.min(LIST_MAX, this.listHeight ?? LIST_MAX);
    const fixed = total > height;
    const maxScroll = Math.max(0, total - height);
    this.scroll = Math.max(0, Math.min(this.scroll, maxScroll));
    const si = rows.indexOf(sel);
    if (si >= 0) {
      if (tops[si] < this.scroll) this.scroll = tops[si];
      if (tops[si] + H[sel.kind] > this.scroll + height) this.scroll = tops[si] + H[sel.kind] - height;
    }
    const place = (el, i) => (fixed ? el.absolute().left(0).right(0).top(tops[i] - this.scroll).h(H[rows[i].kind]) : el);
    const visible = (i) => !fixed || (tops[i] + H[rows[i].kind] > this.scroll && tops[i] < this.scroll + height);

    return v_flex()
      .id("agent-search")
      .track_focus(this.handle)
      .w_full()
      .min_h(0)
      .p(18)
      .gap(10)
      .bg(t.popover)
      .text_size(13)
      .on_key_down((e, cx) => {
        const k = e.key;
        if (k === "escape") return this.close();
        if (!pickable.length) return;
        if (k === "down") this.at = (this.at + 1) % pickable.length;
        else if (k === "up") this.at = (this.at + pickable.length - 1) % pickable.length;
        else return;
        cx.stop_propagation();
        cx.notify();
      })
      .child(
        h_flex().items_center()
          .child(div().flex_1().text_size(15).font_semibold().text_color(t.foreground).child("Search agents"))
          .when(this.searching, (el) => el.child(svg("mods/workspace-chrome/spinner.svg").size(12).mr(8).text_color(t.dim).spin(900)))
          .child(div().id("as-esc").px(6).py(2).rounded(5).text_size(11).text_color(t.dim).cursor_pointer()
            .hover((s) => s.bg(t.hover).text_color(t.foreground)).on_click(() => this.close()).child("Esc")),
      )
      .child(
        h_flex().h(36).flex_none().px(10).gap(8).items_center().rounded(9).border_1().border_color(t.accent).bg(t.background)
          .child(svg("mods/workspace-chrome/search.svg").size(15).text_color(t.dim))
          .child(Input.new(this.input).flex_1().h_full().text_size(12.8).text_color(t.foreground)),
      )
      .child(
        v_flex()
          .id("as-list")
          .on_size_change((size, cx) => {
            this.listHeight = size.height / settings().zoom;
            cx.notify();
          })
          .h(Math.min(LIST_MAX, total))
          .min_h(0)
          .mb(6)
          .when(fixed, (el) =>
            el.overflow_hidden().on_scroll_wheel((e, cx) => {
              this.scroll = Math.max(0, Math.min(this.scroll - e.delta.y, maxScroll));
              while (this.at < pickable.length - 1 && tops[rows.indexOf(pickable[this.at])] < this.scroll) this.at++;
              while (this.at > 0 && tops[rows.indexOf(pickable[this.at])] + H[pickable[this.at].kind] > this.scroll + height) this.at--;
              cx.notify();
            }))
          .children(rows.map((r, i) => (visible(i) ? place(this.row(t, r, r === sel), i) : null)).filter(Boolean)),
      )
      .child(div().text_size(11).text_color(t.dim).child("↑↓ to move · Enter to jump or resume · searches Claude Code, Codex and OpenCode transcripts on every connected machine, and closed Claude sessions here"));
  }
}
