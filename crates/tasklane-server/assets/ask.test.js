// Tests of the Markdown reading in ask.js (the part with no DOM). Run: node --test assets/ask.test.js
"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const { inline, blocks, parse } = require("./ask.js");

const text = (nodes) => nodes.map((n) => n.v !== undefined ? n.v : text(n.k || [])).join("");

test("emphasis, code and links", () => {
  assert.deepEqual(inline("a **b** c"), [{ t: "text", v: "a " }, { t: "b", k: [{ t: "text", v: "b" }] }, { t: "text", v: " c" }]);
  assert.deepEqual(inline("*x*"), [{ t: "i", k: [{ t: "text", v: "x" }] }]);
  assert.deepEqual(inline("use `a*b*c` now"), [{ t: "text", v: "use " }, { t: "code", v: "a*b*c" }, { t: "text", v: " now" }]);
  assert.deepEqual(inline("[docs](https://example.com/x)"), [{ t: "a", href: "https://example.com/x", k: [{ t: "text", v: "docs" }] }]);
  assert.deepEqual(inline("see https://example.com/a."), [{ t: "text", v: "see " }, { t: "a", href: "https://example.com/a", k: [{ t: "text", v: "https://example.com/a" }] }, { t: "text", v: "." }]);
});

test("what could run code is never a link", () => {
  const out = inline("[x](javascript:alert(1)) and [y](data:text/html,hi)");
  assert.ok(out.every((n) => n.t !== "a"), JSON.stringify(out));
  assert.equal(text(out), "[x](javascript:alert(1)) and [y](data:text/html,hi)");
});

test("snake_case, products and unclosed marks stay as written", () => {
  assert.equal(text(inline("call get_user_by_id now")), "call get_user_by_id now");
  assert.deepEqual(inline("2 * 3 * 4"), [{ t: "text", v: "2 * 3 * 4" }]);
  assert.deepEqual(inline("half **written"), [{ t: "text", v: "half **written" }]);
  assert.deepEqual(inline("tick `open"), [{ t: "text", v: "tick `open" }]);
  assert.deepEqual(inline("a \\*not\\* b"), [{ t: "text", v: "a *not* b" }]);
});

test("paragraphs, headings and rules", () => {
  const b = parse("# Title\n\nfirst line\nsecond line\n\n---\n\n### Small");
  assert.deepEqual(b.map((x) => x.t), ["h", "p", "hr", "h"]);
  assert.equal(b[0].n, 1);
  assert.equal(text(b[1].k), "first line\nsecond line");
});

test("fenced code keeps its text, language and indentation, and survives a missing end", () => {
  const b = parse("```js\nlet a = 1;\n\n  let b = 2;\n```\nafter");
  assert.deepEqual(b.map((x) => x.t), ["code", "p"]);
  assert.equal(b[0].lang, "js");
  assert.equal(b[0].v, "let a = 1;\n\n  let b = 2;");
  const open = parse("```py\nprint(1)\n");
  assert.equal(open[0].t, "code");
  assert.equal(open[0].v, "print(1)\n".replace(/\n$/, ""));
  // a longer fence is not closed by a shorter one, and words after a fence do not close it
  const nested = parse("````\n```\ninner\n```\n````");
  assert.equal(nested[0].v, "```\ninner\n```");
  assert.equal(parse("```\na\n```not an end\nb\n```")[0].v, "a\n```not an end\nb");
  // a fence inside a list item loses the item's indentation
  const item = parse("- step\n  ```sh\n  ls\n  ```");
  assert.equal(item[0].items[0][1].v, "ls");
});

test("lists: bullets, numbers that keep counting, nesting, loose items", () => {
  const ul = parse("- a\n- b\n  - c\n  - d\n- e")[0];
  assert.equal(ul.t, "ul");
  assert.equal(ul.items.length, 3);
  assert.equal(ul.items[1][1].t, "ul");
  assert.equal(ul.items[1][1].items.length, 2);
  const ol = parse("3. x\n4. y")[0];
  assert.equal(ol.t, "ol");
  assert.equal(ol.start, 3);
  const loose = parse("1. one\n\n2. two\n\n3. three");
  assert.equal(loose.length, 1, "blank lines between items do not split the list");
  assert.equal(loose[0].items.length, 3);
});

test("tables, quotes", () => {
  const t = parse("| a | b |\n|---|:-:|\n| 1 | 2 |\n| 3 |")[0];
  assert.equal(t.t, "table");
  assert.deepEqual(t.al, ["", "center"]);
  assert.equal(t.rows.length, 2);
  assert.equal(text(t.rows[0][1]), "2");
  const q = parse("> one\n> two\n\nout")[0];
  assert.equal(q.t, "quote");
  assert.equal(q.b[0].t, "p");
});

test("nothing makes it throw", () => {
  const alphabet = ["*", "_", "`", "#", ">", "-", "|", "[", "]", "(", ")", "\n", " ", "a", "1.", "~~~", "```", "\\", "http://x.y", ":--"];
  let seed = 12345;
  const next = () => (seed = (seed * 1103515245 + 12345) & 0x7fffffff);
  for (let i = 0; i < 600; i++) {
    let s = "";
    for (let j = 0; j < 80; j++) s += alphabet[next() % alphabet.length];
    assert.doesNotThrow(() => parse(s), JSON.stringify(s));
  }
});

// The cost of reading is linear: marks that never close, and very long lines, must not blow up.
function ms(f) { const t = performance.now(); f(); return performance.now() - t; }
// The fastest of a few runs: a pause for garbage collection or a busy machine only ever makes a run slower, so the best run
// still tells linear growth (4x) from quadratic growth (16x) and a single noisy run does not fail the test.
function best(f, n = 5) { let m = Infinity; for (let i = 0; i < n; i++) m = Math.min(m, ms(f)); return m; }

test("many unclosed marks are read in time that grows with the length, not with its square", () => {
  const small = "*a ".repeat(4000), big = "*a ".repeat(16000);
  inline(small); // warm up
  const a = best(() => inline(small)), b = best(() => inline(big));
  assert.ok(b < 400, `16k marks took ${b.toFixed(0)} ms`);
  assert.ok(b < Math.max(a, 1) * 12, `4x the input took ${(b / Math.max(a, 1)).toFixed(1)}x the time`);
});

test("a long answer is read in time that grows with its length", () => {
  const para = "Some words with `code` and **bold** and a [link](https://example.com) here. ".repeat(40) + "\n\n";
  const small = para.repeat(50), big = para.repeat(200);
  parse(small);
  const a = best(() => parse(small)), b = best(() => parse(big));
  assert.ok(b < 1500, `${big.length} characters took ${b.toFixed(0)} ms`);
  assert.ok(b < Math.max(a, 1) * 10, `4x the text took ${(b / Math.max(a, 1)).toFixed(1)}x the time`);
});

test("letters that could start a URL cost nothing", () => {
  const s = "help the happy horse hop ".repeat(20000);
  const t = ms(() => inline(s));
  assert.ok(t < 400, `${s.length} characters took ${t.toFixed(0)} ms`);
});
