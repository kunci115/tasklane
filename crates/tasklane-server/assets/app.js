/* tasklane console: small enhancements only. Every page works without this file. */
(function () {
  var root = document.documentElement;
  // theme: stored choice, otherwise the system setting (handled in CSS)
  // both looks are designed; with no stored choice the CSS follows the system setting
  try { var t = localStorage.getItem("tl-theme"); if (t) root.setAttribute("data-theme", t); } catch (e) {}
  document.addEventListener("click", function (e) {
    var b = e.target.closest("[data-theme-toggle]");
    if (b) {
      var cur = root.getAttribute("data-theme");
      var dark = cur ? cur === "dark" : !!(window.matchMedia && matchMedia("(prefers-color-scheme: dark)").matches);
      var next = dark ? "light" : "dark";
      root.setAttribute("data-theme", next);
      try { localStorage.setItem("tl-theme", next); } catch (e2) {}
    }
    var c = e.target.closest("[data-confirm]");
    if (c && !window.confirm(c.getAttribute("data-confirm"))) { e.preventDefault(); }
    var cp = e.target.closest("[data-copy]");
    if (cp) { navigator.clipboard && navigator.clipboard.writeText(cp.getAttribute("data-copy")); toast("Copied"); }
    var ex = e.target.closest("[data-expand-all]");
    if (ex) { document.querySelectorAll(ex.getAttribute("data-expand-all") + " details").forEach(function (d) { d.open = ex.dataset.state !== "open"; }); ex.dataset.state = ex.dataset.state === "open" ? "" : "open"; }
  });
  // a choice that applies as soon as it is made; the form's button does the same without this file
  document.addEventListener("change", function (e) {
    var s = e.target.closest("[data-submit-on-change]");
    if (s && s.form) s.form.submit();
  });
  // Approve of a change that needs care turns on once the end of the change has been on screen. Without this file the
  // button works at once, so a page is never stuck.
  document.querySelectorAll("[data-gate]").forEach(function (btn) {
    var end = document.getElementById(btn.getAttribute("data-gate"));
    var hint = document.querySelector("[data-gate-hint]");
    if (!end || !("IntersectionObserver" in window)) return;
    btn.disabled = true; if (hint) hint.hidden = false;
    var io = new IntersectionObserver(function (es) {
      if (es.some(function (e) { return e.isIntersecting; })) {
        btn.disabled = false; if (hint) hint.textContent = "You have seen the whole change."; io.disconnect();
      }
    });
    io.observe(end);
  });
  // a box that sends its form on Enter (Shift and Enter make a new line); a phone's Enter stays a new line
  document.addEventListener("keydown", function (e) {
    var box = e.target.closest && e.target.closest("[data-submit-on-enter]");
    if (!box || e.key !== "Enter" || e.shiftKey || e.isComposing) return;
    if (window.matchMedia && window.matchMedia("(pointer: coarse)").matches) return;
    if (box.form && box.value.trim() && box.form.requestSubmit) { e.preventDefault(); box.form.requestSubmit(); }
  });
  // double submit guard: a form posts once
  document.addEventListener("submit", function (e) {
    var f = e.target;
    if (f.dataset.busy) { e.preventDefault(); return; }
    f.dataset.busy = "1";
    f.querySelectorAll("button").forEach(function (b) { setTimeout(function () { b.disabled = true; }, 0); });
  });
  function toast(msg, bad) {
    var el = document.createElement("div"); el.className = "toast" + (bad ? " bad" : ""); el.textContent = msg;
    document.body.appendChild(el); setTimeout(function () { el.remove(); }, 2600);
  }
  // live regions: re-fetch an HTML fragment while the tab is visible
  document.querySelectorAll("[data-live]").forEach(function (el) {
    var url = el.getAttribute("data-live"), every = parseInt(el.getAttribute("data-every") || "5000", 10), busy = false;
    var keep = el.hasAttribute("data-keep");
    function tick() {
      if (document.hidden || busy) return;
      busy = true;
      fetch(url, { credentials: "same-origin", headers: { "X-Requested-With": "live" } }).then(function (r) {
        if (r.redirected || r.status === 401 || r.status === 303) { location.reload(); return null; }
        return r.ok ? r.text() : null;
      }).then(function (html) {
        if (html !== null && html !== el.__last) {
          // data-keep: the region may hold a form somebody is typing in. What the page already shows is left alone
          // (the first poll would otherwise replace it with the same thing and empty the box); only a fragment that
          // differs from what is shown replaces it, which is how a card appears or goes away.
          if (keep) {
            var probe = document.createElement("div");
            probe.innerHTML = html;
            if (probe.innerHTML === el.innerHTML) { el.__last = html; return; }
          }
          // a live log follows its tail, unless the person scrolled up to read
          var pin = el.classList.contains("livelog") && (el.__last === undefined || el.scrollTop + el.clientHeight >= el.scrollHeight - 4);
          el.innerHTML = html; el.__last = html;
          if (pin) el.scrollTop = el.scrollHeight;
        }
      }).catch(function () {}).then(function () { busy = false; });
    }
    setInterval(tick, every);
    if (el.hasAttribute("data-now")) tick();
    document.addEventListener("visibilitychange", function () { if (!document.hidden) tick(); });
  });
  // a page whose main parts are drawn once: load it again when what they depend on changed, so a decision that is
  // asked for appears by itself. Never over something being typed: then say so and let the person choose.
  document.querySelectorAll("[data-watch]").forEach(function (el) {
    var url = el.getAttribute("data-watch"), seen = el.getAttribute("data-stamp"), busy = false, told = false;
    function typing() {
      return Array.prototype.some.call(document.querySelectorAll("textarea, input[type=text]"), function (f) { return f.value !== f.defaultValue; });
    }
    function tick() {
      if (document.hidden || busy || told) return;
      busy = true;
      fetch(url, { credentials: "same-origin", headers: { "X-Requested-With": "live" } }).then(function (r) {
        if (r.redirected || r.status === 401) { location.reload(); return null; }
        return r.ok ? r.text() : null;
      }).then(function (now) {
        var probe = document.createElement("div");
        probe.innerHTML = now === null ? "" : now;
        if (now === null || probe.textContent === seen) return;
        if (!typing()) { location.reload(); return; }
        told = true;
        var note = document.createElement("div"); note.className = "notice warn";
        note.textContent = "This ticket changed. ";
        var again = document.createElement("button"); again.type = "button"; again.className = "btn small"; again.textContent = "Show it";
        again.addEventListener("click", function () { location.reload(); });
        note.appendChild(again); el.parentNode.insertBefore(note, el);
      }).catch(function () {}).then(function () { busy = false; });
    }
    setInterval(tick, 4000);
    document.addEventListener("visibilitychange", function () { if (!document.hidden) tick(); });
  });
  // relative filter on tables / lists
  document.querySelectorAll("[data-filter]").forEach(function (inp) {
    inp.addEventListener("input", function () {
      var q = inp.value.toLowerCase(), sel = inp.getAttribute("data-filter");
      document.querySelectorAll(sel).forEach(function (row) { row.style.display = row.textContent.toLowerCase().indexOf(q) >= 0 ? "" : "none"; });
    });
  });
  // a form that only hands the browser on to another site (the GitHub App creation) submits itself
  document.querySelectorAll("form[data-autosubmit]").forEach(function (f) { setTimeout(function () { f.submit(); }, 150); });
  // segmented controls submit their form on choice
  document.querySelectorAll("form[data-auto] select").forEach(function (s) { s.addEventListener("change", function () { s.form.submit(); }); });
})();
