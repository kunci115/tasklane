/* tasklane live map, office view: the AI agents at their desks.
   Canvas for the room, the DOM for every word (cards, signs, tooltips), no libraries. All text from the
   server is written with textContent. What carries meaning (who sits, who waits, what lies on a tray, what a
   card says) comes from /map/office; the rest of the motion (blinking, breathing, the clock) is decoration.
   The logic that needs no browser is exported for `node --test assets/office.test.js`. */
(function (root) {
  "use strict";

  // ------------------------------------------------------------------ tables
  var W = 640, H = 288;                     // the room, in logical pixels; the canvas scales it to the page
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
  var HAIR = ["#16161d", "#2f2118", "#5b3a1e", "#b98a45", "#7d828f", "#7c2d2d"];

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
      skin: SKIN[h % 5], hair: HAIR[(h >>> 3) % 6], style: (h >>> 6) % 3,
      acc: role === "triage" || role === "runner" ? 2 : (role === "review" ? 1 : (h >>> 9) % 2),
      shirt: ROLE[role].color
    };
  }

  // the room: two rows of stations, a lane to walk along beneath each row
  var ROWA = 32, ROWB = 158, DESKA = 60, DESKB = 190, WALKA = 132, WALKB = 262, DW = 40, PITCH = 64;

  /** Where everything stands, for this many developer desks (one or two). Cost: O(D) in the number of desks (at most 8). */
  function layoutFor(devDesks) {
    var n = Math.max(1, Math.min(2, (devDesks | 0) || 2));
    var st = {}, x = 0;
    [["inbox", 120], ["triage", 152], ["you", 168], ["lounge", 200]].forEach(function (r) { st[r[0]] = { key: r[0], x0: x, w: r[1], y0: ROWA, row: "A" }; x += r[1]; });
    x = 0;
    [["develop", 136], ["ci", 136], ["review", 152], ["runner", 216]].forEach(function (r) { st[r[0]] = { key: r[0], x0: x, w: r[1], y0: ROWB, row: "B" }; x += r[1]; });
    var desks = [];
    function row(role, count, y, walkY) {
      for (var i = 0; i < count; i++) {
        var dx = st[role].x0 + 12 + i * PITCH;
        desks.push({ id: role + i, role: role, i: i, name: NAMES[role][i], x: dx, y: y, w: DW, walkY: walkY, station: role,
          seat: { x: dx + DW / 2, y: y + 21 } });
      }
    }
    row("triage", 2, DESKA, WALKA);
    row("develop", n, DESKB, WALKB);
    row("review", 2, DESKB, WALKB);
    row("runner", 2, DESKB, WALKB);
    var lx = st.lounge.x0;
    var spots = [
      { id: 0, x: lx + 26, y: 80, kind: "sofa" }, { id: 1, x: lx + 46, y: 80, kind: "sofa" }, { id: 2, x: lx + 66, y: 80, kind: "sofa" },
      { id: 3, x: lx + 122, y: 78, kind: "coffee" }, { id: 4, x: lx + 153, y: 78, kind: "cooler" },
      { id: 5, x: lx + 92, y: 124, kind: "table" }, { id: 6, x: lx + 144, y: 124, kind: "table" }, { id: 7, x: lx + 176, y: 112, kind: "window" }
    ];
    var anchor = {
      inbox: { x: st.inbox.x0 + 64, y: 64 }, triage: { x: st.triage.x0 + st.triage.w - 22, y: 100 }, you: { x: st.you.x0 + 70, y: 76 },
      develop: { x: st.develop.x0 + st.develop.w - 22, y: 240 }, ci: { x: st.ci.x0 + 66, y: 206 }, review: { x: st.review.x0 + st.review.w - 22, y: 240 },
      runner: { x: st.runner.x0 + 138, y: 240 }, done: { x: st.runner.x0 + 180, y: 248 }, door: { x: -10, y: 110 }
    };
    return { w: W, h: H, stations: st, desks: desks, spots: spots, anchor: anchor, devDesks: n };
  }

  /** The lanes people walk along, as nodes and links. Cost: O(V log V), V at most ~70 nodes. */
  function buildGraph(L) {
    var nodes = {}, edges = {};
    function node(id, x, y) { nodes[id] = { x: x, y: y }; edges[id] = edges[id] || []; return id; }
    function link(a, b) { edges[a].push(b); edges[b].push(a); }
    var lanes = { A: [], B: [] }, laneY = { A: WALKA, B: WALKB };
    function onLane(row, x) {
      var id = row + ":" + Math.round(x);
      if (!nodes[id]) { node(id, Math.round(x), laneY[row]); lanes[row].push(id); }
      return id;
    }
    ["A", "B"].forEach(function (r) { onLane(r, 6); onLane(r, 634); });
    // vertical aisles at the boundaries of the bottom row
    var s = L.stations, aisles = [s.ci.x0, s.review.x0, s.runner.x0];
    aisles.forEach(function (x) { link(onLane("A", x), onLane("B", x)); });
    L.desks.forEach(function (d) {
      var lane = onLane(d.walkY === WALKA ? "A" : "B", d.seat.x), sid = node("seat:" + d.id, d.seat.x, d.seat.y);
      link(lane, sid);
    });
    // the break room: a lane of its own, joined to the lane below the top row
    var lx = s.lounge.x0, ly = 92;
    var join = onLane("A", lx + 76), lane0 = node("L:join", lx + 76, ly);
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
    ["A", "B"].forEach(function (r) {
      lanes[r].sort(function (a, b) { return nodes[a].x - nodes[b].x; });
      for (var j = 1; j < lanes[r].length; j++) link(lanes[r][j - 1], lanes[r][j]);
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
  var L = layoutFor(2), graph = buildGraph(L);
  var people = [], hits = [], flights = [], parts = [], pulses = [];
  var data = null, tickets = {}, seatOf = {}, fetchedAt = 0, active = false, raf = 0, timer = 0, ticker = 0, lastDraw = 0, lastTs = 0, hoverKey = null;
  var cards = {}, chips = {}, signs = {};
  var stamp = { until: 0 };

  /** Fills a rectangle, snapped to whole device pixels so edges stay sharp at any size. Cost: O(1). */
  function R(c, x, y, w, h) {
    var x0 = Math.round(x * S), y0 = Math.round(y * S), x1 = Math.round((x + w) * S), y1 = Math.round((y + h) * S);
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
  function daypart() { var h = new Date().getHours(); return h < 6 || h >= 19 ? "night" : (h < 8 || h >= 17 ? "dusk" : "day"); }

  // ---- the fixed part of the room, drawn once per size
  /** Floor, walls, windows, carpets and low walls. Cost: O(room area / tile) = O(1) for a fixed room. */
  function drawStatic() {
    var sctx = statCv.getContext("2d"); g = sctx;
    sctx.clearRect(0, 0, statCv.width, statCv.height);
    R("#161f38", 0, 0, W, H);
    for (var ty = 2; ty < H / 16; ty++) for (var tx = 0; tx < W / 16; tx++) { if ((tx + ty) % 2) RA("#ffffff", 0.025, tx * 16, ty * 16, 16, 16); }
    // the wall along the top
    R("#1d2742", 0, 0, W, 32); R("#26335a", 0, 0, W, 2); R("#10172b", 0, 29, W, 3); R("#33415f", 0, 28, W, 1);
    var dp = daypart();
    for (var wi = 0; wi < 7; wi++) {
      var wx = 14 + wi * 90;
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
      var s = L.stations[k], h = s.row === "A" ? 120 : 124, y0 = s.row === "A" ? 36 : 160;
      RA(ZONE_COLOR[k], 0.11, s.x0 + 3, y0, s.w - 6, h);
      RA(ZONE_COLOR[k], 0.3, s.x0 + 3, y0, s.w - 6, 1); RA(ZONE_COLOR[k], 0.3, s.x0 + 3, y0 + h - 1, s.w - 6, 1);
      RA(ZONE_COLOR[k], 0.3, s.x0 + 3, y0, 1, h); RA(ZONE_COLOR[k], 0.3, s.x0 + s.w - 4, y0, 1, h);
    });
    // the lanes between
    RA("#000000", 0.16, 0, WALKA - 10, W, 22); RA("#000000", 0.16, 0, WALKB - 10, W, 22);
    for (var lx = 4; lx < W; lx += 14) { RA("#ffffff", 0.07, lx, WALKA + 1, 6, 1); RA("#ffffff", 0.07, lx, WALKB + 1, 6, 1); }
    // glass round the office of the person who approves
    var y = L.stations.you;
    RA("#9fd8ff", 0.35, y.x0 + 3, 36, 1, 120); RA("#9fd8ff", 0.35, y.x0 + y.w - 4, 36, 1, 120);
    RA("#9fd8ff", 0.2, y.x0 + 3, 155, 52, 1); RA("#9fd8ff", 0.2, y.x0 + y.w - 56, 155, 52, 1);
    // a low wall between the rows, with gaps where people cross
    var gaps = [L.stations.ci.x0, L.stations.review.x0, L.stations.runner.x0];
    for (var gx = 0; gx < W; gx += 4) {
      if (gaps.some(function (a) { return Math.abs(a - gx) < 14; })) continue;
      R("#222d4d", gx, 156, 4, 4); R("#2f3d63", gx, 156, 4, 1);
    }
    // the door that new tickets come in through
    R("#0d1424", 0, 92, 9, 36); R("#2a3452", 1, 94, 7, 32); R("#3c4a70", 1, 94, 7, 1); R("#ffb800", 6, 110, 1, 2); RA("#ffffff", 0.06, 0, 128, 14, 2);
    // inbox: pigeonholes on the wall
    var ib = L.stations.inbox;
    R("#10172b", ib.x0 + 10, 8, 100, 20);
    for (var cx = 0; cx < 8; cx++) for (var cy = 0; cy < 2; cy++) { R("#1b2542", ib.x0 + 12 + cx * 12, 10 + cy * 9, 10, 8); if (rnd(cx * 3 + cy) > 0.5) R("#d9dfef", ib.x0 + 14 + cx * 12, 12 + cy * 9, 6, 4); }
    // a board on the wall of the triage room, with scribbles
    var tr = L.stations.triage;
    R("#e8ecf6", tr.x0 + 90, 6, 52, 20); R("#aab3cc", tr.x0 + 90, 25, 52, 1);
    for (var sc = 0; sc < 4; sc++) R(sc % 2 ? "#5b9bf0" : "#7b86a6", tr.x0 + 94, 9 + sc * 4, 14 + Math.floor(rnd(sc + 4) * 26), 1);
    // rug of the break room
    var lg = L.stations.lounge;
    RA("#8a4b58", 0.22, lg.x0 + 70, 98, 112, 50); RA("#8a4b58", 0.35, lg.x0 + 70, 98, 112, 1); RA("#8a4b58", 0.35, lg.x0 + 70, 147, 112, 1);
    g = ctx;
  }

  // ---- the people
  var C_DARK = "#14171f", C_PANTS = "#2b3a5c", C_SHOE = "#0f1219";
  /**
   * One person standing or walking, seen from the front, the back or the side, as a few dozen rectangles.
   * (x, y) is the middle of the feet. Cost: O(1).
   */
  function drawStanding(x, fy, lk, face, step, extra) {
    var ox = Math.round(x) - 6, oy = Math.round(fy) - 24, flip = face === "left";
    var swing = step === 1 ? 1 : (step === 3 ? -1 : 0);
    var bob = (step === 1 || step === 3) ? 1 : 0; oy -= bob;
    function P(c, rx, ry, w, h) { R(c, ox + (flip ? 12 - rx - w : rx), oy + ry, w, h); }
    var skinD = mix(lk.skin, "#000000", 0.18), shirtL = mix(lk.shirt, "#ffffff", 0.25), shirtD = mix(lk.shirt, "#000000", 0.25);
    var armL = swing > 0 ? 1 : 0, armR = swing < 0 ? 1 : 0, legL = swing > 0 ? 1 : 0, legR = swing < 0 ? 1 : 0;
    RA("#000000", 0.28, ox + 1, fy - 1, 10, 2);                             // the shadow on the floor
    if (face === "left" || face === "right") {
      P(C_PANTS, 4, 18, 2, 5 - legL); P(C_PANTS, 6, 18, 2, 5 - legR); P(C_SHOE, 4, 23 - legL, 3, 1); P(C_SHOE, 6, 23 - legR, 3, 1);
      P(shirtD, 3, 10, 6, 8); P(lk.shirt, 3, 10, 6, 7);
      P(lk.shirt, 4, 10, 3, 7 + armL); P(lk.skin, 5, 17 + armL, 2, 2);
      P(skinD, 5, 9, 2, 1);
      P(lk.skin, 3, 1, 7, 8); P(lk.hair, 3, 0, 7, 3); P(lk.hair, 3, 3, 2, lk.style === 1 ? 8 : 4);
      P(C_DARK, 8, 5, 1, 2); P(skinD, 10, 6, 1, 1);
      if (lk.acc === 1) { P(C_DARK, 7, 4, 3, 1); P(C_DARK, 7, 4, 1, 3); }
      if (lk.acc === 2) { P("#c9d2ea", 3, 2, 1, 5); P("#c9d2ea", 3, 7, 4, 1); }
      if (lk.style === 2) P(lk.hair, 3, -2, 4, 3);
      if (extra === "sip") { P("#e9edff", 8, 12, 3, 3); }
      return;
    }
    P(C_PANTS, 3, 18, 3, 5 - legL); P(C_PANTS, 6, 18, 3, 5 - legR); P(C_SHOE, 3, 23 - legL, 3, 1); P(C_SHOE, 6, 23 - legR, 3, 1);
    P(lk.shirt, 2, 10, 8, 8); P(shirtD, 2, 17, 8, 1);
    P(lk.shirt, 0, 10, 2, 7 + armL); P(lk.shirt, 10, 10, 2, 7 + armR); P(lk.skin, 0, 17 + armL, 2, 2); P(lk.skin, 10, 17 + armR, 2, 2);
    P(skinD, 5, 9, 2, 1);
    if (face === "up") {
      P(lk.hair, 2, 0, 8, 9); P(lk.skin, 1, 4, 1, 2); P(lk.skin, 10, 4, 1, 2);
      if (lk.style === 1) P(lk.hair, 1, 3, 10, 9);
      if (lk.acc === 2) { P("#c9d2ea", 1, 2, 1, 5); P("#c9d2ea", 10, 2, 1, 5); P("#c9d2ea", 2, 0, 8, 1); }
    } else {
      P(lk.skin, 2, 1, 8, 8); P(lk.hair, 2, 0, 8, 3); P(lk.hair, 2, 3, 1, 2); P(lk.hair, 9, 3, 1, 2);
      if (lk.style === 1) { P(lk.hair, 1, 2, 1, 9); P(lk.hair, 10, 2, 1, 9); }
      P(C_DARK, 4, 5, 1, 2); P(C_DARK, 7, 5, 1, 2); P(skinD, 5, 8, 2, 1);
      if (lk.acc === 1) { P(C_DARK, 3, 4, 3, 1); P(C_DARK, 6, 4, 3, 1); P(C_DARK, 3, 4, 1, 3); P(C_DARK, 8, 4, 1, 3); }
      if (lk.acc === 2) { P("#c9d2ea", 1, 2, 1, 5); P("#c9d2ea", 10, 2, 1, 5); P("#c9d2ea", 1, 7, 3, 1); }
      P("#e9edff", 5, 12, 2, 2);                                              // the badge on the shirt
      if (extra === "sip") { P("#e9edff", 8, 9, 3, 3); P(skinD, 8, 8, 2, 1); }
    }
    if (lk.style === 2) P(lk.hair, 4, -2, 4, 3);
  }

  /** A person from behind at a desk: head, shoulders and the arms at work, with the back of the chair in front. Cost: O(1). */
  function drawSeated(p, t, working) {
    var lk = p.look, ox = Math.round(p.x) - 6, oy = Math.round(p.y) - 24, fr = reduce ? 0 : Math.floor(t * 8);
    function P(c, rx, ry, w, h) { R(c, ox + rx, oy + ry, w, h); }
    var skinD = mix(lk.skin, "#000000", 0.18), shirtD = mix(lk.shirt, "#000000", 0.28);
    P(lk.hair, 2, 0, 8, 9); P(lk.skin, 1, 4, 1, 2); P(lk.skin, 10, 4, 1, 2);
    if (lk.style === 1) P(lk.hair, 1, 3, 10, 9);
    if (lk.style === 2) P(lk.hair, 4, -2, 4, 3);
    if (lk.acc === 2) { P("#c9d2ea", 1, 2, 1, 5); P("#c9d2ea", 10, 2, 1, 5); P("#c9d2ea", 2, 0, 8, 1); }
    P(skinD, 5, 9, 2, 1);
    P(lk.shirt, 1, 10, 10, 8); P(shirtD, 1, 17, 10, 1);
    var a = working ? fr % 2 : 0, b = working ? (fr + 1) % 2 : 0;
    P(lk.shirt, 0, 11 - a, 2, 5); P(lk.shirt, 10, 11 - b, 2, 5);
    P(lk.skin, 0, 10 - a, 2, 1); P(lk.skin, 10, 10 - b, 2, 1);
    // the back of the chair, in front of the person
    P("#2a3452", 1, 13, 10, 10); P("#3c4a70", 1, 13, 10, 1); P("#1c2540", 1, 22, 10, 1); P("#1c2540", 5, 23, 2, 3);
  }

  /** A person on the sofa. Cost: O(1). */
  function drawSitter(x, fy, lk) {
    var ox = Math.round(x) - 6, oy = Math.round(fy) - 24;
    function P(c, rx, ry, w, h) { R(c, ox + rx, oy + ry, w, h); }
    var skinD = mix(lk.skin, "#000000", 0.18);
    P(lk.skin, 2, 1, 8, 8); P(lk.hair, 2, 0, 8, 3); P(lk.hair, 2, 3, 1, 2); P(lk.hair, 9, 3, 1, 2);
    if (lk.style === 1) { P(lk.hair, 1, 2, 1, 9); P(lk.hair, 10, 2, 1, 9); }
    if (lk.style === 2) P(lk.hair, 4, -2, 4, 3);
    P(C_DARK, 4, 5, 1, 2); P(C_DARK, 7, 5, 1, 2); P(skinD, 5, 8, 2, 1);
    if (lk.acc === 1) { P(C_DARK, 3, 4, 3, 1); P(C_DARK, 6, 4, 3, 1); P(C_DARK, 3, 4, 1, 3); P(C_DARK, 8, 4, 1, 3); }
    P(skinD, 5, 9, 2, 1); P(lk.shirt, 1, 10, 10, 7); P(lk.skin, 0, 14, 2, 3); P(lk.skin, 10, 14, 2, 3);
    P(C_PANTS, 2, 17, 8, 3); P(C_SHOE, 2, 20, 3, 1); P(C_SHOE, 7, 20, 3, 1);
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
  var WOOD = "#9a7752", WOOD_HI = "#b48d63", WOOD_FRONT = "#6b5037", WOOD_DK = "#4a3826";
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
    R("#2a3452", x, y, 12, 9); R("#3c4a70", x, y, 12, 1); R("#1c2540", x, y + 8, 12, 1); R("#1c2540", x + 5, y + 9, 2, 3);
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
    Object.keys(L.stations).forEach(function (k) { var s = L.stations[k]; hole(s.x0 + s.w / 2, s.row === "A" ? 92 : 220, 96, 0.5); });
    hole(L.stations.lounge.x0 + 100, 92, 90, 0.4);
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
    var st = L.stations, a = L.anchor;
    var counts = stackCounts(Object.keys(tickets).map(function (k) { return tickets[k]; }), attendedIds());
    items.push({ by: 80, f: function () { drawCounter(st.inbox.x0 + 14, 56, 100); drawStack(a.inbox, counts.inbox.n, counts.inbox.level, t); } });
    items.push({ by: 114, f: function () { R("#5a4630", a.triage.x - 10, a.triage.y - 4, 24, 16); R("#7a6044", a.triage.x - 10, a.triage.y - 4, 24, 2); drawStack({ x: a.triage.x + 2, y: a.triage.y - 4 }, counts.triage.n, counts.triage.level, t); } });
    items.push({ by: 100, f: function () {
      var x = st.you.x0 + 34, y = 64, need = counts.you.n;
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
    } });
    items.push({ by: 246, f: function () { R("#5a4630", a.develop.x - 10, a.develop.y - 4, 24, 16); R("#7a6044", a.develop.x - 10, a.develop.y - 4, 24, 2); drawStack({ x: a.develop.x + 2, y: a.develop.y - 4 }, counts.develop.n, counts.develop.level, t); } });
    items.push({ by: 230, f: function () { drawRack(st.ci.x0 + 18, 176, counts.ci.n, t); drawRack(st.ci.x0 + 52, 176, Math.max(0, counts.ci.n - 6), t); RA("#000000", 0.3, st.ci.x0 + 14, 228, 70, 4); } });
    items.push({ by: 262, f: function () {
      var x = st.ci.x0 + 54, y = 244;
      R("#2a3452", x, y, 78, 6); R("#3c4a70", x, y, 78, 1); R("#10172b", x + 2, y + 6, 74, 4);
      for (var i = 0; i < 6; i++) { var on = i < counts.ci.n; R("#0b0f1a", x + 3 + i * 12, y - 12, 8, 12); R(on ? "#39ffb6" : "#1b3a30", x + 4 + i * 12, y - 11, 6, 10); if (on) RA("#39ffb6", 0.4, x + 2 + i * 12, y - 13, 10, 14); }
    } });
    items.push({ by: 246, f: function () { R("#5a4630", a.review.x - 10, a.review.y - 4, 24, 16); R("#7a6044", a.review.x - 10, a.review.y - 4, 24, 2); drawStack({ x: a.review.x + 2, y: a.review.y - 4 }, counts.review.n, counts.review.level, t); } });
    items.push({ by: 246, f: function () { R("#5a4630", a.runner.x - 10, a.runner.y - 4, 24, 16); R("#7a6044", a.runner.x - 10, a.runner.y - 4, 24, 2); drawStack({ x: a.runner.x + 2, y: a.runner.y - 4 }, counts.runner.n, counts.runner.level, t); } });
    items.push({ by: 254, f: function () {
      // a pallet of boxes: one for each merge of the day, at most twelve
      var m = Math.min(12, (data && data.merged_24h) || 0), px = a.done.x - 24, py = 248;
      R("#7a6044", px, py + 4, 48, 5); R("#5a4630", px, py + 8, 48, 2);
      for (var i = 0; i < m; i++) { var cx = px + 2 + (i % 4) * 11, cy = py - Math.floor(i / 4) * 9 - 4; R("#c9a36b", cx, cy, 10, 8); R("#e0bf86", cx, cy, 10, 1); R("#8a6a3a", cx + 4, cy, 2, 8); }
    } });
    var lg = st.lounge.x0;
    items.push({ by: 76, f: function () { drawSofa(lg); } });
    items.push({ by: 74, f: function () { drawCoffee(lg); drawCooler(lg); } });
    items.push({ by: 122, f: function () { drawTable(lg, t); } });
    items.push({ by: 150, f: function () { drawPlant(lg + 184, 126, true); } });
    items.push({ by: 120, f: function () { drawPlant(st.inbox.x0 + 106, 98, true); drawPlant(st.you.x0 + st.you.w - 18, 104, false); } });
    items.push({ by: 250, f: function () { drawPlant(st.ci.x0 + st.ci.w - 16, 232, false); drawPlant(st.runner.x0 + st.runner.w - 16, 190, true); } });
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
    var cx = L.stations.lounge.x0 + 98, cy = 17, now = new Date();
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
      e.style.left = pct(s.x0 + 6, W); e.style.top = pct((s.row === "A" ? WALKA : WALKB) - 24, H);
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
      if (k === "ci") { ax = L.stations.ci.x0 + 56; ay = 253; }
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
  function onData(d, t) {
    var first = !data;
    if (first || (d.desks && d.desks.develop !== L.devDesks)) {
      L = layoutFor(d.desks && d.desks.develop); graph = buildGraph(L); makePeople(); resize(); buildSigns(); seatOf = {};
      Object.keys(cards).forEach(function (k) { cards[k].root.remove(); }); cards = {};
    }
    data = d; fetchedAt = Date.now() / 1000;
    var next = {};
    d.tickets.forEach(function (x) { next[x.id] = x; });
    var prev = first ? null : tickets;
    flightsFor(prev, next).forEach(function (f) { fly(f.from, f.to, f.level, t); });
    if (prev) {
      Object.keys(next).forEach(function (id) {
        var p0 = prev[id], n0 = next[id];
        if (p0 && p0.state === "ci_running" && (n0.state === "developing" || n0.state === "failed")) smoke({ x: L.stations.ci.x0 + 40, y: 216 }, t, "#ff7a8f");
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
      send(p, b ? p.deskId : null, first);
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
  function resize() {
    var css = Math.max(320, stage.clientWidth || wrapEl.clientWidth || 640);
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
    wrapEl.hidden = !on; if (officeHint) officeHint.hidden = !on;
    buttons.forEach(function (b) { b.setAttribute("aria-pressed", b.getAttribute("data-map-view") === v ? "true" : "false"); });
    try { if (!keep) localStorage.setItem("tasklane.mapview", v); } catch (e) { /* private mode */ }
    try { var u = new URL(location.href); if (on) u.searchParams.set("view", "office"); else u.searchParams.delete("view"); history.replaceState(null, "", u); } catch (e) { /* old browser */ }
    document.dispatchEvent(new CustomEvent("tasklane:view", { detail: v }));
    if (on) start(); else stop();
  }
  buttons.forEach(function (b) { b.addEventListener("click", function () { setView(b.getAttribute("data-map-view")); }); });
  var want = "galaxy";
  try { want = new URLSearchParams(location.search).get("view") || localStorage.getItem("tasklane.mapview") || "galaxy"; } catch (e) { /* ignore */ }
  setView(want === "office" ? "office" : "galaxy", true);
})(typeof window !== "undefined" ? window : this);
