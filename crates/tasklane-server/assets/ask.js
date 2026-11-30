/* The Ask chat: formatted answers that appear as they are written.

   Progressive enhancement: the page works without this file (a form that waits for the whole answer). With
   it a question is sent at once and the answer arrives over server-sent events.

   Cost model (n = characters of an answer):
   - pieces that arrive are gathered and drawn once per animation frame, so the work follows the display and
     not the number of pieces;
   - Markdown is read line by line, every line once: O(n) for a whole answer;
   - on each frame only the block still being written (up to the next blank line, at most MAX_OPEN lines) is
     read again: O(open block), never O(answer);
   - a fenced code block grows by appending text: O(piece) per frame;
   - a finished block is never touched again, and the whole answer is read once more at the end, O(n), so
     what stays on the page is exactly what the history shows after a reload.

   The reading of Markdown (`inline`, `blocks`) is pure and has no DOM, so it is tested under Node. */
(function () {
  "use strict";

  var MAX_OPEN = 200;     // lines of an open block that are read again on each frame; a longer one is closed early
  var LOOKAHEAD = 2000;   // how far an emphasis mark looks for its partner
  var STEPS = 40;         // and all such looks of one text share STEPS per character, so reading stays O(n)

  var FENCE = /^(\s*)(`{3,}|~{3,})\s*([\w+#.\-]*)[^`]*$/;
  var HEADING = /^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$/;
  var RULE = /^\s{0,3}([-*_])(\s*\1){2,}\s*$/;
  var LIST = /^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$/;
  var QUOTE = /^\s{0,3}>\s?(.*)$/;
  var BLANK = /^\s*$/;
  var TABLE_SEP = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/;
  var URL = /^https?:\/\/[^\s<>"'`]+/;

  /* ------------------------------------------------------------------ reading Markdown (pure) */

  /** Whether `c` is a letter or digit, for the rule that `_` inside a word (snake_case) is not emphasis. Cost: O(1). */
  function wordChar(c) { return !!c && /[A-Za-z0-9]/.test(c); }

  /** The index of the mark that closes an emphasis opened before `from`, or -1. Looks at most LOOKAHEAD
      characters ahead, skips code spans, and gives up when the text's budget of steps is used. Cost: O(LOOKAHEAD)
      = O(1) per call, and O(STEPS * len) for all the calls on one text. */
  function closeAt(s, from, mark, budget) {
    var end = Math.min(s.length, from + LOOKAHEAD);
    for (var j = from; j < end; j++) {
      if (--budget.left < 0) return -1;
      var c = s.charAt(j);
      if (c === "\\") { j++; continue; }
      if (c === "`") { var k = s.indexOf("`", j + 1); if (k < 0 || k >= end) return -1; j = k; continue; }
      if (s.substr(j, mark.length) === mark) {
        if (j === from) return -1;                                     // empty
        if (/\s/.test(s.charAt(j - 1))) continue;                       // a closing mark does not follow a space
        if (mark.charAt(0) === "_" && wordChar(s.charAt(j + mark.length))) continue;
        return j;
      }
    }
    return -1;
  }

  /** Inline Markdown to a small tree: {t:"text",v} {t:"code",v} {t:"b"|"i",k:[...]} {t:"a",href,k:[...]}.
      Marks that are never closed stay text, which is what a half-written answer needs. Cost: O(len(s)): one pass,
      and the looks for closing marks share a budget of STEPS per character. */
  function inline(s) { return inl(s, { left: STEPS * s.length + 5000 }); }

  function inl(s, budget) {
    var out = [], buf = "", i = 0;
    function flush() { if (buf) { out.push({ t: "text", v: buf }); buf = ""; } }
    while (i < s.length) {
      var c = s.charAt(i);
      if (c === "\\" && i + 1 < s.length && /[\\`*_{}\[\]()#+\-.!|>~]/.test(s.charAt(i + 1))) { buf += s.charAt(i + 1); i += 2; continue; }
      if (c === "`") {
        var n = 1; while (s.charAt(i + n) === "`") n++;
        var run = s.substr(i, n), j = s.indexOf(run, i + n);
        if (j > 0) {
          flush();
          out.push({ t: "code", v: s.slice(i + n, j).replace(/^ (.+) $/, "$1") });
          i = j + n; continue;
        }
        buf += run; i += n; continue;
      }
      if ((c === "*" || c === "_") && !(c === "_" && wordChar(s.charAt(i - 1)))) {
        var strong = s.charAt(i + 1) === c, mark = strong ? c + c : c, after = s.charAt(i + mark.length);
        if (after && !/\s/.test(after) && after !== c) {
          var close = closeAt(s, i + mark.length, mark, budget);
          if (close > 0) {
            flush();
            out.push({ t: strong ? "b" : "i", k: inl(s.slice(i + mark.length, close), budget) });
            i = close + mark.length; continue;
          }
        }
      }
      if (c === "[") {
        var mid = s.indexOf("](", i + 1), stop = mid < 0 ? -1 : s.indexOf(")", mid + 2);
        if (mid > 0 && stop > 0 && stop - i < LOOKAHEAD) {
          var href = s.slice(mid + 2, stop).trim().split(/\s+/)[0] || "";
          if (/^(https?:\/\/|mailto:)/i.test(href)) {
            flush();
            out.push({ t: "a", href: href, k: inl(s.slice(i + 1, mid), budget) });
            i = stop + 1; continue;
          }
        }
      }
      if (c === "h" && !wordChar(s.charAt(i - 1)) && (s.substr(i, 7) === "http://" || s.substr(i, 8) === "https://")) {
        var u = URL.exec(s.substr(i, LOOKAHEAD));
        if (u) {
          var url = u[0].replace(/[.,;:!?)\]]+$/, "");
          flush(); out.push({ t: "a", href: url, k: [{ t: "text", v: url }] });
          i += url.length; continue;
        }
      }
      buf += c; i++;
    }
    flush();
    return out;
  }

  /** Whether a line begins something that ends a paragraph. Cost: O(len(l)), a few anchored patterns. */
  function startsBlock(l) {
    return FENCE.test(l) || HEADING.test(l) || RULE.test(l) || LIST.test(l) || QUOTE.test(l);
  }

  /** Cells of a table row. Cost: O(len). */
  function cells(l) {
    var t = l.trim().replace(/^\|/, "").replace(/\|$/, "");
    var out = [], cur = "";
    for (var i = 0; i < t.length; i++) {
      if (t.charAt(i) === "\\" && t.charAt(i + 1) === "|") { cur += "|"; i++; }
      else if (t.charAt(i) === "|") { out.push(cur.trim()); cur = ""; }
      else cur += t.charAt(i);
    }
    out.push(cur.trim());
    return out;
  }

  /** Lines to blocks: {t:"p",k} {t:"h",n,k} {t:"code",lang,v} {t:"ul"|"ol",start,items:[[block...]]}
      {t:"quote",b} {t:"hr"} {t:"table",head,rows,al}. Never throws; what it cannot read is a paragraph.
      Every line is looked at a constant number of times (a nested block is read once, in its own call):
      O(number of lines + characters). */
  function blocks(lines) {
    var out = [], i = 0, m;
    while (i < lines.length) {
      var l = lines[i];
      if (BLANK.test(l)) { i++; continue; }
      if ((m = FENCE.exec(l))) {
        var indent = m[1].length, ch = m[2].charAt(0), len = m[2].length, body = [], closed = false;
        i++;
        while (i < lines.length) {
          var cm = FENCE.exec(lines[i]);
          if (cm && cm[2].charAt(0) === ch && cm[2].length >= len && !cm[3] && /^\s*[`~]+\s*$/.test(lines[i])) { closed = true; break; }
          body.push(lines[i].replace(new RegExp("^\\s{0," + indent + "}"), "")); i++;
        }
        i++; // the closing fence, if there was one
        if (!closed) while (body.length && BLANK.test(body[body.length - 1])) body.pop(); // a block cut off by the end of the text
        out.push({ t: "code", lang: m[3] || "", v: body.join("\n") });
        continue;
      }
      if ((m = HEADING.exec(l))) { out.push({ t: "h", n: m[1].length, k: inline(m[2]) }); i++; continue; }
      if (RULE.test(l) && !LIST.test(l)) { out.push({ t: "hr" }); i++; continue; }
      if (QUOTE.test(l)) {
        var q = [];
        while (i < lines.length && (m = QUOTE.exec(lines[i]))) { q.push(m[1]); i++; }
        out.push({ t: "quote", b: blocks(q) });
        continue;
      }
      if (l.indexOf("|") >= 0 && i + 1 < lines.length && TABLE_SEP.test(lines[i + 1]) && cells(l).length === cells(lines[i + 1]).length) {
        var head = cells(l), al = cells(lines[i + 1]).map(function (c) {
          return /^:-*:$/.test(c) ? "center" : /-:$/.test(c) ? "right" : "";
        }), rows = [];
        i += 2;
        while (i < lines.length && !BLANK.test(lines[i]) && lines[i].indexOf("|") >= 0) { rows.push(cells(lines[i])); i++; }
        out.push({ t: "table", head: head.map(inline), al: al, rows: rows.map(function (r) { return r.map(inline); }) });
        continue;
      }
      if ((m = LIST.exec(l))) {
        var base = m[1].length, ordered = /\d/.test(m[2].charAt(0)), items = [], start = ordered ? parseInt(m[2], 10) : 1;
        while (i < lines.length) {
          var im = LIST.exec(lines[i]);
          if (!im || im[1].length !== base) break;
          var item = [im[3]];
          i++;
          // what belongs to the item: lines indented deeper than its marker, and blank lines between them
          while (i < lines.length) {
            var nx = lines[i];
            if (BLANK.test(nx)) {
              var k = i; while (k < lines.length && BLANK.test(lines[k])) k++;
              if (k < lines.length && /^\s+/.test(lines[k]) && lines[k].match(/^\s*/)[0].length > base) { for (; i < k; i++) item.push(""); continue; }
              break;
            }
            if (nx.match(/^\s*/)[0].length > base) { item.push(nx.slice(Math.min(base + 2, nx.match(/^\s*/)[0].length))); i++; continue; }
            break;
          }
          items.push(blocks(item));
          var peek = i; while (peek < lines.length && BLANK.test(lines[peek])) peek++;
          var pm = peek < lines.length ? LIST.exec(lines[peek]) : null;
          if (pm && pm[1].length === base && /\d/.test(pm[2].charAt(0)) === ordered) i = peek; else break;
        }
        out.push({ t: ordered ? "ol" : "ul", start: start, items: items });
        continue;
      }
      var para = [l];
      i++;
      while (i < lines.length && !BLANK.test(lines[i]) && !startsBlock(lines[i])) { para.push(lines[i]); i++; }
      out.push({ t: "p", k: inline(para.join("\n")) });
    }
    return out;
  }

  /** The text of an answer to blocks. Cost: O(n). */
  function parse(text) { return blocks(String(text).replace(/\r\n?/g, "\n").split("\n")); }

  if (typeof document === "undefined") {
    if (typeof module !== "undefined" && module.exports) module.exports = { inline: inline, blocks: blocks, parse: parse };
    return;
  }

  /* ------------------------------------------------------------------ drawing (DOM) */

  /** A new element. Cost: O(1). */
  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  }

  /** Inline tree into `parent`. Only text nodes and known elements are made, so an answer cannot inject markup.
      Cost: O(nodes). */
  function drawInline(nodes, parent) {
    for (var i = 0; i < nodes.length; i++) {
      var n = nodes[i];
      if (n.t === "text") {
        var lines = n.v.split("\n");
        for (var j = 0; j < lines.length; j++) {
          if (j) parent.appendChild(document.createTextNode(" "));
          parent.appendChild(document.createTextNode(lines[j]));
        }
      } else if (n.t === "code") parent.appendChild(el("code", "ic", n.v));
      else if (n.t === "b") drawInline(n.k, parent.appendChild(el("strong")));
      else if (n.t === "i") drawInline(n.k, parent.appendChild(el("em")));
      else if (n.t === "a") {
        var a = el("a"); a.href = n.href; a.target = "_blank"; a.rel = "noopener noreferrer";
        drawInline(n.k, parent.appendChild(a));
      }
    }
  }

  /** One block as a node. Cost: O(its size). */
  function drawBlock(b) {
    var node, i;
    if (b.t === "p") { node = el("p"); drawInline(b.k, node); }
    else if (b.t === "h") { node = el("h" + Math.min(6, Math.max(3, b.n + 2)), "mh"); drawInline(b.k, node); }
    else if (b.t === "hr") node = el("hr");
    else if (b.t === "quote") { node = el("blockquote"); drawBlocks(b.b, node); }
    else if (b.t === "code") {
      node = el("div", "codeblock");
      var head = el("div", "codehead"); head.appendChild(el("span", "lang", b.lang));
      var cp = el("button", "copy", "Copy"); cp.type = "button"; head.appendChild(cp);
      var pre = el("pre"), code = el("code", null, b.v);
      pre.appendChild(code); node.appendChild(head); node.appendChild(pre);
    } else if (b.t === "ul" || b.t === "ol") {
      node = el(b.t);
      if (b.t === "ol" && b.start !== 1) node.start = b.start;
      for (i = 0; i < b.items.length; i++) {
        var li = el("li"), it = b.items[i];
        if (it.length && it[0].t === "p") { drawInline(it[0].k, li); drawBlocks(it.slice(1), li); }  // a tight item
        else drawBlocks(it, li);
        node.appendChild(li);
      }
    } else if (b.t === "table") {
      node = el("div", "tablewrap");
      var tb = el("table"), tr = el("tr"), r, c;
      for (c = 0; c < b.head.length; c++) { var th = el("th"); if (b.al[c]) th.style.textAlign = b.al[c]; drawInline(b.head[c], th); tr.appendChild(th); }
      tb.appendChild(el("thead")).appendChild(tr);
      var body = el("tbody");
      for (r = 0; r < b.rows.length; r++) {
        tr = el("tr");
        for (c = 0; c < b.head.length; c++) { var td = el("td"); if (b.al[c]) td.style.textAlign = b.al[c]; drawInline(b.rows[r][c] || [], td); tr.appendChild(td); }
        body.appendChild(tr);
      }
      tb.appendChild(body); node.appendChild(tb);
    } else node = el("p");
    return node;
  }

  /** Blocks into `parent`. Cost: O(size). */
  function drawBlocks(list, parent) { for (var i = 0; i < list.length; i++) parent.appendChild(drawBlock(list[i])); }

  /** Draw the whole text of an answer into `host`, replacing what it held. Cost: O(n). */
  function fullRender(host, text) {
    host.textContent = "";
    try { drawBlocks(parse(text), host); }
    catch (e) { host.textContent = text; }
    host.classList.add("rendered");
    host.removeAttribute("data-md");
    host.setAttribute("data-src", text);
  }

  /** An answer that is being written. `push` takes new text; finished blocks stay in `host` as they were
      drawn, and one element after them holds the block still being written. */
  function Stream(host) {
    this.host = host;
    this.reset();
  }

  /** Forget everything drawn: a new run, or the next turn after the agent looked something up. Cost: O(nodes). */
  Stream.prototype.reset = function () {
    this.host.textContent = "";
    this.host.classList.add("rendered");
    this.text = "";          // all that was received since the reset
    this.pending = "";       // the last line, which may still grow
    this.open = [];          // lines of the block being written
    this.fence = null;       // {ch, len, indent, code, tail} while inside a fenced block
    this.live = this.host.appendChild(el("div", "liveblock"));
  };

  /** Close the open block: draw it for good, before the live element. Cost: O(open block). */
  Stream.prototype.closeOpen = function () {
    if (!this.open.length) return;
    var list = blocks(this.open);
    this.open = [];
    this.live.textContent = "";
    for (var i = 0; i < list.length; i++) this.host.insertBefore(drawBlock(list[i]), this.live);
  };

  /** One finished line. Cost: O(len(line)) amortised, plus the block it closes. */
  Stream.prototype.line = function (l) {
    var f = this.fence;
    if (f) {
      var cm = FENCE.exec(l);
      if (cm && cm[2].charAt(0) === f.ch && cm[2].length >= f.len && !cm[3] && /^\s*[`~]+\s*$/.test(l)) { f.tail.data = ""; this.fence = null; return; }
      f.code.insertBefore(document.createTextNode(l.replace(new RegExp("^\\s{0," + f.indent + "}"), "") + "\n"), f.tail);
      return;
    }
    var m = FENCE.exec(l);
    if (m) {
      this.closeOpen();
      var node = drawBlock({ t: "code", lang: m[3] || "", v: "" });
      this.host.insertBefore(node, this.live);
      var code = node.querySelector("code"), tail = document.createTextNode("");
      code.appendChild(tail);
      this.fence = { ch: m[2].charAt(0), len: m[2].length, indent: m[1].length, code: code, tail: tail };
      return;
    }
    if (BLANK.test(l)) { this.closeOpen(); return; }
    this.open.push(l);
    if (this.open.length >= MAX_OPEN) this.closeOpen();
  };

  /** New text of the answer. Cost: O(its length + the open block). */
  Stream.prototype.push = function (chunk) {
    this.text += chunk;
    var parts = (this.pending + chunk).split("\n");
    this.pending = parts.pop();
    for (var i = 0; i < parts.length; i++) this.line(parts[i].replace(/\r$/, ""));
    if (this.fence) { this.fence.tail.data = this.pending; return; }
    var lines = this.pending ? this.open.concat([this.pending]) : this.open;
    this.live.textContent = "";
    var list = blocks(lines);
    for (var j = 0; j < list.length; j++) this.live.appendChild(drawBlock(list[j]));
  };

  /* ------------------------------------------------------------------ the chat */

  var chat = document.getElementById("chat");
  if (!chat) return;
  var conv = chat.getAttribute("data-conv"), csrf = chat.getAttribute("data-csrf");
  var log = document.getElementById("log"), col = log.firstElementChild;
  var form = document.getElementById("composer"), box = document.getElementById("q");
  var stopBtn = document.getElementById("stop"), sendBtn = form.querySelector(".send");
  var statusEl = document.getElementById("status");
  var coarse = window.matchMedia && window.matchMedia("(pointer: coarse)").matches;
  var running = false, source = null, stream = null, liveEl = null, queue = [], frame = 0, started = 0, tick = 0, acts = 0, lastBubble = null;
  var jump = el("button", "jump", "Latest"); jump.type = "button"; jump.hidden = true; chat.appendChild(jump);

  /** A short message that goes away by itself. Cost: O(1). */
  function toast(msg) {
    var t = el("div", "toast", msg); document.body.appendChild(t); setTimeout(function () { t.remove(); }, 1800);
  }

  /** Cost: O(1). */
  function nearBottom() {
    var d = document.documentElement;
    return d.scrollHeight - (window.scrollY + window.innerHeight) < 140;
  }

  /** Cost: O(1). */
  function scrollDown() {
    window.scrollTo({ top: document.documentElement.scrollHeight, behavior: "auto" });
    jump.hidden = true;
  }

  window.addEventListener("scroll", function () { jump.hidden = !running || nearBottom(); }, { passive: true });
  jump.addEventListener("click", scrollDown);

  /** A button that copies an answer's text. Cost: O(1). */
  function addCopy(host) {
    if (!host.parentNode || host.parentNode.querySelector(".msg-copy")) return;
    var b = el("button", "msg-copy", "Copy answer"); b.type = "button";
    host.parentNode.appendChild(b);
  }

  /** Format every message that came with the page. Cost: O(total characters shown). */
  function renderHistory() {
    var all = col.querySelectorAll(".md[data-md]");
    for (var i = 0; i < all.length; i++) { fullRender(all[i], all[i].textContent); addCopy(all[i]); }
  }

  /** Cost: O(1). */
  function setRunning(on) {
    running = on;
    chat.setAttribute("data-streaming", on ? "1" : "0");
    stopBtn.hidden = !on; sendBtn.hidden = on;
    box.disabled = false;
    if (!on) { jump.hidden = true; clearInterval(tick); }
  }

  /** The words next to the dots: where the run is, and for how long. Cost: O(1). */
  function waitText(msg) {
    var w = document.getElementById("waitmsg");
    if (w) w.textContent = msg + (started ? " · " + Math.round((Date.now() - started) / 1000) + " s" : "");
  }

  var waitWord = "Waiting for an agent";

  /** The place the answer appears; made when a question is sent, or found when the page came with one running.
      Cost: O(1). */
  function startLive() {
    liveEl = document.getElementById("live");
    if (!liveEl) {
      liveEl = el("article", "m ai live"); liveEl.id = "live";
      liveEl.innerHTML = '<div class="who" aria-hidden="true">AI</div><div class="body"><div class="acts" id="acts"></div><div class="md" id="answer"></div><div class="wait" id="wait"><span class="dots"><i></i><i></i><i></i></span><span id="waitmsg"></span></div></div>';
      col.appendChild(liveEl);
    }
    stream = new Stream(document.getElementById("answer"));
    acts = 0; waitWord = "Waiting for an agent"; started = Date.now();
    clearInterval(tick); tick = setInterval(function () { waitText(waitWord); }, 1000); waitText(waitWord);
  }

  /** Draw what has gathered, once per frame; stay at the bottom if the reader is there. Cost: O(open block). */
  function flushNow() {
    if (frame) { cancelAnimationFrame(frame); frame = 0; }
    if (!queue.length) return;
    var stick = nearBottom(), t = queue.join("");
    queue.length = 0;
    if (t) stream.push(t);
    var wait = document.getElementById("wait");
    if (wait) wait.hidden = !!stream.text;
    if (stick) scrollDown(); else if (running) jump.hidden = false;
  }

  /** Cost: O(1). */
  function schedule() { if (!frame) frame = requestAnimationFrame(function () { frame = 0; flushNow(); }); }

  /** A line of what the agent is doing. Cost: O(1). */
  function addAct(name, text, note) {
    var box = document.getElementById("acts"); if (!box) return;
    var a = el("div", note ? "act note" : "act");
    if (note) a.textContent = text;
    else { a.appendChild(el("span", "tn", String(name).replace(/^mcp__[a-z0-9_-]*?__/i, ""))); if (text) a.appendChild(el("code", null, text)); }
    box.appendChild(a); acts++;
    if (box.children.length > 200) box.removeChild(box.firstChild);
  }

  /** What was said before the agent looked something up is not the answer: it becomes a line of the log. Cost: O(len). */
  function demote() {
    var t = stream.text.trim();
    if (t) addAct("", t.length > 220 ? t.slice(0, 220) + "…" : t, true);
    stream.reset();
    var wait = document.getElementById("wait"); if (wait) wait.hidden = false;
  }

  /** Cost: O(pieces in the batch). */
  function onFrames(list) {
    for (var i = 0; i < list.length; i++) {
      var f = list[i];
      if (f.k === "text") { queue.push(f.t); }
      else if (f.k === "start") { flushNow(); stream.reset(); document.getElementById("acts").textContent = ""; acts = 0; waitWord = "Reading the code"; waitText(waitWord); }
      else if (f.k === "tool") { flushNow(); demote(); addAct(f.n, f.t, false); waitWord = "Looking things up"; waitText(waitWord); }
    }
    schedule();
  }

  /** The acts of a finished answer fold into one line. Cost: O(acts). */
  function foldActs() {
    var box = document.getElementById("acts"); if (!box) return;
    if (!acts) { box.remove(); return; }
    var d = el("details", "acts-done"), s = el("summary", null, "Looked at " + acts + (acts === 1 ? " thing" : " things"));
    d.appendChild(s);
    while (box.firstChild) d.appendChild(box.firstChild);
    box.parentNode.replaceChild(d, box);
  }

  /** Close the live answer: it becomes an ordinary message. Cost: O(n) for the last full reading. */
  function settle(answer) {
    flushNow();
    foldActs();
    var wait = document.getElementById("wait"); if (wait) wait.remove();
    var ans = document.getElementById("answer");
    if (ans) { fullRender(ans, answer != null ? answer : (stream ? stream.text : "")); addCopy(ans); ans.removeAttribute("id"); }
    if (liveEl) { liveEl.classList.remove("live"); liveEl.removeAttribute("id"); }
    liveEl = null; stream = null;
  }

  /** A failure in place of an answer, with a way to try again. Cost: O(1). */
  function fail(message, retry) {
    flushNow();
    if (liveEl) { liveEl.remove(); liveEl = null; stream = null; }
    var n = el("div", "notice warn", message + " ");
    if (retry) {
      var b = el("button", "btn small", "Ask again"); b.type = "button";
      b.addEventListener("click", function () { n.remove(); post("/ask/" + conv + "/retry", ""); });
      n.appendChild(b);
    }
    col.appendChild(n);
    setRunning(false);
    scrollDown();
  }

  /** The end of an answer, as the server says it. Cost: as `settle`. */
  function onEnd(e) {
    if (source) { source.close(); source = null; }
    if (e.k === "done") {
      settle(e.answer); setRunning(false);
      statusEl.textContent = ""; setTimeout(function () { statusEl.textContent = "Answer ready"; }, 60);
      if (!coarse) box.focus();
    }
    else if (e.k === "failed") fail(e.message, true);
    else if (e.k === "stopped") {
      var kept = stream && stream.text.trim();
      if (kept) { settle(stream.text); col.appendChild(el("p", "muted small stopped", "Stopped.")); setRunning(false); }
      else fail("You stopped it.", true);
    } else { location.reload(); }   // nothing is being written any more: the saved conversation is the truth
  }

  /** Listen for the answer from piece `from` on. The browser reconnects by itself and resumes from the last
      event id. Cost: O(1) to open; the pieces are handled as they come. */
  function attach(from) {
    if (source) source.close();
    source = new EventSource("/ask/" + conv + "/stream?from=" + from);
    source.addEventListener("f", function (ev) { try { onFrames(JSON.parse(ev.data)); } catch (x) { /* a bad piece is skipped */ } });
    source.addEventListener("end", function (ev) { try { onEnd(JSON.parse(ev.data)); } catch (x) { location.reload(); } });
    source.onerror = function () { if (running) { waitWord = "Reconnecting"; waitText(waitWord); } };
  }

  /** POST to the server as the script; the answer to a question or a retry is 202 and then comes by `attach`.
      Cost: O(1) plus the request. */
  function post(url, text, onBad) {
    document.getElementById("empty") && document.getElementById("empty").remove();
    var old = document.getElementById("cut"); if (old) old.remove();
    startLive(); setRunning(true); scrollDown();
    fetch(url, {
      method: "POST", credentials: "same-origin",
      headers: { "Content-Type": "application/x-www-form-urlencoded", "X-Requested-With": "fetch" },
      body: "csrf=" + encodeURIComponent(csrf) + (text ? "&text=" + encodeURIComponent(text) : "")
    }).then(function (r) {
      return r.json().then(function (j) { return { s: r.status, j: j }; }, function () { return { s: r.status, j: {} }; });
    }).then(function (x) {
      if (x.s === 202) attach(0);
      else { if (onBad) onBad(); fail(x.j.error || "That did not work. Try again in a moment.", false); }
    }).catch(function () { if (onBad) onBad(); fail("The connection failed. Check it and try again.", false); });
  }

  /** Send a question: it shows at once, and the answer starts to appear when the agent has begun. Cost: O(len). */
  function send(text) {
    text = String(text).trim();
    if (!text || running) return;
    lastBubble = el("article", "m me"); lastBubble.appendChild(el("div", "bubble", text)); col.appendChild(lastBubble);
    var mine = lastBubble;
    box.value = ""; autosize(); try { sessionStorage.removeItem("ask-draft-" + conv); } catch (e) { /* private mode */ }
    post("/ask/" + conv + "/say", text, function () { mine.remove(); if (!box.value) { box.value = text; autosize(); } });
  }

  /** Grow the box with what is typed, up to a limit. Cost: O(1) layout. */
  function autosize() { box.style.height = "auto"; box.style.height = Math.min(box.scrollHeight, 220) + "px"; }

  form.addEventListener("submit", function (e) { e.preventDefault(); e.stopPropagation(); send(box.value); });
  box.addEventListener("input", function () {
    autosize();
    try { sessionStorage.setItem("ask-draft-" + conv, box.value); } catch (e) { /* private mode */ }
  });
  box.addEventListener("keydown", function (e) {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing && !coarse) { e.preventDefault(); send(box.value); }
  });
  stopBtn.addEventListener("click", function () {
    waitWord = "Stopping"; waitText(waitWord);
    fetch("/ask/" + conv + "/stop", {
      method: "POST", credentials: "same-origin",
      headers: { "Content-Type": "application/x-www-form-urlencoded", "X-Requested-With": "fetch" },
      body: "csrf=" + encodeURIComponent(csrf)
    }).catch(function () { /* the stream tells how it ended */ });
  });

  // a retry from the notice the server drew (an answer that was cut off): the same path as a failed one
  var retry = document.getElementById("retry");
  if (retry) retry.addEventListener("click", function (e) { e.preventDefault(); e.stopPropagation(); post("/ask/" + conv + "/retry", ""); });

  // starting points, copying, and the code blocks' buttons
  var starters = document.getElementById("starters");
  if (starters) { starters.hidden = false; starters.addEventListener("click", function (e) { var b = e.target.closest("[data-ask]"); if (b) send(b.getAttribute("data-ask")); }); }
  /** Copy `text`, and say so on the button that asked. Cost: O(len). */
  function copy(btn, text, label) {
    if (!navigator.clipboard) return toast("Copying is not available here");
    navigator.clipboard.writeText(text).then(function () { btn.textContent = "Copied"; setTimeout(function () { btn.textContent = label; }, 1500); }, function () { toast("Could not copy"); });
  }
  col.addEventListener("click", function (e) {
    var cp = e.target.closest(".copy"), all = e.target.closest(".msg-copy");
    if (cp) copy(cp, cp.closest(".codeblock").querySelector("code").textContent, "Copy");
    else if (all) copy(all, all.parentNode.querySelector(".md").getAttribute("data-src") || "", "Copy answer");
  });

  renderHistory();
  autosize();
  try { var draft = sessionStorage.getItem("ask-draft-" + conv); if (draft && !box.value) { box.value = draft; autosize(); } } catch (e) { /* private mode */ }
  if (chat.getAttribute("data-streaming") === "1") { startLive(); setRunning(true); attach(0); }
  scrollDown();
  if (!coarse) box.focus();
})();
