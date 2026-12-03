// Tests of the office view's logic (the part with no DOM). Run: node --test assets/office.test.js
"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const o = require("./office.js");

test("every ticket state belongs to one part of the office, and only the closed ones to none", () => {
  const states = ["new", "needs_info", "duplicate_proposed", "triaged", "awaiting_approval", "queued", "developing", "rescoring", "pr_open",
    "ci_running", "reviewing", "merge_ready", "merged", "failed", "stopped"];
  for (const s of states) assert.ok(o.zoneOf(s), s + " has a place");
  assert.equal(o.zoneOf("closed_done"), null);
  assert.equal(o.zoneOf("nonsense"), null);
  // the people who must act are in one place: the amber desk
  for (const s of ["awaiting_approval", "failed", "duplicate_proposed", "stopped"]) assert.equal(o.zoneOf(s), "you");
  assert.equal(o.zoneOf("developing"), "develop");
  assert.equal(o.zoneOf("ci_running"), "ci");
  assert.equal(o.zoneOf("merged"), "done");
});

test("what an agent does is put in plain words", () => {
  assert.equal(o.verb("Edit"), "Editing");
  assert.equal(o.verb("Grep"), "Searching");
  assert.equal(o.verb("Bash"), "Running");
  assert.equal(o.verb("SomethingNew"), "SomethingNew");
  assert.equal(o.verb("", "tool"), "Working");
  assert.equal(o.verb("Edit", "say"), "Thinking");
  assert.equal(o.iconFor("Read"), "look");
  assert.equal(o.iconFor("Bash"), "run");
  assert.equal(o.iconFor("Whatever"), "gear");
  assert.equal(o.iconFor("Edit", "say"), "think");
  assert.equal(o.doingText({ kind: "tool", tool: "Edit", text: "a.php" }), "Editing a.php");
  assert.equal(o.doingText({ kind: "say", text: "I will look" }), "Thinking: I will look");
  assert.equal(o.doingText({ kind: "tool", tool: "Bash", text: "" }), "Running");
  assert.equal(o.doingText(null), "");
});

test("time on a task reads as minutes and seconds, then hours", () => {
  assert.equal(o.clock(0), "0:00");
  assert.equal(o.clock(9), "0:09");
  assert.equal(o.clock(134), "2:14");
  assert.equal(o.clock(3600), "1:00:00");
  assert.equal(o.clock(3725.9), "1:02:05");
  assert.equal(o.clock(-5), "0:00");
  assert.equal(o.clock(null), "0:00");
});

test("a ticket is named by repository and number, and the number is never cut", () => {
  assert.equal(o.shortRef("acme/web-app", "275"), "web-app#275");
  assert.equal(o.shortRef("acme/pipeline-service", "41"), "pipeline…#41");
  assert.equal(o.shortRef("repo", ""), "");
  assert.equal(o.shortRef("repo", null), "");
  assert.equal(o.refOf({ ticket: 5, repo: "org/api", ref: "9" }), "api#9");
  assert.equal(o.refOf({ ticket: null, pull: "org/api#12" }), "api#12");
  assert.equal(o.refOf({ ticket: null, pull: "odd" }), "odd");
});

test("an employee looks the same every time and wears the colour of the role", () => {
  assert.deepEqual(o.look("develop", 0), o.look("develop", 0));
  assert.notDeepEqual(o.look("develop", 0), o.look("develop", 1));
  assert.equal(o.look("develop", 0).shirt, "#ff8a3d");
  assert.equal(o.look("review", 1).acc, 1, "reviewers wear glasses");
  assert.equal(o.look("triage", 0).acc, 2, "triage and release wear headsets");
});

test("the room has the desks the settings allow, all inside the room and none on another", () => {
  for (const [n, mode] of [undefined, 0, 1, 2, 3, 40].flatMap((k) => [[k, "wide"], [k, "tall"]])) {
    const L = o.layoutFor(n, mode);
    const by = (r) => L.desks.filter((d) => d.role === r).length;
    assert.equal(by("triage"), 2);
    assert.equal(by("review"), 2);
    assert.equal(by("runner"), 2);
    assert.equal(by("develop"), Math.max(1, Math.min(2, n | 0 || 2)), "developer desks for " + n);
    for (const d of L.desks) {
      const s = L.stations[d.role];
      assert.ok(d.x >= s.x0 && d.x + d.w <= s.x0 + s.w, d.id + " stands in its own part of the office");
      assert.ok(d.x >= 0 && d.x + d.w <= L.w && d.y > 0 && d.seat.y < L.h);
    }
    for (let i = 0; i < L.desks.length; i++) {
      for (let j = i + 1; j < L.desks.length; j++) {
        const a = L.desks[i], b = L.desks[j];
        const apart = a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + 20 <= b.y || b.y + 20 <= a.y;
        assert.ok(apart, a.id + " and " + b.id + " overlap");
      }
    }
    // the stations tile each row exactly
    for (let row = 0; row < L.rows; row++) {
      const list = Object.values(L.stations).filter((s) => s.row === row).sort((p, q) => p.x0 - q.x0);
      let x = 0;
      for (const s of list) { assert.equal(s.x0, x); x += s.w; }
      assert.equal(x, L.w);
    }
  }
});

test("the parts stand in the order the work flows, in a wide room and in a tall one", () => {
  const order = ["inbox", "triage", "develop", "ci", "review", "you", "runner", "lounge"];
  for (const mode of ["wide", "tall"]) {
    const L = o.layoutFor(2, mode);
    const read = Object.values(L.stations).sort((p, q) => p.row - q.row || p.x0 - q.x0).map((s) => s.key);
    assert.deepEqual(read, order, mode + " reads left to right and top to bottom");
  }
  assert.equal(o.layoutFor(2, "wide").rows, 2);
  assert.equal(o.layoutFor(2, "tall").rows, 4);
  assert.ok(o.layoutFor(2, "tall").w <= 420, "a tall room fits a phone");
});

for (const mode of ["wide", "tall"]) test("anybody can walk from anywhere to any desk or corner of the break room, by lanes that turn at right angles (" + mode + ")", () => {
  const L = o.layoutFor(2, mode), g = o.buildGraph(L);
  const targets = L.desks.map((d) => "seat:" + d.id).concat(L.spots.map((s) => "spot:" + s.id));
  for (const from of targets) {
    for (const to of targets) {
      const path = o.route(g, from, to);
      if (from === to) { assert.deepEqual(path, []); continue; }
      assert.ok(path.length > 0, from + " to " + to);
      const end = g.nodes[to];
      assert.deepEqual(path[path.length - 1], { x: end.x, y: end.y });
      let prev = g.nodes[from];
      for (const p of path) {
        assert.ok(p.x === prev.x || p.y === prev.y, "a straight step from " + JSON.stringify(prev) + " to " + JSON.stringify(p));
        prev = p;
      }
    }
  }
  assert.deepEqual(o.route(g, "nowhere", "seat:develop0"), []);
  assert.equal(o.nearestNode(g, g.nodes["seat:develop0"].x + 1, g.nodes["seat:develop0"].y), "seat:develop0");
});

test("a task keeps its desk, a new one takes the first free desk of its role, and the rest stand", () => {
  const L = o.layoutFor(2);
  const dev = (n) => ({ agent: "develop", ticket: n });
  let r = o.assignSeats(L.desks, [dev(1)], {});
  assert.equal(r.seatOf["develop:t1"], "develop0");
  r = o.assignSeats(L.desks, [dev(2), dev(1)], r.seatOf);
  assert.equal(r.seatOf["develop:t1"], "develop0", "task 1 stays where it sat");
  assert.equal(r.seatOf["develop:t2"], "develop1");
  r = o.assignSeats(L.desks, [dev(2), dev(3)], r.seatOf);
  assert.equal(r.seatOf["develop:t2"], "develop1");
  assert.equal(r.seatOf["develop:t3"], "develop0", "the desk that was left is free again");
  r = o.assignSeats(L.desks, [dev(1), dev(2), dev(3)], {});
  assert.deepEqual(r.extra, ["develop:t3"], "three developers, two desks");
  assert.equal(Object.keys(r.seatOf).length, 2);
  // every role has its own desks, CI has none, a review of a pull request has no ticket
  r = o.assignSeats(L.desks, [{ agent: "triage", ticket: 9 }, { agent: "review", ticket: null, pull: "org/x#4" }, { agent: "runner", ticket: 7 }, { agent: "ci", ticket: 8 }], {});
  assert.equal(r.seatOf["triage:t9"], "triage0");
  assert.equal(r.seatOf["review:porg/x#4"], "review0");
  assert.equal(r.seatOf["runner:t7"], "runner0");
  assert.equal(r.seatOf["ci:t8"], undefined);
  assert.deepEqual(r.extra, []);
  // a desk is never given to a task of another role, even when it is remembered
  r = o.assignSeats(L.desks, [dev(1)], { "develop:t1": "review0" });
  assert.equal(r.seatOf["develop:t1"], "develop0");
});

test("folders travel only when a ticket really changed place, and nothing flies on the first look", () => {
  const t = (state, level) => ({ state, level: level || 1 });
  assert.deepEqual(o.flightsFor(null, { 1: t("new") }), []);
  const prev = { 1: t("new"), 2: t("developing", 2), 3: t("ci_running"), 4: t("queued") };
  const next = { 1: t("triaged"), 2: t("rescoring", 2), 3: t("reviewing"), 4: t("queued"), 5: t("new", 3), 6: t("queued") };
  const f = o.flightsFor(prev, next);
  const by = (id) => f.find((x) => x.id === id);
  assert.deepEqual([by("1").from, by("1").to], ["inbox", "triage"]);
  assert.equal(by("2"), undefined, "developing to rescoring stays in the same place");
  assert.deepEqual([by("3").from, by("3").to], ["ci", "review"]);
  assert.equal(by("4"), undefined);
  assert.deepEqual([by("5").from, by("5").to, by("5").level], ["door", "inbox", 3], "a new ticket comes in through the door");
  assert.equal(by("6"), undefined, "a ticket first seen far along did not just arrive");
  assert.deepEqual(o.flightsFor({ 1: t("failed") }, { 1: t("queued") }).map((x) => [x.from, x.to]), [["you", "develop"]]);
});

test("a tray shows what waits, without the work somebody is doing, and the most serious level", () => {
  const tickets = [
    { id: 1, state: "new", level: 1 }, { id: 2, state: "new", level: 3 }, { id: 3, state: "queued", level: 2 },
    { id: 4, state: "developing", level: 1 }, { id: 5, state: "awaiting_approval", level: 3 }, { id: 6, state: "ci_running", level: 1 },
    { id: 7, state: "ci_running", level: 1 }, { id: 8, state: "merge_ready", level: null }, { id: 9, state: "closed_done", level: 1 },
  ];
  const c = o.stackCounts(tickets, { 4: 1, 6: 1 });
  assert.deepEqual(c.inbox, { n: 2, level: 3 });
  assert.deepEqual(c.develop, { n: 1, level: 2 }, "ticket 4 is being developed, it is not waiting");
  assert.deepEqual(c.you, { n: 1, level: 3 });
  assert.equal(c.ci.n, 2, "CI counts every ticket in it, as lamps");
  assert.deepEqual(c.runner, { n: 1, level: 1 });
  assert.deepEqual(c.review, { n: 0, level: 1 });
});
