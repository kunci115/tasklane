/* tasklane live map, office view: the AI agents at their desks.
   Canvas for the room, the DOM for every word (cards, signs, tooltips), no libraries. All text from the
   server is written with textContent. What carries meaning (who sits, who waits, what lies on a tray, what a
   card says) comes from /map/office; the rest of the motion (blinking, breathing, the clock) is decoration.
   The logic that needs no browser is exported for `node --test assets/office.test.js`. */
(function (root) {
  "use strict";

  // ------------------------------------------------------------------ tables
  var W = 736, H = 288;                     // the room, in logical pixels (set from the layout); the canvas scales it to the page
  var ROLE = {
    triage: { color: "#5b9bf0", title: "Triage" },
    develop: { color: "#ff8a3d", title: "Developer" },
    review: { color: "#b36bff", title: "Reviewer" },
    runner: { color: "#4d7cff", title: "Release" }
  };
  // who sits at each desk, by role and desk; the office has at most two developer desks (`layoutFor`)
  var NAMES = { triage: ["Nolan", "Asahi"], develop: ["Nadia", "Max"], review: ["Alice", "Leo"], runner: ["Stella", "Newton"] };
  var LEVEL_COLOR = { 1: "#38bdf8", 2: "#ffb800", 3: "#ff3b6b" };
  var STATE_LABEL = { new: "New", needs_info: "Waiting for the reporter", duplicate_proposed: "Possible duplicate", triaged: "Planned", awaiting_approval: "Needs you",
    queued: "Queued", developing: "Developing", rescoring: "Checking the change", pr_open: "Pull request opened", ci_running: "CI running", reviewing: "In review",
    merge_ready: "Ready to merge", merged: "Merged", failed: "Failed", stopped: "Stopped" };
  var ZONE_OF = { new: "inbox", needs_info: "inbox", triaged: "triage", queued: "develop", developing: "develop", rescoring: "develop",
    ci_running: "ci", reviewing: "review", pr_open: "runner", merge_ready: "runner",
    awaiting_approval: "you", duplicate_proposed: "you", failed: "you", stopped: "you", merged: "done" };
  var ZONE_LABEL = { inbox: "Inbox", triage: "Triage", you: "You · approvals", lounge: "Break room", develop: "Developers", ci: "CI lab", review: "Review", runner: "Release" };
  var ZONE_COLOR = { inbox: "#8f9bc8", triage: "#5b9bf0", you: "#ffb800", lounge: "#56677f", develop: "#ff8a3d", ci: "#39ffb6", review: "#b36bff", runner: "#4d7cff" };
  var VERBS = { Read: "Reading", Grep: "Searching", Glob: "Searching", LS: "Looking around", Edit: "Editing", MultiEdit: "Editing", Write: "Writing", NotebookEdit: "Editing",
    Bash: "Running", Task: "Delegating", WebFetch: "Browsing", WebSearch: "Browsing", TodoWrite: "Planning" };
  var ICONS = { Read: "look", Grep: "look", Glob: "look", LS: "look", Edit: "edit", MultiEdit: "edit", Write: "edit", NotebookEdit: "edit", Bash: "run",
    WebFetch: "web", WebSearch: "web", Task: "think", TodoWrite: "think" };
  var SKIN = ["#f1c9a5", "#e2ae84", "#c98e63", "#9a6540", "#6b4328"];
  var PANTS = ["#2d3a57", "#3b3f4d", "#6b5a45", "#34506b"];
  var HAIR = ["#16161d", "#2f2118", "#5b3a1e", "#b98a45", "#7d828f", "#7c2d2d"];

  // The look of the room, chosen next to the map (the same names as the galaxy). "calm" is the original night-blue office,
  // lit by the page's own clock; the others fix the time of day as well.
  var THEMES = {
    calm: { part: null, floor: "#161f38", tile: "#ffffff", tileA: 0.025, wall: "#1d2742", wallTop: "#26335a", wallBot: "#10172b", wallLn: "#33415f", low: "#222d4d", lowHi: "#2f3d63",
      chair: "#2a3452", chairHi: "#3c4a70", chairDk: "#1c2540", wood: "#9a7752", woodHi: "#b48d63", woodFront: "#6b5037", woodDk: "#4a3826", carpet: 0.11 },
    galaxy: { part: "night", floor: "#0d0a22", tile: "#8f7bff", tileA: 0.04, wall: "#191340", wallTop: "#2b2266", wallBot: "#0b0818", wallLn: "#3b3187", low: "#231c55", lowHi: "#352c7a",
      chair: "#33296e", chairHi: "#4a3d9a", chairDk: "#1e1744", wood: "#6e5a8a", woodHi: "#8a74ab", woodFront: "#4d3d66", woodDk: "#33274a", carpet: 0.14 },
    blueprint: { part: "day", floor: "#cfd8e6", tile: "#ffffff", tileA: 0.4, wall: "#eef2f9", wallTop: "#ffffff", wallBot: "#b8c4d8", wallLn: "#c3cee0", low: "#b2bfd4", lowHi: "#c7d1e2",
      chair: "#53648a", chairHi: "#6f81a8", chairDk: "#3a4868", wood: "#d2a874", woodHi: "#e3bd8a", woodFront: "#a47d4e", woodDk: "#7a5a36", carpet: 0.2 },
    sunset: { part: "dusk", floor: "#33202b", tile: "#ffb48a", tileA: 0.035, wall: "#4a2a38", wallTop: "#6b3b4d", wallBot: "#2a1620", wallLn: "#7a4a5c", low: "#5a3345", lowHi: "#744358",
      chair: "#7a3f4f", chairHi: "#97586a", chairDk: "#4f2531", wood: "#b57b4c", woodHi: "#cf9560", woodFront: "#845733", woodDk: "#5c3b22", carpet: 0.14 }
  };
  var TH = THEMES.calm;
  function applyLook(name) { TH = THEMES.hasOwnProperty(name) ? THEMES[name] : THEMES.calm; WOOD = TH.wood; WOOD_HI = TH.woodHi; WOOD_FRONT = TH.woodFront; WOOD_DK = TH.woodDk; }

  // ------------------------------------------------------------------ pure logic
  /** The place of the office a ticket in this state belongs to, or null. Cost: O(1). */
  function zoneOf(state) { return ZONE_OF[state] || null; }

  /** What an agent is doing, as a word for a card. Cost: O(1). */
  function verb(tool, kind) {
    if (kind === "say") return "Thinking";
    if (!tool) return "Working";
    return VERBS[tool] || tool;
  }

  /** Which small picture goes with what the agent is doing. Cost: O(1). */
  function iconFor(tool, kind) { return kind === "say" ? "think" : (ICONS[tool] || "gear"); }

  /** Seconds as 2:05 or 1:02:05. Cost: O(1). */
  function clock(secs) {
    var s = Math.max(0, Math.floor(secs || 0)), h = Math.floor(s / 3600), m = Math.floor(s % 3600 / 60), r = s % 60;
    function p(n) { return (n < 10 ? "0" : "") + n; }
    return (h ? h + ":" + p(m) : String(m)) + ":" + p(r);
  }

  /** A small stable number for a word. Cost: O(n) in the length of the word. */
  function hashStr(s) {
    var h = 2166136261;
    for (var i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 16777619) >>> 0; }
    return h;
  }

  /** How an employee looks: always the same for the same desk. Cost: O(1). */
  function look(role, i) {
    var h = hashStr(role + ":" + i);
    return {
      skin: SKIN[h % 5], hair: HAIR[(h >>> 3) % 6], style: (h >>> 6) % 4, pants: PANTS[(h >>> 12) % 4],
      fit: role === "review" ? 1 : (role === "develop" ? 2 : (role === "triage" ? ((h >>> 14) % 2 ? 1 : 0) : 0)),
      acc: role === "triage" || role === "runner" ? 2 : (role === "review" ? 1 : (h >>> 9) % 2),
      shirt: ROLE[role].color
    };
  }

  // the room: stations in the order the work flows, reading left to right and top to bottom, a lane to walk along under each row.
  // On a wide page there are two rows of four, on a narrow one four rows of two (`layoutFor(n, "tall")`), so a phone shows all of it.
  var ROW0 = 32, ROWPITCH = 126, DESKOFF = 28, WALKOFF = 100, DW = 40, PITCH = 64;
  // how each part was drawn: its width, and the top of the row it was drawn in (its furniture is drawn there and then moved down or up)
  var DESIGN = { inbox: { w: 120, y0: 32 }, triage: { w: 152, y0: 32 }, you: { w: 168, y0: 32 }, lounge: { w: 200, y0: 32 },
    develop: { w: 136, y0: 158 }, ci: { w: 136, y0: 158 }, review: { w: 152, y0: 158 }, runner: { w: 216, y0: 158 } };
  var ROWSET = {
    wide: [["inbox", "triage", "develop", "ci"], ["review", "you", "runner", "lounge"]],
    tall: [["inbox", "triage"], ["develop", "ci"], ["review", "you"], ["runner", "lounge"]]
  };

  /**
   * Where everything stands, for this many developer desks (one or two) and this shape of room ("wide" or "tall").
   * Every part keeps the size it was designed in; what is left of a row is shared out as space round the parts.
   * Cost: O(D) in the number of desks (at most 8).
   */
  function layoutFor(devDesks, mode) {
    var n = Math.max(1, Math.min(2, (devDesks | 0) || 2)), m = mode === "tall" ? "tall" : "wide", rows = ROWSET[m];
    var width = 0;
    rows.forEach(function (keys) { var sum = 0; keys.forEach(function (k) { sum += DESIGN[k].w; }); width = Math.max(width, sum); });
    var st = {}, laneY = [];
    rows.forEach(function (keys, ri) {
      var sum = 0, x = 0, y0 = ROW0 + ROWPITCH * ri;
      keys.forEach(function (k) { sum += DESIGN[k].w; });
      var extra = width - sum, per = Math.floor(extra / keys.length);
      laneY.push(y0 + WALKOFF);
      keys.forEach(function (k, ki) {
        var w = DESIGN[k].w + per + (ki === keys.length - 1 ? extra - per * keys.length : 0), pad = Math.floor((w - DESIGN[k].w) / 2);
        st[k] = { key: k, x0: x, w: w, y0: y0, row: ri, ix: x + pad, dy: y0 - DESIGN[k].y0 };
        x += w;
      });
    });
    var height = ROW0 + ROWPITCH * rows.length + 4;
    var desks = [];
    function row(role, count) {
      for (var i = 0; i < count; i++) {
        var dx = st[role].ix + 12 + i * PITCH, dy = st[role].y0 + DESKOFF;
        desks.push({ id: role + i, role: role, i: i, name: NAMES[role][i], x: dx, y: dy, w: DW, walkY: st[role].y0 + WALKOFF, station: role,
          seat: { x: dx + DW / 2, y: dy + 21 } });
      }
    }
    row("triage", 2); row("develop", n); row("review", 2); row("runner", 2);
    var lg = st.lounge, lx = lg.ix, ldy = lg.dy;
    var spots = [
      { id: 0, x: lx + 26, y: 80, kind: "sofa" }, { id: 1, x: lx + 46, y: 80, kind: "sofa" }, { id: 2, x: lx + 66, y: 80, kind: "sofa" },
      { id: 3, x: lx + 122, y: 78, kind: "coffee" }, { id: 4, x: lx + 153, y: 78, kind: "cooler" },
      { id: 5, x: lx + 92, y: 124, kind: "table" }, { id: 6, x: lx + 144, y: 124, kind: "table" }, { id: 7, x: lx + 176, y: 112, kind: "window" }
    ].map(function (sp) { sp.y += ldy; return sp; });
    // anchors as they were designed (the furniture is drawn there, then moved by the part's `dy`) and as they stand now
    function A(k, ox, oy) { return { x: st[k].ix + ox, y: oy }; }
    var design = {
      inbox: A("inbox", 64, 64), triage: A("triage", 130, 100), you: A("you", 70, 76), develop: A("develop", 114, 240), ci: A("ci", 66, 206),
      review: A("review", 130, 240), runner: A("runner", 138, 240), done: A("runner", 180, 248), door: { x: -10, y: 110 }
    };
    var anchor = {};
    Object.keys(design).forEach(function (k) { var owner = k === "done" ? "runner" : k; anchor[k] = { x: design[k].x, y: design[k].y + (st[owner] ? st[owner].dy : 0) }; });
    // the clock goes in the gap between two windows of the top wall
    var windows = Math.floor((width - 14) / 90), clockX = 14 + Math.max(0, Math.min(windows - 2, 5)) * 90 + 65;
    return { w: width, h: height, mode: m, rows: rows.length, laneY: laneY, clockX: clockX, windows: windows, stations: st, desks: desks, spots: spots,
      anchor: anchor, anchorD: design, devDesks: n };
  }

  /** The lanes people walk along, as nodes and links. Cost: O(V log V), V at most ~70 nodes. */
  function buildGraph(L) {
    var nodes = {}, edges = {};
    function node(id, x, y) { nodes[id] = { x: x, y: y }; edges[id] = edges[id] || []; return id; }
    function link(a, b) { edges[a].push(b); edges[b].push(a); }
    var lanes = [];
    L.laneY.forEach(function () { lanes.push([]); });
    function onLane(r, x) {
      var id = "r" + r + ":" + Math.round(x);
      if (!nodes[id]) { node(id, Math.round(x), L.laneY[r]); lanes[r].push(id); }
      return id;
    }
    lanes.forEach(function (_, r) { onLane(r, 6); onLane(r, L.w - 6); });
    // vertical aisles at the left edge of every part that has a row above it
    var s = L.stations;
    Object.keys(s).forEach(function (k) { if (s[k].row > 0 && s[k].x0 > 0) link(onLane(s[k].row - 1, s[k].x0), onLane(s[k].row, s[k].x0)); });
    for (var r1 = 1; r1 < lanes.length; r1++) link(onLane(r1 - 1, 6), onLane(r1, 6));
    L.desks.forEach(function (d) {
      var lane = onLane(L.laneY.indexOf(d.walkY), d.seat.x), sid = node("seat:" + d.id, d.seat.x, d.seat.y);
      link(lane, sid);
    });
    // the break room: a lane of its own, joined to the lane below its row
    var lg = s.lounge, lx = lg.ix, ly = 92 + lg.dy;
    var join = onLane(lg.row, lx + 76), lane0 = node("L:join", lx + 76, ly);
    link(join, lane0);
    var lounge = [lane0];
    L.spots.forEach(function (sp) {
      var lid = node("L:" + sp.id, sp.x, ly);
      lounge.push(lid);
      var pid = node("spot:" + sp.id, sp.x, sp.y);
      link(lid, pid);
    });
    lounge.sort(function (a, b) { return nodes[a].x - nodes[b].x; });
    for (var i = 1; i < lounge.length; i++) link(lounge[i - 1], lounge[i]);
    lanes.forEach(function (ln) {
      ln.sort(function (a, b) { return nodes[a].x - nodes[b].x; });
      for (var j = 1; j < ln.length; j++) link(ln[j - 1], ln[j]);
    });
    return { nodes: nodes, edges: edges };
  }

  /** The node nearest to a point. Cost: O(V). */
  function nearestNode(gr, x, y) {
    var best = null, bd = Infinity;
    Object.keys(gr.nodes).forEach(function (id) {
      var n = gr.nodes[id], d = (n.x - x) * (n.x - x) + (n.y - y) * (n.y - y);
      if (d < bd) { bd = d; best = id; }
    });
    return best;
  }

  /** The points to walk through to get from one node to another (breadth first, so fewest turns). Cost: O(V + E). */
  function route(gr, from, to) {
    if (!gr.nodes[from] || !gr.nodes[to]) return [];
    var prev = {}, queue = [from], seen = {};
    seen[from] = 1;
    while (queue.length) {
      var cur = queue.shift();
      if (cur === to) break;
      (gr.edges[cur] || []).forEach(function (nx) { if (!seen[nx]) { seen[nx] = 1; prev[nx] = cur; queue.push(nx); } });
    }
    if (!seen[to]) return [];
    var path = [], at = to;
    while (at !== from) { path.unshift({ x: gr.nodes[at].x, y: gr.nodes[at].y }); at = prev[at]; }
    return path;
  }

  /** The key one piece of work goes by. Cost: O(1). */
  function keyOf(b) { return b.agent + ":" + (b.ticket != null ? "t" + b.ticket : "p" + b.pull); }

  /**
   * Who sits at which desk: a task keeps the desk it has, a new one takes the first free desk of its role.
   * Tasks without a desk (more at once than desks) come back in `extra`. CI has no desk, it is a machine.
   * Cost: O(B · D), B tasks running (at most a handful) and D desks (at most 9).
   */
  function assignSeats(desks, busy, prev) {
    var roleOf = { triage: "triage", develop: "develop", review: "review", runner: "runner" };
    var taken = {}, seatOf = {}, extra = [], byId = {};
    desks.forEach(function (d) { byId[d.id] = d; });
    var items = busy.filter(function (b) { return roleOf[b.agent]; }).map(function (b) { return { key: keyOf(b), role: roleOf[b.agent] }; });
    items.forEach(function (it) {
      var d = prev && prev[it.key];
      if (d && !taken[d] && byId[d] && byId[d].role === it.role) { taken[d] = 1; seatOf[it.key] = d; }
    });
    items.forEach(function (it) {
      if (seatOf[it.key]) return;
      for (var i = 0; i < desks.length; i++) {
        if (desks[i].role === it.role && !taken[desks[i].id]) { taken[desks[i].id] = 1; seatOf[it.key] = desks[i].id; return; }
      }
      extra.push(it.key);
    });
    return { seatOf: seatOf, extra: extra };
  }

  /**
   * The folders that must travel because a ticket changed place since the last look: from one part of the
   * office to the next, from the door for a new ticket, to the shelf for a merge. Nothing on the first look.
   * Cost: O(A) in the tickets in the pipeline.
   */
  function flightsFor(prev, next) {
    var out = [];
    if (!prev) return out;
    Object.keys(next).forEach(function (id) {
      var n = next[id], p = prev[id];
      if (!p) { if (n.state === "new") out.push({ id: id, from: "door", to: "inbox", level: n.level }); return; }
      var a = zoneOf(p.state), b = zoneOf(n.state);
      if (a && b && a !== b) out.push({ id: id, from: a, to: b, level: n.level });
    });
    return out;
  }

  /**
   * What lies on each tray: tickets in each part of the office that nobody is working on at this moment, and the
   * most serious level among them. CI counts every ticket there, it shows as lamps and not as folders.
   * Cost: O(A) in the tickets in the pipeline.
   */
  function stackCounts(tickets, attended) {
    var out = {};
    ["inbox", "triage", "develop", "ci", "review", "runner", "you"].forEach(function (z) { out[z] = { n: 0, level: 1 }; });
    tickets.forEach(function (t) {
      var z = zoneOf(t.state);
      if (!z || !out[z]) return;
      if (z !== "ci" && attended[t.id]) return;
      out[z].n++;
      if ((t.level || 1) > out[z].level) out[z].level = t.level;
    });
    return out;
  }

  /** The short name of a repository and the number, for a card: web-app#275; nothing when there is no number. Cost: O(n). */
  function shortRef(repo, ref) {
    if (ref == null || ref === "") return "";
    var name = String(repo || "").split("/").pop();
    if (name.length > 9) name = name.slice(0, 8) + "…";
    return name + "#" + ref;
  }

  /** What the agent is doing, in words: "Editing src/a.php", or "Thinking: ..." for what it says. Cost: O(n). */
  function doingText(dg) {
    if (!dg) return "";
    if (dg.kind === "say") return "Thinking: " + (dg.text || "");
    return verb(dg.tool, dg.kind) + (dg.text ? " " + dg.text : "");
  }

  /** What a card names: the ticket, or the pull request when a review runs on one that has no ticket ("org/repo#12"). Cost: O(n). */
  function refOf(b) {
    if (b.ticket != null) return shortRef(b.repo, b.ref);
    var m = /^(.*)#(\d+)$/.exec(String(b.pull || ""));
    return m ? shortRef(m[1], m[2]) : String(b.pull || "");
  }

  var API = { W: W, H: H, zoneOf: zoneOf, verb: verb, iconFor: iconFor, clock: clock, look: look, layoutFor: layoutFor, buildGraph: buildGraph,
    nearestNode: nearestNode, route: route, keyOf: keyOf, assignSeats: assignSeats, flightsFor: flightsFor, stackCounts: stackCounts, shortRef: shortRef, refOf: refOf, doingText: doingText };
  if (typeof module !== "undefined" && module.exports) module.exports = API;
  if (typeof document === "undefined") return;

  // ------------------------------------------------------------------ the browser part
  var wrapEl = document.getElementById("officewrap");
  var cv = document.getElementById("office");
  if (!wrapEl || !cv) return;
  var ctx = cv.getContext("2d");
  var stage = document.getElementById("ostage"), zonesEl = document.getElementById("ozones"), cardsEl = document.getElementById("ocards"),
    tipEl = document.getElementById("otip"), stripEl = document.getElementById("ostrip"), srEl = document.getElementById("osr");
  var reduce = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  var DPR = Math.min(window.devicePixelRatio || 1, 2);

  var g = ctx, S = 1;          // where drawing goes and how many device pixels one logical pixel is
  var statCv = document.createElement("canvas"), lightCv = document.createElement("canvas");
  var L = layoutFor(2, "wide"), graph = buildGraph(L);
  var people = [], hits = [], flights = [], parts = [], pulses = [];
  var data = null, tickets = {}, seatOf = {}, fetchedAt = 0, active = false, raf = 0, timer = 0, ticker = 0, lastDraw = 0, lastTs = 0, hoverKey = null;
  var cards = {}, chips = {}, signs = {};
  var stamp = { until: 0 }, OY = 0;     // OY moves what is drawn down, for the furniture of a part that was drawn in another row

  /** Fills a rectangle, snapped to whole device pixels so edges stay sharp at any size. Cost: O(1). */
  function R(c, x, y, w, h) {
    var x0 = Math.round(x * S), y0 = Math.round((y + OY) * S), x1 = Math.round((x + w) * S), y1 = Math.round((y + OY + h) * S);
    g.fillStyle = c; g.fillRect(x0, y0, Math.max(1, x1 - x0), Math.max(1, y1 - y0));
  }
  /** The same with some transparency. Cost: O(1). */
  function RA(c, a, x, y, w, h) { g.globalAlpha = a; R(c, x, y, w, h); g.globalAlpha = 1; }
  /** A one-pixel-thick line from point to point (horizontal, vertical or slanted). Cost: O(length). */
  function line(c, x0, y0, x1, y1) {
    var n = Math.max(Math.abs(x1 - x0), Math.abs(y1 - y0), 1);
    for (var i = 0; i <= n; i++) R(c, Math.round(x0 + (x1 - x0) * i / n), Math.round(y0 + (y1 - y0) * i / n), 1, 1);
  }
  function rnd(n) { var x = Math.sin(n * 127.1 + 311.7) * 43758.5453; return x - Math.floor(x); }
  function mix(a, b, k) {
    function p(h) { return [parseInt(h.slice(1, 3), 16), parseInt(h.slice(3, 5), 16), parseInt(h.slice(5, 7), 16)]; }
    var x = p(a), y = p(b);
    return "rgb(" + Math.round(x[0] + (y[0] - x[0]) * k) + "," + Math.round(x[1] + (y[1] - x[1]) * k) + "," + Math.round(x[2] + (y[2] - x[2]) * k) + ")";
  }

  // ---- the time of day, from the page's own clock
  function daypart() { if (TH.part) return TH.part; var h = new Date().getHours(); return h < 6 || h >= 19 ? "night" : (h < 8 || h >= 17 ? "dusk" : "day"); }

  // ---- the fixed part of the room, drawn once per size
  /** Floor, walls, windows, carpets and low walls. Cost: O(room area / tile) = O(1) for a fixed room. */
  function drawStatic() {
    var sctx = statCv.getContext("2d"); g = sctx;
    sctx.clearRect(0, 0, statCv.width, statCv.height);
    R(TH.floor, 0, 0, W, H);
    // the wall along the top
    R(TH.wall, 0, 0, W, 32); R(TH.wallTop, 0, 0, W, 2); R(TH.wallBot, 0, 29, W, 3); R(TH.wallLn, 0, 28, W, 1);
    var dp = daypart();
    for (var wi = 0; wi < L.windows; wi++) {
      var wx = 14 + wi * 90;
      var ibx = L.stations.inbox.ix, trx = L.stations.triage.ix;
      if ((wx + 40 > ibx + 10 && wx < ibx + 110) || (wx + 40 > trx + 90 && wx < trx + 142)) continue;      // the wall furniture of the inbox and the triage room stands there
      R("#0d1424", wx, 5, 40, 21);
      var sky = dp === "night" ? ["#0c1535", "#16224a"] : (dp === "dusk" ? ["#e0814e", "#6a4a9a"] : ["#7fc6f5", "#c3e8ff"]);
      R(sky[0], wx + 2, 7, 36, 9); R(sky[1], wx + 2, 16, 36, 8);
      if (dp === "night") { for (var si = 0; si < 5; si++) R("#dfe8ff", wx + 3 + Math.floor(rnd(wi * 9 + si) * 33), 8 + Math.floor(rnd(wi * 7 + si + 3) * 12), 1, 1); }
      // the skyline
      for (var bi = 0; bi < 6; bi++) { var bh = 3 + Math.floor(rnd(wi * 5 + bi) * 7); R(dp === "day" ? "#6f93b5" : "#0a1020", wx + 2 + bi * 6, 24 - bh, 5, bh); if (dp !== "day" && rnd(bi + wi * 3) > 0.4) R("#ffd98a", wx + 4 + bi * 6, 24 - bh + 2, 1, 1); }
      R("#33415f", wx + 19, 5, 2, 21);
    }
    // carpets: one tint per part of the office
    Object.keys(L.stations).forEach(function (k) {
      var s = L.stations[k], h = s.row === L.rows - 1 ? 124 : 120, y0 = s.y0 + 4;
      RA(ZONE_COLOR[k], TH.carpet, s.x0 + 3, y0, s.w - 6, h);
      RA(ZONE_COLOR[k], 0.3, s.x0 + 3, y0, s.w - 6, 1); RA(ZONE_COLOR[k], 0.3, s.x0 + 3, y0 + h - 1, s.w - 6, 1);
      RA(ZONE_COLOR[k], 0.3, s.x0 + 3, y0, 1, h); RA(ZONE_COLOR[k], 0.3, s.x0 + s.w - 4, y0, 1, h);
    });
    // the lanes between, with a faint arrow now and then to show which way the work goes
    L.laneY.forEach(function (ly) {
      RA("#000000", 0.16, 0, ly - 10, W, 22);
      for (var lx = 30; lx < W - 20; lx += 64) { RA("#ffffff", 0.1, lx, ly, 1, 1); RA("#ffffff", 0.1, lx - 1, ly - 1, 1, 3); RA("#ffffff", 0.1, lx - 2, ly - 2, 1, 5); }
    });
    // glass round the office of the person who approves
    var y = L.stations.you;
    RA("#9fd8ff", 0.35, y.x0 + 3, y.y0 + 4, 1, 120); RA("#9fd8ff", 0.35, y.x0 + y.w - 4, y.y0 + 4, 1, 120);
    RA("#9fd8ff", 0.2, y.x0 + 3, y.y0 + 123, 52, 1); RA("#9fd8ff", 0.2, y.x0 + y.w - 56, y.y0 + 123, 52, 1);
    // a low wall between the rows, with gaps where people cross
    var gaps = Object.keys(L.stations).map(function (k) { return L.stations[k]; }).filter(function (q) { return q.row > 0 && q.x0 > 0; }).map(function (q) { return q.x0; });
    for (var ri = 1; ri < L.rows; ri++) {
      var wy = ROW0 + ROWPITCH * ri - 2;
      for (var gx = 0; gx < W; gx += 4) {
        if (gaps.some(function (a) { return Math.abs(a - gx) < 14; })) continue;
        R(TH.low, gx, wy, 4, 4); R(TH.lowHi, gx, wy, 4, 1);
      }
    }
    // the door that new tickets come in through
    R("#0d1424", 0, 92, 9, 36); R("#2a3452", 1, 94, 7, 32); R("#3c4a70", 1, 94, 7, 1); R("#ffb800", 6, 110, 1, 2); RA("#ffffff", 0.06, 0, 128, 14, 2);
    // inbox: pigeonholes on the wall
    var ib = L.stations.inbox; ib = { x0: ib.ix };
    R("#10172b", ib.x0 + 10, 8, 100, 20);
    for (var cx = 0; cx < 8; cx++) for (var cy = 0; cy < 2; cy++) { R("#1b2542", ib.x0 + 12 + cx * 12, 10 + cy * 9, 10, 8); if (rnd(cx * 3 + cy) > 0.5) R("#d9dfef", ib.x0 + 14 + cx * 12, 12 + cy * 9, 6, 4); }
    // a board on the wall of the triage room, with scribbles
    var tr = { x0: L.stations.triage.ix };
    R("#e8ecf6", tr.x0 + 90, 6, 52, 20); R("#aab3cc", tr.x0 + 90, 25, 52, 1);
    for (var sc = 0; sc < 4; sc++) R(sc % 2 ? "#5b9bf0" : "#7b86a6", tr.x0 + 94, 9 + sc * 4, 14 + Math.floor(rnd(sc + 4) * 26), 1);
    // rug of the break room
    var lg = L.stations.lounge; OY = lg.dy;
    RA("#8a4b58", 0.22, lg.ix + 70, 98, 112, 50); RA("#8a4b58", 0.35, lg.ix + 70, 98, 112, 1); RA("#8a4b58", 0.35, lg.ix + 70, 147, 112, 1); OY = 0;
    g = ctx;
  }

  // ---- the people
  // Small vector figures (head, hair, neck, torso with an outfit, arms, legs, trainers) instead of blocks, so they read as
  // colleagues and not as game sprites. The origin of a figure is the middle of its feet; y grows downwards, so y < 0 is up.
  var C_DARK = "#1b1d27";
  function rrect(x, y, w, h, r) { g.beginPath(); g.moveTo(x + r, y); g.arcTo(x + w, y, x + w, y + h, r); g.arcTo(x + w, y + h, x, y + h, r); g.arcTo(x, y + h, x, y, r); g.arcTo(x, y, x + w, y, r); g.closePath(); }
  function fillRR(c, x, y, w, h, r) { g.fillStyle = c; rrect(x, y, w, h, r); g.fill(); }
  function fillEl(c, x, y, rx, ry) { g.fillStyle = c; g.beginPath(); g.ellipse(x, y, rx, ry, 0, 0, 6.2832); g.fill(); }
  function stroke(c, w, x0, y0, x1, y1) { g.strokeStyle = c; g.lineWidth = w; g.lineCap = "round"; g.beginPath(); g.moveTo(x0, y0); g.lineTo(x1, y1); g.stroke(); }
  /** Runs fn with the origin at (x, y) in logical pixels, mirrored when flip is set. Cost: O(1). */
  function at(x, y, flip, fn) { g.save(); g.translate(x * S, y * S); g.scale(flip ? -S : S, S); fn(); g.restore(); }

  /** The hair behind and on top of the head. (cx, cy) is the middle of the head. Cost: O(1). */
  function hairBack(lk, cy, side) {
    if (lk.style === 1) fillRR(lk.hair, -4.9, cy - 2.4, 9.8, side ? 9 : 10.5, 3.2);          // long, down to the shoulders
  }
  function hairTop(lk, cx, cy, side, back) {
    g.fillStyle = lk.hair;
    g.beginPath(); g.ellipse(cx - (side ? 0.5 : 0), cy - 1.1, side ? 4.5 : 4.6, back ? 4.7 : 3.7, 0, Math.PI, 0); g.closePath(); g.fill();
    if (back) { fillEl(lk.hair, cx, cy, 4.5, 4.7); }
    if (lk.style === 0) { if (!side && !back) { fillEl(lk.hair, cx - 3.9, cy - 1, 1.2, 2.3); fillEl(lk.hair, cx + 3.9, cy - 1, 1.2, 2.3); } }
    if (lk.style === 2) fillEl(lk.hair, cx, cy - 5.4, 2.1, 2.1);                               // a bun
    if (lk.style === 3) { fillEl(lk.hair, cx - 3, cy - 3.4, 2.2, 2.2); fillEl(lk.hair, cx + 3, cy - 3.4, 2.2, 2.2); fillEl(lk.hair, cx, cy - 4.6, 2.4, 2.2); }  // curls
    if (lk.style === 1 && !side && !back) { fillEl(lk.hair, cx - 3.9, cy - 0.5, 1.3, 3); fillEl(lk.hair, cx + 3.9, cy - 0.5, 1.3, 3); }
  }
  /** Face, glasses or headset, from the front. Cost: O(1). */
  function faceFront(lk, cx, cy, skinD) {
    fillEl(lk.skin, cx - 4, cy + 0.3, 0.9, 1.2); fillEl(lk.skin, cx + 4, cy + 0.3, 0.9, 1.2);                 // ears
    fillEl(lk.skin, cx, cy, 4.1, 4.5);
  }
  function faceDetail(lk, cx, cy, skinD) {
    fillEl("rgba(255,120,120,0.16)", cx - 2.6, cy + 1.6, 1, 0.7); fillEl("rgba(255,120,120,0.16)", cx + 2.6, cy + 1.6, 1, 0.7);
    fillEl(C_DARK, cx - 1.65, cy + 0.4, 0.55, 0.8); fillEl(C_DARK, cx + 1.65, cy + 0.4, 0.55, 0.8);
    stroke(mix(lk.hair, "#000000", 0.2), 0.5, cx - 2.4, cy - 1.2, cx - 0.9, cy - 1.4); stroke(mix(lk.hair, "#000000", 0.2), 0.5, cx + 0.9, cy - 1.4, cx + 2.4, cy - 1.2);
    g.strokeStyle = mix(lk.skin, "#7a2f2f", 0.45); g.lineWidth = 0.5; g.lineCap = "round"; g.beginPath(); g.arc(cx, cy + 2, 1.05, 0.25, Math.PI - 0.25); g.stroke();
    if (lk.acc === 1) { g.strokeStyle = C_DARK; g.lineWidth = 0.45; g.beginPath(); g.arc(cx - 1.65, cy + 0.4, 1.35, 0, 6.2832); g.stroke(); g.beginPath(); g.arc(cx + 1.65, cy + 0.4, 1.35, 0, 6.2832); g.stroke(); stroke(C_DARK, 0.45, cx - 0.3, cy + 0.2, cx + 0.3, cy + 0.2); }
    if (lk.acc === 2) { g.strokeStyle = "#cfd6ea"; g.lineWidth = 0.8; g.beginPath(); g.arc(cx, cy - 0.6, 4.7, Math.PI * 1.02, Math.PI * 1.98); g.stroke(); fillEl(lk.shirt, cx - 4.3, cy + 0.6, 1.2, 1.7); fillEl(lk.shirt, cx + 4.3, cy + 0.6, 1.2, 1.7); stroke("#cfd6ea", 0.45, cx - 4.1, cy + 1.8, cx - 1.6, cy + 3.3); }
  }
  /** The upper body: shirt, jacket or hoodie. Cost: O(1). */
  function torso(lk, y0, h, w, lanyard) {
    var base = lk.fit === 1 ? mix(lk.shirt, "#1c2233", 0.55) : lk.shirt, dark = mix(base, "#000000", 0.2);
    fillRR(base, -w / 2, y0, w, h, 3.1);
    g.save(); rrect(-w / 2, y0, w, h, 3.1); g.clip(); g.fillStyle = dark; g.globalAlpha = 0.5; g.fillRect(w / 2 - 2.2, y0, 2.4, h); g.globalAlpha = 1; g.restore();
    if (lk.fit === 1) {                                                           // jacket: white shirt in a V, a coloured pocket square
      g.fillStyle = "#eef1fa"; g.beginPath(); g.moveTo(-1.9, y0); g.lineTo(1.9, y0); g.lineTo(0, y0 + 5.2); g.closePath(); g.fill();
      g.fillStyle = mix(base, "#ffffff", 0.2); g.beginPath(); g.moveTo(-1.9, y0); g.lineTo(-3.5, y0 + 0.3); g.lineTo(-0.4, y0 + 5.6); g.lineTo(0, y0 + 5.2); g.closePath(); g.fill();
      fillRR(lk.shirt, 2, y0 + 3.6, 1.6, 1, 0.3);
    } else if (lk.fit === 2) {                                                    // hoodie: the hood round the neck and a pouch
      fillEl(mix(base, "#000000", 0.12), 0, y0 + 0.3, 3.4, 1.3); stroke("#f2f4fb", 0.4, -0.9, y0 + 1.2, -0.9, y0 + 4); stroke("#f2f4fb", 0.4, 0.9, y0 + 1.2, 0.9, y0 + 4);
      fillRR(dark, -2.8, y0 + h - 3.3, 5.6, 2.2, 0.8);
    } else { g.fillStyle = mix(base, "#000000", 0.15); g.beginPath(); g.ellipse(0, y0 + 0.2, 1.9, 1.1, 0, 0, Math.PI); g.fill(); }   // t-shirt: round neck
    if (lanyard) { stroke("#e9edff", 0.4, -1.3, y0 + 0.4, 0, y0 + 4.4); stroke("#e9edff", 0.4, 1.3, y0 + 0.4, 0, y0 + 4.4); fillRR("#f4f6ff", -1.1, y0 + 4.3, 2.2, 2.7, 0.4); g.fillStyle = lk.shirt; g.fillRect(-1.1, y0 + 4.3, 2.2, 0.7); }
  }
  /** One person standing or walking, seen from the front, the back or the side. (x, fy) is the middle of the feet. Cost: O(1). */
  function drawStanding(x, fy, lk, face, step, extra) {
    var side = face === "left" || face === "right", back = face === "up";
    var sw = step === 1 ? 1 : (step === 3 ? -1 : 0), bob = (step === 1 || step === 3) ? 0.7 : 0, skinD = mix(lk.skin, "#000000", 0.16);
    at(x, fy - bob, face === "left", function () {
      fillEl("rgba(0,0,0,0.26)", 0, 0.6 + bob, 6.2, 1.7);                                                  // the shadow on the floor
      var cy = -24.4, armC = lk.fit === 2 || lk.fit === 0 ? lk.shirt : mix(lk.shirt, "#1c2233", 0.55);
      if (side) {
        stroke(mix(lk.pants, "#000000", 0.15), 3, -0.2, -11, -sw * 2.3, -1.4); stroke(lk.pants, 3, 0.2, -11, sw * 2.3, -1.4);
        fillEl("#f1f3fa", -sw * 2.3 + 0.6, -0.9, 2.1, 1); fillEl("#f1f3fa", sw * 2.3 + 0.6, -0.9, 2.1, 1);
        hairBack(lk, cy, true);
        stroke(skinD, 2.4, 0, -21, 0, -19);
        torso(lk, -20.3, 10, 7.4, false);
        fillEl(lk.skin, 0.3, cy, 3.9, 4.5); fillEl(lk.skin, 4, cy + 0.9, 0.75, 0.75);                    // the head and the nose
        hairTop(lk, 0, cy, true, false); fillEl(lk.skin, -0.9, cy + 0.5, 0.8, 1.1);
        fillEl(C_DARK, 2.1, cy + 0.4, 0.5, 0.75); stroke(mix(lk.hair, "#000000", 0.2), 0.5, 1.3, cy - 1.3, 2.9, cy - 1.3);
        if (lk.acc === 1) { g.strokeStyle = C_DARK; g.lineWidth = 0.45; g.beginPath(); g.arc(2.1, cy + 0.4, 1.3, 0, 6.2832); g.stroke(); stroke(C_DARK, 0.45, 0.8, cy + 0.3, -3, cy - 0.2); }
        if (lk.acc === 2) { g.strokeStyle = "#cfd6ea"; g.lineWidth = 0.8; g.beginPath(); g.arc(-0.2, cy - 0.6, 4.6, Math.PI * 1.05, Math.PI * 1.95); g.stroke(); fillEl(lk.shirt, -0.9, cy + 0.6, 1.3, 1.7); }
        stroke(armC, 2.5, 0, -18.8, sw * 2.6, -12.4); fillEl(lk.skin, sw * 2.8, -11.5, 1.2, 1.2);
        if (extra === "sip") { fillRR("#f1f3fa", 2.4, -14.2, 2.6, 3, 0.5); stroke(armC, 2.5, 0, -18.8, 3, -14); }
        return;
      }
      stroke(mix(lk.pants, "#000000", 0.1), 3.2, -2.1, -11, -2.1 - sw * 0.7, -1.6); stroke(lk.pants, 3.2, 2.1, -11, 2.1 + sw * 0.7, -1.6);
      if (sw) { g.globalAlpha = 1; }
      fillRR("#f1f3fa", -4, -2, 3.8, 2, 1); fillRR("#f1f3fa", 0.2, -2, 3.8, 2, 1); fillRR(C_DARK, -4, -0.9, 3.8, 0.9, 0.4); fillRR(C_DARK, 0.2, -0.9, 3.8, 0.9, 0.4);
      hairBack(lk, cy, false);
      stroke(skinD, 2.6, 0, -21.4, 0, -19);
      torso(lk, -20.4, 10.4, 10.2, !back);
      var lift = extra === "sip" ? 1 : 0;
      stroke(armC, 2.7, -5, -19, -5.7, -12 + (sw > 0 ? 1 : 0)); fillEl(lk.skin, -5.8, -10.8 + (sw > 0 ? 1 : 0), 1.3, 1.3);
      if (lift) { stroke(armC, 2.7, 5, -19, 6.4, -15); fillEl(lk.skin, 5.9, -14.2, 1.3, 1.3); fillRR("#f1f3fa", 5.6, -18, 2.8, 3, 0.5); }
      else { stroke(armC, 2.7, 5, -19, 5.7, -12 + (sw < 0 ? 1 : 0)); fillEl(lk.skin, 5.8, -10.8 + (sw < 0 ? 1 : 0), 1.3, 1.3); }
      if (back) { hairTop(lk, 0, cy, false, true); if (lk.acc === 2) { g.strokeStyle = "#cfd6ea"; g.lineWidth = 0.8; g.beginPath(); g.arc(0, cy - 0.6, 4.7, Math.PI * 1.02, Math.PI * 1.98); g.stroke(); fillEl(lk.shirt, -4.3, cy + 0.6, 1.2, 1.7); fillEl(lk.shirt, 4.3, cy + 0.6, 1.2, 1.7); } return; }
      faceFront(lk, 0, cy, skinD); hairTop(lk, 0, cy, false, false); faceDetail(lk, 0, cy, skinD);
    });
  }

  /** A person from behind at a desk: head, shoulders and the arms at work, with the back of the chair in front. Cost: O(1). */
  function drawSeated(p, t, working) {
    var lk = p.look, fr = reduce ? 0 : Math.floor(t * 8), skinD = mix(lk.skin, "#000000", 0.16);
    var a = working ? fr % 2 : 0, b = working ? (fr + 1) % 2 : 0, armC = lk.fit === 1 ? mix(lk.shirt, "#1c2233", 0.55) : lk.shirt;
    at(Math.round(p.x), Math.round(p.y), false, function () {
      var cy = -19.6;
      hairBack(lk, cy, false);
      stroke(skinD, 2.6, 0, -16.6, 0, -14.6);
      fillRR(armC, -5.6, -15.8, 11.2, 8, 3.2);
      stroke(armC, 2.5, -5, -14, -5.6, -16.4 - a); stroke(armC, 2.5, 5, -14, 5.6, -16.4 - b);
      fillEl(lk.skin, -5.6, -17.2 - a, 1.2, 1.2); fillEl(lk.skin, 5.6, -17.2 - b, 1.2, 1.2);
      hairTop(lk, 0, cy, false, true);
      if (lk.acc === 2) { g.strokeStyle = "#cfd6ea"; g.lineWidth = 0.8; g.beginPath(); g.arc(0, cy - 0.6, 4.7, Math.PI * 1.02, Math.PI * 1.98); g.stroke(); fillEl(lk.shirt, -4.3, cy + 0.6, 1.2, 1.7); fillEl(lk.shirt, 4.3, cy + 0.6, 1.2, 1.7); }
      // the back of the chair, in front of the person
      fillRR(TH.chair, -5.6, -11.2, 11.2, 10.4, 2.6); fillRR(TH.chairHi, -5.6, -11.2, 11.2, 1.3, 0.8); fillRR(TH.chairDk, -5.6, -2, 11.2, 1.2, 0.6); fillRR(TH.chairDk, -1, -0.9, 2, 3, 0.5);
    });
  }

  /** A person on the sofa. Cost: O(1). */
  function drawSitter(x, fy, lk) {
    var skinD = mix(lk.skin, "#000000", 0.16), armC = lk.fit === 1 ? mix(lk.shirt, "#1c2233", 0.55) : lk.shirt;
    at(Math.round(x), Math.round(fy), false, function () {
      var cy = -19.2;
      hairBack(lk, cy, false);
      stroke(skinD, 2.6, 0, -16.4, 0, -14.5);
      torso(lk, -15.6, 8.4, 10, false);
      stroke(armC, 2.6, -5, -14.2, -5.4, -9.4); fillEl(lk.skin, -5.4, -8.4, 1.2, 1.2); stroke(armC, 2.6, 5, -14.2, 5.4, -9.4); fillEl(lk.skin, 5.4, -8.4, 1.2, 1.2);
      fillRR(lk.pants, -4.8, -8.4, 9.6, 3.6, 1.6); fillRR("#f1f3fa", -4.6, -5.2, 3.8, 1.8, 0.9); fillRR("#f1f3fa", 0.8, -5.2, 3.8, 1.8, 0.9);
      faceFront(lk, 0, cy, skinD); hairTop(lk, 0, cy, false, false); faceDetail(lk, 0, cy, skinD);
    });
  }

  /** A little speech bubble with a picture or dots in it. Cost: O(1). */
  function bubble(x, y, kind, t) {
    R("#0b1020", x, y, 13, 12); R("#e9edff", x + 1, y + 1, 11, 10); R("#e9edff", x + 2, y + 12, 3, 2); R("#e9edff", x + 3, y + 14, 1, 1);
    var c = "#1a2340", ix = x + 3, iy = y + 2;
    if (kind === "look") { R(c, ix + 1, iy, 3, 1); R(c, ix, iy + 1, 1, 3); R(c, ix + 4, iy + 1, 1, 3); R(c, ix + 1, iy + 4, 3, 1); R(c, ix + 4, iy + 4, 2, 2); }
    else if (kind === "edit") { for (var i = 0; i < 5; i++) R(c, ix + i, iy + 5 - i, 2, 1); R("#ff8a3d", ix + 5, iy, 1, 1); }
    else if (kind === "run") { R(c, ix, iy + 1, 1, 1); R(c, ix + 1, iy + 2, 1, 1); R(c, ix, iy + 3, 1, 1); R(c, ix + 3, iy + 4, 3, 1); }
    else if (kind === "web") { R(c, ix + 1, iy, 4, 1); R(c, ix, iy + 1, 6, 4); R(c, ix + 1, iy + 5, 4, 1); R("#e9edff", ix + 2, iy + 1, 1, 4); R("#e9edff", ix + 4, iy + 2, 1, 2); }
    else if (kind === "think") { var n = reduce ? 3 : 1 + Math.floor(t * 2.2) % 3; for (var k = 0; k < n; k++) R(c, ix + k * 2, iy + 3, 1, 1 + (k === 1 ? 1 : 0)); }
    else { R(c, ix + 1, iy + 1, 4, 4); R("#e9edff", ix + 2, iy + 2, 2, 2); R(c, ix, iy + 2, 1, 2); R(c, ix + 5, iy + 2, 1, 2); }
  }

  // ---- furniture
  var WOOD = TH.wood, WOOD_HI = TH.woodHi, WOOD_FRONT = TH.woodFront, WOOD_DK = TH.woodDk;
  /** A desk with its monitor, keyboard and whatever lies on it. Cost: O(1). */
  function drawDesk(d, st, t) {
    var x = d.x, y = d.y, col = ROLE[d.role].color, busy = !!st;
    RA("#000000", 0.3, x + 2, y + 17, DW - 2, 5);
    R(WOOD_DK, x + 2, y + 13, 3, 6); R(WOOD_DK, x + DW - 5, y + 13, 3, 6);
    R(WOOD_HI, x, y, DW, 1); R(WOOD, x, y + 1, DW, 11); R(WOOD_FRONT, x, y + 12, DW, 4); R(WOOD_DK, x, y + 15, DW, 1);
    // the monitor: its screen faces the chair and the room
    R("#0b0f1a", x + 9, y - 14, 26, 16); R("#1b2236", x + 9, y - 14, 26, 1);
    R("#0b0f1a", x + 20, y + 2, 4, 2);
    if (busy) {
      R(mix(col, "#000000", 0.78), x + 11, y - 12, 22, 12);
      var off = reduce ? 0 : Math.floor(t * 3) % 6;
      for (var i = 0; i < 5; i++) {
        var len = 4 + Math.floor(rnd(d.i * 17 + i + off * 3 + hashStr(d.id)) * 15), ind = (i + off) % 3 === 0 ? 0 : 3;
        RA(col, 0.9, x + 12 + ind, y - 11 + i * 2 + 1, Math.min(len, 20 - ind), 1);
      }
      if (!reduce && Math.floor(t * 2) % 2) R("#ffffff", x + 12 + ((hashStr(d.id) + off) % 10), y - 2, 2, 1);
      RA(col, 0.18, x + 9, y + 2, 26, 6);
    } else {
      R("#0f1626", x + 11, y - 12, 22, 12);
      if (Math.floor(t * 0.5) % 2 === 0) R("#ff5a5a", x + 33, y, 1, 1);
      RA("#ffffff", 0.05, x + 12, y - 11, 8, 1);
    }
    R("#2c3448", x + 12, y + 6, 20, 4); R("#3c4660", x + 12, y + 6, 20, 1);
    for (var k = 0; k < 6; k++) R("#586380", x + 13 + k * 3, y + 8, 2, 1);
    R("#2c3448", x + DW - 7, y + 7, 3, 4);
    R("#d9dfef", x + 3, y + 4, 4, 5); R("#8f9bc8", x + 3, y + 4, 4, 1);           // a mug
    if (busy) {
      var lc = LEVEL_COLOR[st.level || 1];
      R("#e8ecf6", x + 30, y + 2, 9, 7); R(lc, x + 30, y + 1, 4, 2); R("#aab3cc", x + 32, y + 5, 5, 1); R("#aab3cc", x + 32, y + 7, 4, 1);
    } else if (d.i % 2 === 0) { R("#2f7d4f", x + 33, y + 3, 4, 3); R("#235f3b", x + 34, y + 1, 2, 3); R("#8a5a3c", x + 33, y + 6, 4, 3); }
  }

  /** The chair at a desk when nobody sits in it. Cost: O(1). */
  function drawEmptyChair(d) {
    var x = d.seat.x - 6, y = d.seat.y - 2;
    at(x + 6, y + 12, false, function () { fillRR(TH.chair, -6, -12, 12, 10.4, 2.6); fillRR(TH.chairHi, -6, -12, 12, 1.3, 0.8); fillRR(TH.chairDk, -6, -3, 12, 1.2, 0.6); fillRR(TH.chairDk, -1, -1.9, 2, 3, 0.5); });
  }

  /** A pile of folders on a tray, at most eight high. Cost: O(min(n, 8)). */
  function drawStack(a, n, level, t) {
    R("#3a4766", a.x - 8, a.y + 1, 18, 3); R("#2a3452", a.x - 8, a.y + 3, 18, 1);
    var lc = LEVEL_COLOR[level || 1], m = Math.min(n, 8);
    for (var i = 0; i < m; i++) {
      var yy = a.y - i * 3 - 1, jig = (i % 2) ? 1 : 0;
      R("#e2e7f4", a.x - 7 + jig, yy, 15, 3); R("#aab3cc", a.x - 7 + jig, yy + 2, 15, 1); R(i === m - 1 ? lc : "#c9d0e6", a.x - 7 + jig, yy, 5, 1);
    }
  }

  /** The back-wall furniture of the break room and its sortable parts. Cost: O(1). */
  function drawSofa(lx) {
    var x = lx + 12, y = 54;
    R("#5a2f3a", x, y, 66, 22); R("#8a4b58", x + 2, y + 2, 62, 8); R("#a35f6e", x + 2, y + 2, 62, 1);
    for (var i = 0; i < 3; i++) { R("#8a4b58", x + 3 + i * 20, y + 11, 19, 10); R("#a35f6e", x + 3 + i * 20, y + 11, 19, 1); R("#6b3a47", x + 21 + i * 20, y + 11, 1, 10); }
    R("#5a2f3a", x - 3, y + 6, 4, 16); R("#5a2f3a", x + 65, y + 6, 4, 16);
  }
  function drawCoffee(lx) {
    var x = lx + 112, y = 40;
    R("#2a3452", x, y, 22, 32); R("#3c4a70", x, y, 22, 2); R("#10172b", x + 3, y + 5, 16, 9); R("#39ffb6", x + 5, y + 7, 4, 1); R("#ff8a3d", x + 12, y + 7, 3, 1);
    R("#e9edff", x + 8, y + 20, 6, 6); R("#8f9bc8", x + 8, y + 20, 6, 1); R("#10172b", x + 2, y + 28, 18, 3);
    if (!reduce) { var s = Math.floor(performance.now() / 400) % 3; RA("#ffffff", 0.5, x + 9 + (s % 2), y + 17 - s, 1, 2); }
  }
  function drawCooler(lx) {
    var x = lx + 144, y = 42;
    R("#cfe6ff", x + 3, y, 14, 14); R("#7ec8ff", x + 4, y + 1, 12, 12); R("#e9f6ff", x + 5, y + 2, 3, 8);
    R("#9aa7c7", x + 2, y + 14, 16, 20); R("#c9d2ea", x + 2, y + 14, 16, 2); R("#3b82f6", x + 6, y + 19, 2, 2); R("#ff5a5a", x + 11, y + 19, 2, 2);
    R("#10172b", x + 2, y + 32, 16, 2);
  }
  function drawTable(lx, t) {
    var x = lx + 100, y = 106;
    RA("#000000", 0.28, x - 2, y + 12, 38, 6);
    R("#9a7752", x, y, 34, 4); R("#b48d63", x, y, 34, 1); R("#6b5037", x + 15, y + 4, 4, 9); R("#6b5037", x + 9, y + 12, 16, 2);
    R("#d9dfef", x + 6, y - 4, 4, 5); R("#d9dfef", x + 22, y - 3, 4, 4);
  }
  function drawPlant(x, y, big) {
    var h = big ? 22 : 14;
    R("#8a5a3c", x, y + h - 6, 10, 8); R("#a7714b", x, y + h - 6, 10, 1);
    R("#235f3b", x + 3, y + 2, 4, h - 8); R("#2f7d4f", x, y + 4, 4, 5); R("#2f7d4f", x + 6, y, 4, 6); R("#3a9a62", x + 2, y - 2, 3, 5); R("#2f7d4f", x - 1, y + 9, 4, 4);
    if (big) { R("#3a9a62", x + 5, y + 8, 5, 4); R("#2f7d4f", x + 1, y - 4, 4, 5); }
  }
  function drawCounter(x, y, w) {
    RA("#000000", 0.3, x + 2, y + 20, w - 2, 5);
    R(WOOD_HI, x, y, w, 1); R(WOOD, x, y + 1, w, 8); R(WOOD_FRONT, x, y + 9, w, 12); R(WOOD_DK, x, y + 20, w, 1);
    for (var i = 8; i < w - 8; i += 16) R("#563f2b", x + i, y + 11, 1, 8);
  }
  function drawRack(x, y, leds, t) {
    R("#0d1220", x, y, 28, 52); R("#1b2236", x, y, 28, 2); R("#10172b", x + 2, y + 4, 24, 46);
    for (var i = 0; i < 6; i++) {
      var yy = y + 6 + i * 7;
      R("#1c2540", x + 3, yy, 22, 5); R("#2c3a5e", x + 3, yy, 22, 1);
      var on = i < leds;
      var blink = on && !reduce && Math.floor(t * 4 + i) % 3 === 0;
      R(on ? (blink ? "#d6fff0" : "#39ffb6") : "#1e6b52", x + 5, yy + 2, 2, 2);
      R(on ? "#39ffb6" : "#1b3a30", x + 9, yy + 2, 3, 1);
      R("#0b0f1a", x + 17, yy + 1, 6, 3);
    }
    R("#0b0f1a", x + 3, y + 48, 22, 4);
  }

  // ---- lights: the room is dim; a working desk lights its own corner
  /** Darkness over everything, with a hole of light for each desk in use. Cost: O(lamps), at most ~12. */
  function drawLight(lamps, paused) {
    var lc = lightCv.getContext("2d"), dp = daypart();
    var amb = dp === "night" ? 0.42 : (dp === "dusk" ? 0.3 : 0.16);
    if (paused) amb = Math.min(0.72, amb + 0.18);
    lc.setTransform(1, 0, 0, 1, 0, 0);
    lc.globalCompositeOperation = "source-over"; lc.clearRect(0, 0, lightCv.width, lightCv.height);
    lc.fillStyle = "rgba(5,8,24," + amb + ")"; lc.fillRect(0, 0, lightCv.width, lightCv.height);
    lc.globalCompositeOperation = "destination-out";
    function hole(x, y, r, a) {
      var gr = lc.createRadialGradient(x * S, y * S, 0, x * S, y * S, r * S);
      gr.addColorStop(0, "rgba(0,0,0," + a + ")"); gr.addColorStop(1, "rgba(0,0,0,0)");
      lc.fillStyle = gr; lc.fillRect((x - r) * S, (y - r) * S, r * 2 * S, r * 2 * S);
    }
    Object.keys(L.stations).forEach(function (k) { var s = L.stations[k]; hole(s.x0 + s.w / 2, s.y0 + 60, 96, 0.5); });
    hole(L.stations.lounge.ix + 100, 92 + L.stations.lounge.dy, 90, 0.4);
    lamps.forEach(function (d) { hole(d.x + DW / 2, d.y + 6, 58, 0.85); });
    lc.globalCompositeOperation = "source-over";
    g.drawImage(lightCv, 0, 0);
  }

  // ---- everything that moves
  function stationOfPerson(p) { return L.desks.filter(function (d) { return d.id === p.deskId; })[0]; }

  function makePeople() {
    people = L.desks.map(function (d, i) {
      var spot = L.spots[i % L.spots.length], lk = look(d.role, d.i);
      return { id: d.id, role: d.role, name: d.name, deskId: d.id, look: lk, home: spot.id, x: spot.x, y: spot.y, face: "down", mode: "lounge", path: [], walking: false, at: "spot:" + spot.id, ticket: null, key: null };
    });
  }

  /** Sends a person where they should be: their desk when they have a task, their corner of the break room when not. Cost: O(V + E). */
  function send(p, wantDesk, instant) {
    var dest = wantDesk ? "seat:" + wantDesk : "spot:" + p.home;
    if (p.dest === dest && (p.path.length || p.at === dest)) return;
    p.dest = dest;
    if (instant || reduce) {
      var n = graph.nodes[dest]; p.x = n.x; p.y = n.y; p.path = []; p.at = dest; p.walking = false; arrive(p); return;
    }
    var from = p.at || nearestNode(graph, p.x, p.y);
    p.path = route(graph, from, dest); p.at = null;
    if (!p.path.length && graph.nodes[dest]) { p.path = [{ x: graph.nodes[dest].x, y: graph.nodes[dest].y }]; }
  }
  function arrive(p) {
    p.at = p.dest; p.walking = false;
    if (p.dest.indexOf("seat:") === 0) { p.mode = "seat"; p.face = "up"; }
    else { p.mode = "lounge"; var sp = L.spots[parseInt(p.dest.slice(5), 10)]; p.face = sp.kind === "coffee" || sp.kind === "cooler" ? "up" : "down"; }
  }
  /** Moves a person along their path. Cost: O(points passed this frame). */
  function walk(p, dt) {
    var left = 38 * dt;
    while (p.path.length && left > 0) {
      var tg = p.path[0], dx = tg.x - p.x, dy = tg.y - p.y, d = Math.hypot(dx, dy);
      if (Math.abs(dx) > Math.abs(dy)) p.face = dx > 0 ? "right" : "left"; else if (d > 0) p.face = dy > 0 ? "down" : "up";
      p.mode = "walk"; p.walking = true;
      if (d <= left) { p.x = tg.x; p.y = tg.y; left -= d; p.path.shift(); }
      else { p.x += dx / d * left; p.y += dy / d * left; left = 0; }
    }
    if (!p.path.length && p.mode === "walk") arrive(p);
  }

  function anchorOf(z) { return L.anchor[z] || L.anchor.door; }
  /** A folder that travels from one place to another in a short arc. Cost: O(1). */
  function fly(from, to, level, t) {
    var a = anchorOf(from), b = anchorOf(to);
    flights.push({ x0: a.x, y0: a.y - 6, x1: b.x, y1: b.y - 6, t0: t, dur: reduce ? 0.01 : 1.4, level: level || 1 });
  }
  function confetti(a, t) {
    if (reduce) return;
    for (var i = 0; i < 34; i++) parts.push({ x: a.x, y: a.y - 10, vx: (rnd(i + t) - 0.5) * 70, vy: -30 - rnd(i * 3 + t) * 60, t0: t, life: 1.6 + rnd(i * 7) * 0.8, c: ["#ffb800", "#39ffb6", "#ff7ab6", "#5b9bf0", "#ffffff"][i % 5] });
  }
  function smoke(a, t, color) {
    if (reduce) return;
    for (var i = 0; i < 10; i++) parts.push({ x: a.x + rnd(i) * 14 - 4, y: a.y - 20, vx: (rnd(i * 5) - 0.5) * 8, vy: -14 - rnd(i * 2) * 10, t0: t + i * 0.08, life: 1.4, c: color || "#8f9bc8", puff: 1 });
  }

  // ---- drawing the whole room
  /** One picture of the room. Cost: O(P + D + F + K), P people (at most 9), D desks (at most 9), F folders in flight and K particles, all small and bounded. */
  function draw(t) {
    g = ctx; ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.drawImage(statCv, 0, 0);
    hits = [];
    var items = [], busyDesk = {}, lamps = [];
    var paused = data && data.paused;
    people.forEach(function (p) { if (p.mode === "seat" && p.ticket) busyDesk[p.deskId] = p; });
    L.desks.forEach(function (d) {
      var p = busyDesk[d.id], b = p && p.busy;
      if (b) lamps.push(d);
      items.push({ by: d.y + 16, f: function () { drawDesk(d, b ? { level: b.level } : null, t); } });
      hits.push({ x: d.x, y: d.y - 14, w: DW, h: 34, d: d });
    });
    // furniture of the room
    var st = L.stations, a = L.anchorD;
    function sh(k, by, f) { var dy = st[k].dy; items.push({ by: by + dy, f: function () { OY = dy; f(); OY = 0; } }); }
    var counts = stackCounts(Object.keys(tickets).map(function (k) { return tickets[k]; }), attendedIds());
    sh("inbox", 80, function () { drawCounter(st.inbox.ix + 14, 56, 100); drawStack(a.inbox, counts.inbox.n, counts.inbox.level, t); });
    sh("triage", 114, function () { R("#5a4630", a.triage.x - 10, a.triage.y - 4, 24, 16); R("#7a6044", a.triage.x - 10, a.triage.y - 4, 24, 2); drawStack({ x: a.triage.x + 2, y: a.triage.y - 4 }, counts.triage.n, counts.triage.level, t); });
    sh("you", 100, function () {
      var x = st.you.ix + 34, y = 64, need = counts.you.n;
      RA("#000000", 0.3, x + 2, y + 21, 78, 5);
      R(WOOD_DK, x + 3, y + 14, 4, 8); R(WOOD_DK, x + 69, y + 14, 4, 8);
      R(WOOD_HI, x, y, 76, 1); R("#b88f5c", x, y + 1, 76, 12); R(WOOD_FRONT, x, y + 13, 76, 5); R(WOOD_DK, x, y + 17, 76, 1);
      R("#0b0f1a", x + 8, y - 12, 22, 14); R("#0f1626", x + 10, y - 10, 18, 10); R("#0b0f1a", x + 38, y - 12, 22, 14); R(need ? "#3a2c08" : "#0f1626", x + 40, y - 10, 18, 10);
      if (need) { for (var i = 0; i < 4; i++) RA("#ffb800", 0.8, x + 41, y - 9 + i * 2, 6 + (i * 5) % 9, 1); }
      R("#2c3448", x + 20, y + 6, 22, 4);
      drawStack({ x: a.you.x + 22, y: a.you.y + 4 }, need, counts.you.level, t);
      // the bell
      var ring = need && !reduce ? Math.sin(t * 9) * 1.2 : 0;
      R("#ffd36a", x + 62 + ring, y - 5, 7, 5); R("#b88a1c", x + 61 + ring, y, 9, 1); R("#ffd36a", x + 65, y - 8, 1, 3);
      if (need && !reduce && Math.floor(t * 2) % 2) { RA("#ffb800", 0.5, x + 58, y - 10, 15, 2); }
      R("#2a3452", x + 28, y + 24, 14, 9); R("#3c4a70", x + 28, y + 24, 14, 1); R("#1c2540", x + 33, y + 33, 4, 3);
    });
    sh("develop", 246, function () { R("#5a4630", a.develop.x - 10, a.develop.y - 4, 24, 16); R("#7a6044", a.develop.x - 10, a.develop.y - 4, 24, 2); drawStack({ x: a.develop.x + 2, y: a.develop.y - 4 }, counts.develop.n, counts.develop.level, t); });
    sh("ci", 230, function () { drawRack(st.ci.ix + 18, 176, counts.ci.n, t); drawRack(st.ci.ix + 52, 176, Math.max(0, counts.ci.n - 6), t); RA("#000000", 0.3, st.ci.ix + 14, 228, 70, 4); });
    sh("ci", 262, function () {
      var x = st.ci.ix + 54, y = 244;
      R("#2a3452", x, y, 78, 6); R("#3c4a70", x, y, 78, 1); R("#10172b", x + 2, y + 6, 74, 4);
      for (var i = 0; i < 6; i++) { var on = i < counts.ci.n; R("#0b0f1a", x + 3 + i * 12, y - 12, 8, 12); R(on ? "#39ffb6" : "#1b3a30", x + 4 + i * 12, y - 11, 6, 10); if (on) RA("#39ffb6", 0.4, x + 2 + i * 12, y - 13, 10, 14); }
    });
    sh("review", 246, function () { R("#5a4630", a.review.x - 10, a.review.y - 4, 24, 16); R("#7a6044", a.review.x - 10, a.review.y - 4, 24, 2); drawStack({ x: a.review.x + 2, y: a.review.y - 4 }, counts.review.n, counts.review.level, t); });
    sh("runner", 246, function () { R("#5a4630", a.runner.x - 10, a.runner.y - 4, 24, 16); R("#7a6044", a.runner.x - 10, a.runner.y - 4, 24, 2); drawStack({ x: a.runner.x + 2, y: a.runner.y - 4 }, counts.runner.n, counts.runner.level, t); });
    sh("runner", 254, function () {
      // a pallet of boxes: one for each merge of the day, at most twelve
      var m = Math.min(12, (data && data.merged_24h) || 0), px = a.done.x - 24, py = 248;
      R("#7a6044", px, py + 4, 48, 5); R("#5a4630", px, py + 8, 48, 2);
      for (var i = 0; i < m; i++) { var cx = px + 2 + (i % 4) * 11, cy = py - Math.floor(i / 4) * 9 - 4; R("#c9a36b", cx, cy, 10, 8); R("#e0bf86", cx, cy, 10, 1); R("#8a6a3a", cx + 4, cy, 2, 8); }
    });
    var lg = st.lounge.ix;
    sh("lounge", 76, function () { drawSofa(lg); });
    sh("lounge", 74, function () { drawCoffee(lg); drawCooler(lg); });
    sh("lounge", 122, function () { drawTable(lg, t); });
    sh("lounge", 150, function () { drawPlant(lg + 184, 126, true); });
    sh("inbox", 120, function () { drawPlant(st.inbox.ix + 106, 98, true); });
    sh("you", 120, function () { drawPlant(st.you.ix + 168 - 18, 104, false); });
    sh("ci", 250, function () { drawPlant(st.ci.ix + 136 - 16, 232, false); });
    sh("runner", 250, function () { drawPlant(st.runner.ix + 216 - 16, 190, true); });
    // people, and the chair of anybody who is not at a desk
    L.desks.forEach(function (d) { if (!busyDesk[d.id] || busyDesk[d.id].mode !== "seat") items.push({ by: d.seat.y + 1, f: function () { drawEmptyChair(d); } }); });
    people.forEach(function (p) {
      var seated = p.mode === "seat";
      var sp = !seated && p.mode === "lounge" ? L.spots[parseInt((p.at || "spot:0").slice(5), 10)] : null;
      if (seated) {
        items.push({ by: p.y + 2, f: function () { drawSeated(p, t, !!p.busy); if (p.busy) { var d = stationOfPerson(p); bubble(d.x + DW + 1, d.y - 17, iconFor(p.busy.doing && p.busy.doing.tool, p.busy.doing && p.busy.doing.kind), t); } } });
        hits.push({ x: p.x - 8, y: p.y - 26, w: 16, h: 26, p: p });
      } else if (sp && sp.kind === "sofa") {
        items.push({ by: sp.y + 14, f: function () { drawSitter(p.x, p.y + 4, p.look); } });
        hits.push({ x: p.x - 8, y: p.y - 22, w: 16, h: 28, p: p });
      } else {
        var idleAnim = null;
        if (sp && (sp.kind === "coffee") && !reduce && Math.floor(t / 3 + p.home) % 3 === 0) idleAnim = "sip";
        var step = p.walking && !reduce ? Math.floor(t * 7) % 4 : 0;
        items.push({ by: p.y, f: function () {
          drawStanding(p.x, p.y, p.look, p.face, step, idleAnim);
          if (paused && !p.walking) { var z = reduce ? 1 : 1 + Math.floor(t * 1.5) % 3; for (var k = 0; k < z; k++) R("#cfd8ff", p.x + 6 + k * 3, p.y - 28 - k * 3, 2 + k, 1 + (k > 0 ? 1 : 0)); }
          else if (sp && !p.walking && (sp.kind === "table") && !reduce && Math.floor(t * 1.3 + p.home) % 3 === 0) { for (var q = 0; q < 3; q++) R("#cfd8ff", p.x + 5 + q * 3, p.y - 30, 2, 2); }
        } });
        hits.push({ x: p.x - 8, y: p.y - 26, w: 16, h: 28, p: p });
      }
    });
    items.sort(function (u, v) { return u.by - v.by; });
    items.forEach(function (it) { it.f(); });
    // folders on their way
    flights = flights.filter(function (f) { return t - f.t0 < f.dur; });
    flights.forEach(function (f) {
      var k = Math.min(1, (t - f.t0) / f.dur), e = k < 0.5 ? 2 * k * k : 1 - Math.pow(-2 * k + 2, 2) / 2;
      var x = f.x0 + (f.x1 - f.x0) * e, y = f.y0 + (f.y1 - f.y0) * e - Math.sin(k * Math.PI) * 26;
      R("#0b1020", x - 6, y - 4, 13, 9); R("#e2e7f4", x - 5, y - 3, 11, 7); R(LEVEL_COLOR[f.level || 1], x - 5, y - 3, 5, 2); R("#aab3cc", x - 3, y + 1, 7, 1);
    });
    parts = parts.filter(function (q) { return t - q.t0 < q.life; });
    parts.forEach(function (q) {
      var k = t - q.t0; if (k < 0) return;
      var x = q.x + q.vx * k, y = q.y + q.vy * k + (q.puff ? 0 : 60 * k * k), a = 1 - k / q.life;
      RA(q.c, Math.max(0, a), x, y, q.puff ? 3 + k * 3 : 2, q.puff ? 3 + k * 3 : 2);
    });
    // the clock on the wall
    var cx = L.clockX, cy = 17, now = new Date();
    R("#0d1424", cx - 10, cy - 10, 20, 20); R("#e9edff", cx - 8, cy - 8, 16, 16); R("#10172b", cx - 7, cy - 7, 14, 14); R("#e9edff", cx - 6, cy - 6, 12, 12);
    var mn = now.getMinutes() / 60 * 2 * Math.PI, hr = ((now.getHours() % 12) + now.getMinutes() / 60) / 12 * 2 * Math.PI;
    line("#10172b", cx, cy, cx + Math.round(Math.sin(mn) * 5), cy - Math.round(Math.cos(mn) * 5));
    line("#ff5a5a", cx, cy, cx + Math.round(Math.sin(hr) * 3), cy - Math.round(Math.cos(hr) * 3));
    drawLight(lamps, paused);
    // the sign for the merges (a stamp is a DOM element so its letters stay sharp)
  }

  function attendedIds() {
    var o = {};
    people.forEach(function (p) { if (p.busy && p.busy.ticket != null) o[p.busy.ticket] = 1; });
    return o;
  }

  // ---- the page around the room
  function el(tag, cls, text) { var e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; }
  function pct(v, total) { return (v / total * 100).toFixed(3) + "%"; }

  /** The signs over each part of the office. Cost: O(parts) = O(1). */
  function buildSigns() {
    zonesEl.textContent = "";
    signs = {};
    Object.keys(L.stations).forEach(function (k) {
      var s = L.stations[k], e = el("div", "ozone"), dot = el("i"), tx = el("span", null, ZONE_LABEL[k]);
      dot.style.background = ZONE_COLOR[k];
      e.appendChild(dot); e.appendChild(tx);
      e.style.left = pct(s.x0 + 6, W); e.style.top = pct(s.y0 + WALKOFF - 24, H);
      zonesEl.appendChild(e);
      signs[k] = e;
      if (k !== "lounge" && k !== "ci") { var c = el("span", "ocount"); c.hidden = true; zonesEl.appendChild(c); chips[k] = c; }
    });
    var shipped = el("span", "ocount ogreen"); shipped.hidden = true; zonesEl.appendChild(shipped); chips.done = shipped;
    var ci = el("span", "ocount ogreen"); ci.hidden = true; zonesEl.appendChild(ci); chips.ci = ci;
  }
  function placeChips(counts) {
    Object.keys(chips).forEach(function (k) {
      var c = chips[k], a = L.anchor[k], n = k === "done" ? ((data && data.merged_24h) || 0) : (counts[k] ? counts[k].n : 0);
      if (!a || !n) { c.hidden = true; return; }
      c.hidden = false; c.textContent = k === "done" ? n + " merged · 24 h" : (k === "ci" ? n + " in CI" : "×" + n);
      var ax, ay;
      if (k === "ci") { ax = L.stations.ci.ix + 56; ay = 253 + L.stations.ci.dy; }
      else if (k === "done") { ax = a.x - 58; ay = a.y - 50; }
      else { ax = a.x + 10; ay = a.y - 18; }
      c.style.left = pct(ax, W); c.style.top = pct(ay, H);
      c.setAttribute("data-zone", k);
    });
  }

  /** A card above each desk in use: who, on what, for how long and what they are doing. Cost: O(D) per call. */
  function renderCards() {
    var now = Date.now() / 1000, seen = {};
    people.forEach(function (p) {
      if (!p.busy) return;
      var d = stationOfPerson(p), b = p.busy, c = cards[p.id];
      if (!c) {
        c = { root: el("div", "ocard"), head: el("div", "och"), who: el("b"), time: el("span", "oct"), ref: el("div", "ocref"), doing: el("div", "ocdo") };
        c.head.appendChild(c.who); c.head.appendChild(c.time);
        c.root.appendChild(c.head); c.root.appendChild(c.ref); c.root.appendChild(c.doing);
        cardsEl.appendChild(c.root); cards[p.id] = c;
      }
      seen[p.id] = 1;
      c.root.hidden = false;
      c.root.style.left = pct(d.x + DW / 2, W); c.root.style.top = pct(d.y - 18, H);
      c.root.style.setProperty("--role", ROLE[p.role].color);
      c.who.textContent = p.name;
      var secs = b.secs != null ? b.secs + (now - fetchedAt) : null;
      c.time.textContent = secs != null ? clock(secs) : "";
      c.ref.textContent = refOf(b);
      var dg = b.doing;
      c.doing.textContent = dg ? doingText(dg) : (b.kind === "pull_review" ? "Reviewing a pull request" : (STATE_LABEL[b.state] || "Working"));
      c.root.setAttribute("data-level", b.level || "");
    });
    Object.keys(cards).forEach(function (k) { if (!seen[k]) cards[k].root.hidden = true; });
  }

  var fsBtn = el("button", "ofs", "Full screen");
  fsBtn.type = "button";
  fsBtn.addEventListener("click", function () {
    if (document.fullscreenElement) document.exitFullscreen();
    else if (wrapEl.requestFullscreen) wrapEl.requestFullscreen().catch(function () { /* refused */ });
  });
  document.addEventListener("fullscreenchange", function () { fsBtn.textContent = document.fullscreenElement ? "Exit full screen" : "Full screen"; });

  function renderStrip(counts) {
    var working = people.filter(function (p) { return p.busy; }).length;
    var waiting = 0; ["inbox", "triage", "develop", "review", "runner"].forEach(function (z) { waiting += counts[z].n; });
    stripEl.textContent = "";
    function item(color, n, label, strong) { var s = el("span", "oitem" + (strong ? " strong" : "")), i = el("i"), b = el("b", null, String(n)); i.style.background = color; s.appendChild(i); s.appendChild(b); s.appendChild(document.createTextNode(" " + label)); stripEl.appendChild(s); }
    item("#39ffb6", working, working === 1 ? "agent working" : "agents working", working > 0);
    item("#ffb800", counts.you.n, "need you", counts.you.n > 0);
    item("#5b9bf0", waiting, "waiting", false);
    item("#2ee6a8", (data && data.merged_24h) || 0, "merged in 24 h", false);
    if (data && data.paused) { var p = el("span", "oitem opaused", "PAUSED: nobody is given work"); stripEl.appendChild(p); }
    else if (!working) { stripEl.appendChild(el("span", "oitem omuted", "Everyone is on a break.")); }
    stripEl.appendChild(fsBtn);
  }

  var srSig = "";
  /** The list for screen readers, rewritten only when it says something new (a live region announces every rewrite). Cost: O(P). */
  function renderSr() {
    var lines = [];
    people.forEach(function (p) {
      if (!p.busy) return;
      var b = p.busy, dg = b.doing;
      lines.push(p.name + ", " + ROLE[p.role].title + ", works on " + refOf(b) + (dg ? ": " + doingText(dg) : ""));
    });
    if (!lines.length) lines.push("Nobody is working right now.");
    var sig = lines.join("\n");
    if (sig === srSig) return;
    srSig = sig; srEl.textContent = "";
    lines.forEach(function (t) { srEl.appendChild(el("li", null, t)); });
  }

  function showTip(h, mx, my) {
    var p = h.p, d = h.d && h.d.id ? h.d : (p ? stationOfPerson(p) : null);
    var person = p || people.filter(function (q) { return q.deskId === (d && d.id); })[0];
    tipEl.textContent = "";
    if (person) {
      var b = person.busy;
      tipEl.appendChild(el("b", null, person.name + " · " + ROLE[person.role].title + " (AI)"));
      if (b) {
        tipEl.appendChild(el("div", null, refOf(b) + "  " + (b.title || "")));
        tipEl.appendChild(el("div", "omu", (STATE_LABEL[b.state] || b.state || "") + (b.level ? " · level " + b.level : "") + (b.secs != null ? " · " + clock(b.secs + (Date.now() / 1000 - fetchedAt)) : "")));
        (b.lines || []).forEach(function (ln) { tipEl.appendChild(el("div", "oln", doingText(ln))); });
      } else { tipEl.appendChild(el("div", "omu", "On a break. Waiting for work.")); }
    }
    tipEl.hidden = false;
    var bw = stage.clientWidth, bh = stage.clientHeight, th = tipEl.offsetHeight;
    var x = Math.min(mx + 14, bw - tipEl.offsetWidth - 6), y = my + 16;
    if (y + th > bh - 6) y = Math.max(6, my - th - 12);          // no room below the pointer: show it above
    tipEl.style.left = Math.max(6, x) + "px"; tipEl.style.top = y + "px";
  }

  function logical(e) {
    var r = cv.getBoundingClientRect();
    return { x: (e.clientX - r.left) / r.width * W, y: (e.clientY - r.top) / r.height * H, px: e.clientX - r.left, py: e.clientY - r.top };
  }
  function hitAt(pt) {
    for (var i = hits.length - 1; i >= 0; i--) { var h = hits[i]; if (pt.x >= h.x && pt.x <= h.x + h.w && pt.y >= h.y && pt.y <= h.y + h.h) return h; }
    return null;
  }
  cv.addEventListener("pointermove", function (e) {
    var pt = logical(e), h = hitAt(pt);
    cv.style.cursor = h && ((h.p && h.p.busy) || (h.d)) ? "pointer" : "default";
    if (h) showTip(h, pt.px, pt.py); else tipEl.hidden = true;
  });
  cv.addEventListener("pointerleave", function () { tipEl.hidden = true; });
  cv.addEventListener("click", function (e) {
    var h = hitAt(logical(e)); if (!h) return;
    var person = h.p || people.filter(function (q) { return q.deskId === (h.d && h.d.id); })[0];
    var b = person && person.busy;
    if (b && b.ticket != null) location.href = "/tickets/" + encodeURIComponent(b.ticket);
    else if (b && b.kind === "pull_review") location.href = "/pulls";
  });

  // ---- data
  /** Takes in a new picture of the work: who sits where, which folders travel, what is waiting. Cost: O(A + P). */
  function onData(d, t, instant) {
    var first = !data;
    if (first || (d.desks && d.desks.develop !== L.devDesks)) {
      setLayout(d.desks && d.desks.develop, L.mode); resize();
    }
    data = d; fetchedAt = Date.now() / 1000;
    var next = {};
    d.tickets.forEach(function (x) { next[x.id] = x; });
    var prev = first ? null : tickets;
    flightsFor(prev, next).forEach(function (f) { fly(f.from, f.to, f.level, t); });
    if (prev) {
      Object.keys(next).forEach(function (id) {
        var p0 = prev[id], n0 = next[id];
        if (p0 && p0.state === "ci_running" && (n0.state === "developing" || n0.state === "failed")) smoke({ x: L.stations.ci.ix + 40, y: 216 + L.stations.ci.dy }, t, "#ff7a8f");
      });
    }
    // a ticket that merged leaves the pipeline: the clerk stamps it
    if (prev) {
      d.merged.forEach(function (m) {
        if (prev[m.id] && !next[m.id] && m.secs < 60 && !fly.seen[m.id]) {
          fly.seen[m.id] = 1; fly(zoneOf(prev[m.id].state) || "runner", "done", m.level, t); setTimeout(function () { celebrate(m, performance.now() / 1000); }, 1300);
        }
      });
    }
    tickets = next;
    var asg = assignSeats(L.desks, d.busy, seatOf);
    seatOf = asg.seatOf;
    var byDesk = {};
    d.busy.forEach(function (b) { var dk = seatOf[keyOf(b)]; if (dk) byDesk[dk] = b; });
    people.forEach(function (p) {
      var b = byDesk[p.deskId] || null;
      p.busy = b; p.ticket = b ? (b.ticket != null ? b.ticket : b.pull) : null;
      send(p, b ? p.deskId : null, first || instant);
    });
    var counts = stackCounts(d.tickets, attendedIds());
    placeChips(counts); renderStrip(counts); renderSr(); renderCards();
  }
  fly.seen = {};

  function celebrate(m, t) {
    confetti(L.anchor.done, t);
    var s = document.getElementById("ostamp");
    if (!s) { s = el("div", "ostamp", "MERGED"); s.id = "ostamp"; stage.appendChild(s); }
    s.style.left = pct(L.anchor.done.x - 30, W); s.style.top = pct(L.anchor.done.y - 38, H);
    s.classList.remove("go"); void s.offsetWidth; s.classList.add("go");
  }

  function poll() {
    if (!active) return;
    if (document.hidden) { timer = setTimeout(poll, 2000); return; }
    fetch("/map/office", { credentials: "same-origin" }).then(function (r) {
      if (r.redirected || r.status === 401 || r.status === 303) { location.reload(); return null; }
      return r.ok ? r.json() : null;
    }).then(function (d) { stage.classList.toggle("ooff", !d); if (d && active) onData(d, performance.now() / 1000); timer = setTimeout(poll, 2000); })
      .catch(function () { stage.classList.add("ooff"); timer = setTimeout(poll, 5000); });
  }

  // ---- size and loop
  /** Builds the room again, for this many developer desks and this shape; everybody goes back to the break room until the next picture. Cost: O(D + V). */
  function setLayout(dev, mode) {
    L = layoutFor(dev, mode); graph = buildGraph(L); W = L.w; H = L.h;
    makePeople(); buildSigns(); seatOf = {};
    Object.keys(cards).forEach(function (k) { cards[k].root.remove(); }); cards = {};
    stage.style.setProperty("--ow", String(W)); stage.style.setProperty("--oh", String(H));
  }
  function resize() {
    var css = Math.max(320, stage.clientWidth || wrapEl.clientWidth || 640);
    var want = css < 560 ? "tall" : "wide";
    if (want !== L.mode) { setLayout(L.devDesks, want); if (data) onData(data, performance.now() / 1000, true); }
    DPR = Math.min(window.devicePixelRatio || 1, 2);
    S = css * DPR / W;
    var cw = Math.round(W * S), chh = Math.round(H * S);
    [cv, statCv, lightCv].forEach(function (c) { c.width = cw; c.height = chh; });
    cv.style.height = Math.round(css * H / W) + "px";
    drawStatic();
  }

  function loop(ts) {
    raf = requestAnimationFrame(loop);
    var t = ts / 1000, gap = reduce ? 0.5 : 0.062;
    if (t - lastDraw < gap) return;
    var dt = Math.min(0.2, t - lastTs); lastTs = t; lastDraw = t;
    people.forEach(function (p) { if (p.path.length) walk(p, dt); });
    draw(t);
  }
  function tickCards() { if (active) renderCards(); }

  function start() {
    if (active) return;
    active = true; lastTs = performance.now() / 1000; lastDraw = 0;
    if (!people.length) { makePeople(); buildSigns(); }
    resize(); poll();
    raf = requestAnimationFrame(loop);
    ticker = setInterval(tickCards, 1000);
  }
  function stop() {
    active = false; cancelAnimationFrame(raf); clearTimeout(timer); clearInterval(ticker); tipEl.hidden = true;
  }
  if (window.ResizeObserver) new ResizeObserver(function () { if (active) resize(); }).observe(stage);
  else window.addEventListener("resize", function () { if (active) resize(); });

  // ---- the switch between the galaxy and the office
  var galaxy = [document.querySelector(".mapwrap"), document.getElementById("hint-galaxy")];
  var modes = document.getElementById("mapmodes"), officeHint = document.getElementById("hint-office");
  var buttons = document.querySelectorAll("[data-map-view]");
  function setView(v, keep) {
    var on = v === "office";
    galaxy.forEach(function (e) { if (e) e.hidden = on; });
    if (modes) modes.hidden = on;
    var shl = document.getElementById("mapshape-l"); if (shl) shl.style.display = on ? "none" : "";
    wrapEl.hidden = !on; if (officeHint) officeHint.hidden = !on;
    buttons.forEach(function (b) { b.setAttribute("aria-pressed", b.getAttribute("data-map-view") === v ? "true" : "false"); });
    try { if (!keep) localStorage.setItem("tasklane.mapview", v); } catch (e) { /* private mode */ }
    try { var u = new URL(location.href); if (on) u.searchParams.set("view", "office"); else u.searchParams.delete("view"); history.replaceState(null, "", u); } catch (e) { /* old browser */ }
    document.dispatchEvent(new CustomEvent("tasklane:view", { detail: v }));
    if (on) start(); else stop();
  }
  try { applyLook(localStorage.getItem("tasklane.maplook") || "calm"); } catch (e) { /* private mode */ }
  document.addEventListener("tasklane:look", function (e) { applyLook(e.detail); if (active) resize(); });
  buttons.forEach(function (b) { b.addEventListener("click", function () { setView(b.getAttribute("data-map-view")); }); });
  var want = "galaxy";
  try { want = new URLSearchParams(location.search).get("view") || localStorage.getItem("tasklane.mapview") || "galaxy"; } catch (e) { /* ignore */ }
  setView(want === "office" ? "office" : "galaxy", true);
})(typeof window !== "undefined" ? window : this);
