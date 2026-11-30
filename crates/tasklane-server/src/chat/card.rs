//! The approval request as a person reads it on a phone.
//!
//! A plan is free text from the model: a sentence or two, then often labelled parts ("Scope: ...", "Steps: (1) ...
//! (2) ...") or bullets, all in one paragraph. The request used to flatten it into one line and cut it at 600
//! characters, often in the middle of a sentence. It is now read into an outline (a lead, then labelled lists) and
//! drawn twice from it: as Telegram's HTML (bold labels, file names in monospace so that `status.md` is not turned
//! into a link, the detail in a quote that folds up until it is tapped) and as plain text, which is what a channel
//! without rich text gets and what is sent instead when Telegram refuses the HTML. Nothing is summarised: a plan is
//! cut only when it is very long, at a sentence, and the cut says how much is left on the ticket.
//!
//! Above the plan sit the three facts a person decides on, one short line each: the level and who may decide it,
//! why a person is needed, and where the ticket came from (an AI tool, a security alert, an app's report, the console,
//! a chat, a GitHub issue).
//!
//! Cost: a request is read and drawn in one pass over the first `PLAN_READ` characters of its plan, so it is O(P)
//! with P at most 6000, a constant bound: every function below is linear in its argument and none calls another in a
//! loop over the same text. docs/design/10-quiet-notifications.md.

use super::Req;

/// How much of a plan is read; the rest is on the ticket page. It bounds the cost of everything below.
const PLAN_READ: usize = 6000;
/// The lead: at most `LEAD_SENTENCES` whole sentences, up to this many characters (the first one always, cut at a
/// word when it is longer).
const LEAD_CHARS: usize = 240;
const LEAD_SENTENCES: usize = 2;
/// One list item: whole sentences up to this many characters. A step with several sentences keeps its constraints
/// ("Don't merge or push"); the detail as a whole is still bounded by `DETAIL_CHARS`.
const ITEM_CHARS: usize = 400;
/// Items drawn under one label, and under all of them. What is left out is counted, never hidden.
const ITEMS_PER_PART: usize = 8;
const ITEMS_IN_ALL: usize = 14;
/// Characters of labels and items drawn in all. With the last item (at most `ITEM_CHARS`) this bounds the detail, and
/// the rest of a message is bounded too, so a request is under about 3400 characters whatever the plan says.
const DETAIL_CHARS: usize = 1800;
/// A label is cut to this many characters.
const LABEL_CHARS: usize = 60;
const TITLE_CHARS: usize = 120;
const WHY_CHARS: usize = 200;
/// A detail of more lines than this is folded up in Telegram until it is tapped.
const FOLD_AFTER: usize = 4;

/// A message: the plain text every channel can show and, when there is one, the same in Telegram's HTML.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Msg {
    pub text: String,
    pub html: Option<String>,
}

impl Msg {
    /// Cost: O(len).
    pub(super) fn plain(text: impl Into<String>) -> Msg {
        Msg {
            text: text.into(),
            html: None,
        }
    }
}

/// A request for approval: where it is (`org/repo #3`, never an internal id), what it is, the level and who may
/// decide it, why a person is needed, where it came from, the plan, and where to read more. `head` is the first line
/// ("🔔 Needs your approval", "✅ Approved by pat"), `foot` an optional last one. No hash.
/// Cost: O(P) for the first P characters of the plan, at most `PLAN_READ`; the rest of the message is O(1).
pub(super) fn request(r: &Req, head: &str, link: Option<&str>, foot: Option<&str>) -> Msg {
    let outline = outline(r.plan.as_deref().unwrap_or_default());
    let detail = detail(&outline.parts);
    let title = r
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| cut_words(t, TITLE_CHARS));
    let facts = facts(r);

    let mut plain = format!("{head}\n\n{} #{}", r.service, r.ext);
    if let Some(t) = &title {
        plain += &format!("\n{t}");
    }
    if !facts.is_empty() {
        plain += &format!("\n\n{}", facts.plain());
    }
    if !outline.lead.is_empty() {
        plain += &format!("\n\n{}", outline.lead);
    }
    if !detail.parts.is_empty() {
        plain += &format!("\n\n{}", detail.plain());
    }
    if let Some(l) = link {
        plain += &format!("\n\nDetails: {l}");
    }
    if let Some(f) = foot {
        plain += &format!("\n\n{f}");
    }

    let mut html = format!(
        "<b>{}</b>\n\n<b>{} #{}</b>",
        esc(head),
        esc(&r.service),
        esc(&r.ext)
    );
    if let Some(t) = &title {
        html += &format!("\n{}", inline_html(t));
    }
    if !facts.is_empty() {
        html += &format!("\n\n{}", facts.html());
    }
    if !outline.lead.is_empty() {
        html += &format!("\n\n{}", inline_html(&outline.lead));
    }
    if !detail.parts.is_empty() {
        html += &format!("\n\n{}", detail.html());
    }
    if let Some(l) = link {
        html += &format!("\n\n🔗 <a href=\"{}\">Open the ticket</a>", attr(l));
    }
    if let Some(f) = foot {
        html += &format!("\n\n<i>{}</i>", esc(f));
    }
    Msg {
        text: plain,
        html: Some(html),
    }
}

// ---- the facts above the plan

/// What a person decides on: the level and who may decide it, why a person is needed, where the ticket came from.
struct Facts {
    level: Option<i16>,
    why: String,
    from: String,
}

/// The facts of a request. A repository that asks before it changes anything says that, instead of a risk. A ticket
/// with no level yet (it should not be waiting) is not shown as "level 0". Cost: O(1): the reasons are a handful and
/// are cut.
fn facts(r: &Req) -> Facts {
    let why = if !r.reasons.is_empty() {
        cut_words(&r.reasons.join(", "), WHY_CHARS)
    } else if r.mode != "full" {
        "this repository asks before it changes anything".to_string()
    } else if r.level.is_none() {
        "a person is needed".to_string()
    } else {
        String::new()
    };
    Facts {
        level: r.level,
        why,
        from: origin(r.reporter.as_deref(), r.platform.as_deref()),
    }
}

/// Where a ticket came from, in words, from how it was made: `mcp:<who>` is a person's AI tool, `alert:<source>` a
/// security alert, `telegram:<id>` a chat, `console:<who>` the console, an app's report carries its platform, and a
/// ticket with no reporter began as a GitHub issue. Cost: O(1).
fn origin(reporter: Option<&str>, platform: Option<&str>) -> String {
    if let Some(p) = platform.filter(|p| !p.is_empty()) {
        return format!("app report · {p}");
    }
    let who = |s: &str| {
        let s = s.strip_prefix("console:").unwrap_or(s);
        cut_words(s.strip_prefix("github:").unwrap_or(s), 40)
    };
    match reporter.map(str::trim).filter(|s| !s.is_empty()) {
        None => "GitHub issue".to_string(),
        Some(r) => match r.split_once(':') {
            Some(("mcp", w)) => format!("AI tool (MCP) · {}", who(w)),
            Some(("alert", s)) => format!("security alert · {}", cut_words(s, 40)),
            Some(("telegram", _)) => "Telegram chat".to_string(),
            Some(("console", w)) => format!("console · {}", cut_words(w, 40)),
            _ => cut_words(r, 40),
        },
    }
}

/// Who may decide a level, as `approval::role_allows` has it: a team approver up to level 2, the owner at any.
/// Cost: O(1).
fn who_decides(level: i16) -> &'static str {
    if level >= 3 {
        "owner only"
    } else {
        "team approver or owner"
    }
}

/// Cost: O(1).
fn dot(level: i16) -> &'static str {
    match level {
        1 => "🟢",
        2 => "🟡",
        _ => "🔴",
    }
}

impl Facts {
    /// Cost: O(1).
    fn is_empty(&self) -> bool {
        self.level.is_none() && self.why.is_empty() && self.from.is_empty()
    }

    /// Cost: O(1).
    fn plain(&self) -> String {
        let mut lines: Vec<String> = vec![];
        if let Some(l) = self.level {
            lines.push(format!("{} Level {l} · {}", dot(l), who_decides(l)));
        }
        if !self.why.is_empty() {
            lines.push(format!("Why: {}", self.why));
        }
        if !self.from.is_empty() {
            lines.push(format!("From: {}", self.from));
        }
        lines.join("\n")
    }

    /// Cost: O(1).
    fn html(&self) -> String {
        let mut lines: Vec<String> = vec![];
        if let Some(l) = self.level {
            lines.push(format!(
                "{} <b>Level {l}</b> · {}",
                dot(l),
                esc(who_decides(l))
            ));
        }
        if !self.why.is_empty() {
            lines.push(format!("<b>Why</b> {}", esc(&self.why)));
        }
        if !self.from.is_empty() {
            lines.push(format!("<b>From</b> {}", esc(&self.from)));
        }
        lines.join("\n")
    }
}

// ---- the plan read into an outline

/// What a plan says: a lead, then lists under labels.
#[derive(Debug, Default, PartialEq)]
struct Outline {
    /// The first sentences: what the change is.
    lead: String,
    /// What follows, in the order written.
    parts: Vec<Part>,
}

#[derive(Debug, PartialEq)]
struct Part {
    label: Option<String>,
    numbered: bool,
    items: Vec<String>,
}

/// Labels a plan puts in front of a list, in the two languages tickets are written in (lower case). A constant set.
const LABELS: &[&str] = &[
    "scope",
    "steps",
    "next steps",
    "assumption",
    "assumptions",
    "risk",
    "risks",
    "note",
    "notes",
    "out of scope",
    "questions",
    "rollback",
    "tests",
    "testing",
    "verification",
    "impact",
    "changes",
    "approach",
    "cakupan",
    "langkah",
    "langkah-langkah",
    "asumsi",
    "risiko",
    "catatan",
    "di luar cakupan",
    "pertanyaan",
    "uji",
    "pengujian",
    "verifikasi",
    "dampak",
    "perubahan",
    "pendekatan",
];

/// A plan read into its lead and lists. Cost: O(P) for the first P characters, at most `PLAN_READ`.
fn outline(plan: &str) -> Outline {
    let read: String = plan.chars().take(PLAN_READ).collect();
    let mut lead: Vec<String> = vec![];
    let mut parts: Vec<Part> = vec![];
    for piece in pieces(&read) {
        match piece {
            Piece::Label(label) => parts.push(Part {
                label: Some(label),
                numbered: false,
                items: vec![],
            }),
            Piece::Item { text, numbered } => {
                if parts.is_empty() {
                    parts.push(Part {
                        label: None,
                        numbered,
                        items: vec![],
                    });
                }
                if let Some(part) = parts.last_mut() {
                    if part.items.is_empty() {
                        part.numbered = numbered;
                    }
                    part.items.push(text);
                }
            }
            Piece::Text(s) => match parts.last_mut() {
                None => lead.push(s),
                // a sentence after the last step goes on with that step, it is not a step of its own
                Some(part) if part.numbered && !part.items.is_empty() => {
                    if let Some(last) = part.items.last_mut() {
                        last.push(' ');
                        last.push_str(&s);
                    }
                }
                Some(part) => part.items.push(s),
            },
        }
    }
    // the lead is the first sentences that fit; the others open a list of their own, with no label
    let (mut shown, mut rest, mut chars) = (vec![], vec![], 0usize);
    for (k, s) in lead.into_iter().enumerate() {
        let n = s.chars().count();
        if rest.is_empty() && (k == 0 || (k < LEAD_SENTENCES && chars + 1 + n <= LEAD_CHARS)) {
            chars += n + 1;
            shown.push(s);
        } else {
            rest.push(s);
        }
    }
    if !rest.is_empty() {
        parts.insert(
            0,
            Part {
                label: None,
                numbered: false,
                items: rest,
            },
        );
    }
    Outline {
        lead: cut_words(&shown.join(" "), LEAD_CHARS),
        parts: parts.into_iter().filter(|p| !p.items.is_empty()).collect(),
    }
}

enum Piece {
    Label(String),
    Item { text: String, numbered: bool },
    Text(String),
}

enum Block {
    Heading(String),
    Bullet { text: String, numbered: bool },
    Para(String),
}

/// A plan as labels, items and sentences, in order. Cost: O(len).
fn pieces(plan: &str) -> Vec<Piece> {
    let mut out = vec![];
    for block in blocks(plan) {
        match block {
            Block::Heading(h) => out.push(Piece::Label(upper_first(&h))),
            Block::Bullet { text, numbered } => out.push(Piece::Item { text, numbered }),
            Block::Para(p) => para_pieces(&p, &mut out),
        }
    }
    out
}

/// A plan line by line: headings ("Findings:"), bullets and numbered lines, and paragraphs. A line that does not end a
/// sentence goes on into the next one (a plan wrapped by hand is one sentence, not two). Fences and table rows are not
/// sentences and are left out. Cost: O(len): each line is looked at a constant number of times.
fn blocks(plan: &str) -> Vec<Block> {
    let mut out: Vec<Block> = vec![];
    // the line before was empty: what follows starts a paragraph
    let mut gap = true;
    for raw in plan.lines() {
        let owned = raw.replace("**", "").replace("__", "");
        // the spaces inside a line are made single: a plan wrapped by hand keeps no double spaces
        let squeezed = owned.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = squeezed.as_str();
        if line.is_empty() {
            gap = true;
            continue;
        }
        if line.starts_with("```") || line.starts_with('|') {
            continue;
        }
        let indented = owned.starts_with("  ") || owned.starts_with('\t');
        if let Some(h) = heading(line) {
            out.push(Block::Heading(h));
        } else if let Some((text, numbered)) = bullet(line) {
            out.push(Block::Bullet { text, numbered });
        } else {
            match out.last_mut() {
                // a line indented under a bullet carries it on
                Some(Block::Bullet { text, .. }) if indented && !gap => {
                    text.push(' ');
                    text.push_str(line);
                }
                Some(Block::Para(p)) if !gap && !p.ends_with(['.', '!', '?', ':', ';']) => {
                    p.push(' ');
                    p.push_str(line);
                }
                _ => out.push(Block::Para(line.to_string())),
            }
        }
        gap = false;
    }
    out
}

/// A short line that only names what follows: "Steps:", "Hasil pembacaan:", "## Findings". Cost: O(len).
fn heading(line: &str) -> Option<String> {
    let text = line.trim_start_matches('#');
    let marked = text.len() != line.len();
    let named = line.trim_end().ends_with(':');
    let text = text.trim().trim_end_matches(':').trim();
    if text.is_empty() || text.chars().count() > 60 || text.contains(". ") {
        return None;
    }
    (marked || named).then(|| text.to_string())
}

/// A bullet ("- ", "* ", "• ") or a numbered line ("3. ", "3) "): its text and whether it was numbered. Cost: O(len).
fn bullet(line: &str) -> Option<(String, bool)> {
    for mark in ["- ", "* ", "• ", "– "] {
        if let Some(t) = line.strip_prefix(mark) {
            return Some((t.trim().to_string(), false));
        }
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if (1..=2).contains(&digits) {
        let rest = &line[digits..];
        if let Some(t) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some((t.trim().to_string(), true));
        }
    }
    None
}

/// A paragraph split at the labels written inside it ("... Scope: ... Steps: (1) ... (2) ..."), at its numbered
/// markers and at the ends of its sentences. Each pass over the rest of the text ends at the label it finds and the
/// next starts after it, so the text is read once. Cost: O(len).
fn para_pieces(p: &str, out: &mut Vec<Piece>) {
    let mut rest = p;
    while let Some((start, end, label)) = find_label(rest) {
        text_pieces(&rest[..start], out);
        out.push(Piece::Label(upper_first(&label)));
        rest = &rest[end..];
    }
    text_pieces(rest, out);
}

/// Cost: O(len).
fn text_pieces(s: &str, out: &mut Vec<Piece>) {
    let s = s.trim();
    if s.is_empty() {
        return;
    }
    if let Some((before, items)) = numbered(s) {
        out.extend(sentences(&before).into_iter().map(Piece::Text));
        out.extend(items.into_iter().map(|text| Piece::Item {
            text,
            numbered: true,
        }));
    } else {
        out.extend(sentences(s).into_iter().map(Piece::Text));
    }
}

/// The first known label that begins a sentence ("Scope:", "Langkah:"): where it starts, where the text after it
/// starts, and the label as written. One pass: where the sentence being read began is kept as the pass goes, so no
/// colon makes it look back. Cost: O(len) (a colon after a short word is compared with the constant set of labels).
fn find_label(s: &str) -> Option<(usize, usize, String)> {
    // where the sentence being read began: after the last ". ", "! " or "? "
    let mut from = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '.' | '!' | '?' if chars.peek().map(|x| x.1) == Some(' ') => from = i + 2,
            ':' => {
                let candidate = s[from..i].trim_start();
                if !candidate.is_empty()
                    && candidate.len() <= 24
                    && LABELS.contains(&candidate.to_lowercase().as_str())
                {
                    return Some((i - candidate.len(), i + 1, candidate.to_string()));
                }
            }
            _ => {}
        }
    }
    None
}

/// The two ways item `n` is marked: "(n)" and "n)". Cost: O(1).
fn markers(n: usize) -> [String; 2] {
    [format!("({n})"), format!("{n})")]
}

/// A run "(1) ... (2) ..." or "1) ... 2) ...": the text before it and the items. None unless there are at least two.
/// One pass: the marker of the next number is looked for only where a word starts. Cost: O(len).
fn numbered(s: &str) -> Option<(String, Vec<String>)> {
    // where each marker found starts and where the text after it starts
    let mut marks: Vec<(usize, usize)> = vec![];
    let mut want = markers(1);
    let mut prev = ' ';
    for (i, c) in s.char_indices() {
        if prev == ' ' {
            let rest = &s[i..];
            if let Some(found) = want.iter().find(|m| rest.starts_with(m.as_str())) {
                marks.push((i, i + found.len()));
                want = markers(marks.len() + 1);
            }
        }
        prev = c;
    }
    if marks.len() < 2 {
        return None;
    }
    let before = s[..marks[0].0].trim().to_string();
    let items = marks
        .iter()
        .enumerate()
        .map(|(k, m)| {
            let end = marks.get(k + 1).map_or(s.len(), |next| next.0);
            s[m.1..end].trim().to_string()
        })
        .filter(|t| !t.is_empty())
        .collect();
    Some((before, items))
}

/// A text in sentences: a break is ".", "!" or "?", a space, and something that starts another sentence. "e.g." and
/// the like do not end one. Cost: O(len).
fn sentences(s: &str) -> Vec<String> {
    let s = s.trim();
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let (mut out, mut start) = (vec![], 0);
    for (k, &(i, c)) in chars.iter().enumerate() {
        if !matches!(c, '.' | '!' | '?') || chars.get(k + 1).map(|x| x.1) != Some(' ') {
            continue;
        }
        let Some(next) = chars[k + 2..].iter().map(|x| x.1).find(|ch| *ch != ' ') else {
            continue;
        };
        let begins = next.is_uppercase()
            || next.is_ascii_digit()
            || matches!(next, '`' | '"' | '\'' | '(' | '“' | '‘');
        if !begins || (c == '.' && abbreviation(&s[start..=i])) {
            continue;
        }
        out.push(s[start..=i].trim().to_string());
        start = i + 1;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

/// Whether a text that ends in "." ends in a word that is short for another ("e.g.", "etc.", "vs.", "dll.", a
/// single letter). Cost: O(length of the last word).
fn abbreviation(text: &str) -> bool {
    let body = text.trim_end_matches('.');
    let word = body
        .rsplit(' ')
        .next()
        .unwrap_or_default()
        .trim_start_matches(['(', '"', '`'])
        .to_lowercase();
    matches!(
        word.as_str(),
        "e.g"
            | "i.e"
            | "etc"
            | "vs"
            | "dll"
            | "dsb"
            | "yg"
            | "dgn"
            | "no"
            | "approx"
            | "cf"
            | "mr"
            | "dr"
    ) || (word.chars().count() == 1 && word.chars().all(char::is_alphabetic))
}

// ---- the outline drawn

/// What is drawn of the lists after the lead: the lists, and how many items were left out.
struct Detail {
    parts: Vec<Drawn>,
    more: usize,
}

struct Drawn {
    label: Option<String>,
    items: Vec<(String, String)>,
}

/// The lists as far as the budgets allow: at most `ITEMS_PER_PART` under a label, `ITEMS_IN_ALL` and `DETAIL_CHARS`
/// of labels and items in all. A numbered list keeps its numbers. What does not fit is counted in `more`, and an item that is not drawn
/// is not read. Cost: O(P): only the items drawn are split into sentences, and they are a part of the plan.
fn detail(parts: &[Part]) -> Detail {
    let (mut spent, mut shown, mut more) = (0usize, 0usize, 0usize);
    let mut out = vec![];
    for part in parts {
        let mut items = vec![];
        // a label is text too: it counts against the budget, so many long labels cannot make a long message
        spent += part
            .label
            .as_ref()
            .map_or(0, |l| l.chars().count().min(LABEL_CHARS));
        for (k, item) in part.items.iter().enumerate() {
            if k >= ITEMS_PER_PART || shown >= ITEMS_IN_ALL || spent >= DETAIL_CHARS {
                more += 1;
                continue;
            }
            let text = fit(item, ITEM_CHARS);
            spent += text.chars().count();
            shown += 1;
            let mark = if part.numbered {
                format!("{}.", k + 1)
            } else {
                "•".to_string()
            };
            items.push((mark, text));
        }
        if !items.is_empty() {
            out.push(Drawn {
                label: part.label.as_deref().map(|l| cut_words(l, LABEL_CHARS)),
                items,
            });
        }
    }
    Detail { parts: out, more }
}

impl Detail {
    /// Cost: O(1).
    fn more_line(&self) -> Option<String> {
        (self.more > 0).then(|| format!("+{} more in the ticket", self.more))
    }

    /// Cost: O(parts).
    fn lines(&self) -> usize {
        self.parts
            .iter()
            .map(|p| p.items.len() + usize::from(p.label.is_some()))
            .sum::<usize>()
            + usize::from(self.more > 0)
    }

    /// Cost: O(size of the detail), which the budgets bound.
    fn plain(&self) -> String {
        let mut blocks: Vec<String> = self
            .parts
            .iter()
            .map(|p| {
                let mut lines: Vec<String> = p.label.iter().cloned().collect();
                lines.extend(p.items.iter().map(|(mark, text)| {
                    let mark = if mark == "•" { "-" } else { mark.as_str() };
                    format!("{mark} {text}")
                }));
                lines.join("\n")
            })
            .collect();
        blocks.extend(self.more_line());
        blocks.join("\n\n")
    }

    /// The detail in a quote: folded up until it is tapped when it is long. Cost: O(size of the detail), which the
    /// budgets bound.
    fn html(&self) -> String {
        let mut blocks: Vec<String> = self
            .parts
            .iter()
            .map(|p| {
                let mut lines: Vec<String> = p
                    .label
                    .iter()
                    .map(|l| format!("<b>{}</b>", esc(l)))
                    .collect();
                lines.extend(
                    p.items
                        .iter()
                        .map(|(mark, text)| format!("{mark} {}", inline_html(text))),
                );
                lines.join("\n")
            })
            .collect();
        blocks.extend(self.more_line().map(|m| format!("<i>{}</i>", esc(&m))));
        let tag = if self.lines() > FOLD_AFTER {
            "blockquote expandable"
        } else {
            "blockquote"
        };
        format!("<{tag}>{}</blockquote>", blocks.join("\n\n"))
    }
}

/// Whole sentences of `text` up to `max` characters. The first is always shown, cut at a word when it is longer than
/// that on its own; when sentences are left out the text ends in an ellipsis. Cost: O(len of `text`).
fn fit(text: &str, max: usize) -> String {
    let mut out = String::new();
    for s in sentences(text) {
        let next = if out.is_empty() {
            s.clone()
        } else {
            format!("{out} {s}")
        };
        if next.chars().count() > max {
            if out.is_empty() {
                return cut_words(&s, max);
            }
            return format!("{out} …");
        }
        out = next;
    }
    out
}

/// `s` cut at a word to at most `n` characters, with an ellipsis when something was left out. Cost: O(n).
fn cut_words(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let head: String = s.chars().take(n).collect();
    let cut = head
        .rfind(' ')
        .filter(|&i| i > n / 2)
        .map_or(head.as_str(), |i| &head[..i]);
    format!(
        "{}…",
        cut.trim_end_matches(
            |c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '(' | '-')
        )
    )
}

/// Cost: O(len).
fn upper_first(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

// ---- Telegram's HTML

/// `s` safe in HTML text. Cost: O(len).
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `s` safe inside a double-quoted attribute. Cost: O(len).
fn attr(s: &str) -> String {
    esc(s).replace('"', "&quot;")
}

/// Extensions that make a word a file name. A constant set.
const EXTENSIONS: &[&str] = &[
    "md", "rs", "py", "js", "ts", "tsx", "jsx", "html", "css", "json", "yml", "yaml", "toml",
    "sql", "php", "sh", "txt", "lock", "go", "env", "cfg", "ini", "csv", "xml",
];

/// Whether a word is a path or a file name: it has a known extension, or a slash between letters ("origin/main").
/// Things that only look like one ("and/or", "CI/CD", a date) are not. Cost: O(len of the word).
fn code_like(word: &str) -> bool {
    if word.len() < 3 || word.starts_with("http://") || word.starts_with("https://") {
        return false;
    }
    if matches!(
        word.to_lowercase().as_str(),
        "and/or" | "yes/no" | "on/off" | "n/a" | "w/o" | "i/o" | "ci/cd" | "tcp/ip"
    ) {
        return false;
    }
    // markup, quotes and the like are not in a path: `<b>this</b>` has a slash and is not one
    if !word
        .chars()
        .all(|c| c.is_alphanumeric() || "/._-*~{},+@:#[]%".contains(c))
    {
        return false;
    }
    let file = word.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && EXTENSIONS.contains(&ext.to_lowercase().as_str())
    });
    file || (word.contains('/') && word.chars().any(char::is_alphabetic))
}

/// `s` for Telegram's HTML: markup characters escaped, text in backticks and every word that looks like a path in
/// monospace (so `status.md` is not made a link, which is what Telegram does to a bare name ending in `.md`).
/// Cost: O(len).
fn inline_html(s: &str) -> String {
    let parts: Vec<&str> = s.split('`').collect();
    // an odd number of backticks leaves one unpaired: then none of them is code
    if (parts.len() - 1) % 2 == 1 {
        return words_html(s);
    }
    let mut out = String::new();
    for (k, p) in parts.iter().enumerate() {
        if k % 2 == 1 {
            if !p.is_empty() {
                out += &format!("<code>{}</code>", esc(p));
            }
        } else {
            out += &words_html(p);
        }
    }
    out
}

/// Cost: O(len): each word is trimmed and looked at once.
fn words_html(s: &str) -> String {
    const LEADING: &[char] = &['(', '[', '{', '"', '\'', '“', '‘'];
    const TRAILING: &[char] = &[
        ')', ']', '}', '"', '\'', '”', '’', '.', ',', ';', ':', '!', '?',
    ];
    let mut out = String::with_capacity(s.len() + 16);
    for (k, word) in s.split(' ').enumerate() {
        if k > 0 {
            out.push(' ');
        }
        let after_lead = word.trim_start_matches(LEADING);
        let lead = &word[..word.len() - after_lead.len()];
        let core = after_lead.trim_end_matches(TRAILING);
        let trail = &after_lead[core.len()..];
        if code_like(core) {
            out += &format!("{}<code>{}</code>{}", esc(lead), esc(core), esc(trail));
        } else {
            out += &esc(word);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plan the AI wrote that was a wall of text in Telegram.
    const WALL: &str = "Doc-only change. Not a code, config, CI or migration change. Scope: about 30 files in docs/architecture/*.md (plus the diagrams/*.html files, if they count as documents) and docs/structure-{audit,roadmap,migration-plan}.md. About 14 architecture docs already have a `Status:` line, so they will be skipped. Steps: (1) Read docs/README.md and docs/status.md to get the existing Status format and vocabulary. (2) List the in-scope docs that have no clear `Status:` line. (3) Check each one against code on main by grepping for the files, tables and functions it names. (4) Add a `Status:` line at the top with a verification date (2026-01-15). Name the replacement doc or code file when a doc is superseded. Mark it \"unverified\" when that can't be confirmed, with no guessing. Don't rewrite, move or delete any content. (5) Update the documentation note in docs/status.md. (6) Work on a docs/* branch from origin/main, not directly on main. Open the PR to main with a table of document, status and basis. Don't merge or push to main. If every doc already has a status, report that and make no changes. Assumption: the diagram HTML files get a Status only if they are treated as architecture docs, otherwise they are noted as out of scope.";

    fn req(plan: &str) -> Req {
        Req {
            service: "acme/webapp".into(),
            ext: "304".into(),
            title: Some(
                "docs: add a Status line to the architecture/ and structure-*.md documents".into(),
            ),
            level: Some(1),
            reasons: vec!["made through an AI tool (MCP): a person decides".into()],
            plan: Some(plan.into()),
            mode: "full".into(),
            reporter: Some("mcp:console:admin".into()),
            platform: None,
        }
    }

    /// A check that the HTML is what Telegram parses: only its tags, properly closed and nested, nothing raw that
    /// could be read as markup. A message Telegram cannot parse is sent again as plain text, so this guards the look.
    fn well_formed(html: &str) {
        let mut open: Vec<String> = vec![];
        let mut segments = html.split('<');
        let text = segments.next().unwrap();
        assert!(!text.contains('>'), "raw > in {text:?}");
        check_entities(text);
        for seg in segments {
            let (tag, text) = seg
                .split_once('>')
                .unwrap_or_else(|| panic!("a tag is not closed: {seg:?}"));
            let name = tag.trim_start_matches('/').split(' ').next().unwrap();
            assert!(
                matches!(name, "b" | "i" | "code" | "a" | "blockquote"),
                "a tag Telegram would refuse: {tag:?}"
            );
            if let Some(closed) = tag.strip_prefix('/') {
                assert_eq!(
                    open.pop().as_deref(),
                    Some(closed),
                    "closed out of order: {tag:?}"
                );
            } else {
                assert!(
                    !(name == "blockquote" && open.iter().any(|o| o == "blockquote")),
                    "a quote inside a quote"
                );
                assert!(
                    !open.iter().any(|o| o == "code"),
                    "markup inside code: {tag:?}"
                );
                assert!(
                    !(name == "code" && open.iter().any(|o| o == "b")),
                    "code inside bold: {tag:?}"
                );
                if name == "a" {
                    assert!(
                        tag.starts_with("a href=\"") && tag.ends_with('"'),
                        "{tag:?}"
                    );
                    assert!(!tag[8..tag.len() - 1].contains('"'));
                }
                if name == "blockquote" {
                    assert!(
                        tag == "blockquote" || tag == "blockquote expandable",
                        "{tag:?}"
                    );
                }
                open.push(name.to_string());
            }
            assert!(!text.contains('>'), "raw > in {text:?}");
            check_entities(text);
        }
        assert!(open.is_empty(), "left open: {open:?}");
    }

    fn check_entities(text: &str) {
        for (i, _) in text.match_indices('&') {
            let rest = &text[i..];
            assert!(
                ["&amp;", "&lt;", "&gt;", "&quot;"]
                    .iter()
                    .any(|e| rest.starts_with(e)),
                "a bare & in {text:?}"
            );
        }
    }

    #[test]
    fn a_wall_of_text_becomes_a_lead_and_labelled_lists() {
        let o = outline(WALL);
        assert_eq!(
            o.lead,
            "Doc-only change. Not a code, config, CI or migration change."
        );
        let labels: Vec<_> = o
            .parts
            .iter()
            .map(|p| p.label.as_deref().unwrap())
            .collect();
        assert_eq!(labels, ["Scope", "Steps", "Assumption"]);
        assert!(!o.parts[0].numbered && o.parts[1].numbered);
        assert_eq!(o.parts[0].items.len(), 2, "two sentences of scope");
        assert_eq!(o.parts[1].items.len(), 6, "six steps");
        assert!(o.parts[1].items[0].starts_with("Read docs/README.md and docs/status.md"));
        assert!(
            o.parts[1].items[3].contains("Name the replacement doc")
                && o.parts[1].items[3].contains("(2026-01-15)."),
            "a step keeps its own sentences together: {:?}",
            o.parts[1].items[3]
        );
        assert!(o.parts[2].items[0].starts_with("the diagram HTML files"));
    }

    #[test]
    fn the_whole_plan_is_there_when_it_is_not_long_and_nothing_is_cut_in_the_middle() {
        let m = request(&req(WALL), "🔔 Needs your approval", None, None);
        for must in [
            "Read docs/README.md and docs/status.md",
            "(2026-01-15)",
            "Don't merge or push to main.",
            "out of scope.",
        ] {
            assert!(m.text.contains(must), "{must}: {}", m.text);
        }
        assert!(!m.text.contains("..."), "no cut: {}", m.text);
    }

    #[test]
    fn the_plain_text_is_tidy_lines_with_labels_and_numbers() {
        let m = request(
            &req(WALL),
            "🔔 Needs your approval",
            Some("http://x.test/tickets/275"),
            None,
        );
        assert!(
            m.text
                .starts_with("🔔 Needs your approval\n\nacme/webapp #304\ndocs: add a Status"),
            "{}",
            m.text
        );
        assert!(
            m.text.contains(
                "\n\n🟢 Level 1 · team approver or owner\nWhy: made through an AI tool (MCP): a person decides\nFrom: AI tool (MCP) · admin\n\nDoc-only change."
            ),
            "{}",
            m.text
        );
        assert!(
            m.text.contains("\n\nSteps\n1. Read docs/README.md"),
            "{}",
            m.text
        );
        assert!(m.text.contains("\n2. List the in-scope docs"), "{}", m.text);
        assert!(
            m.text.contains("\n\nAssumption\n- the diagram HTML files"),
            "{}",
            m.text
        );
        assert!(
            m.text.ends_with("\n\nDetails: http://x.test/tickets/275"),
            "{}",
            m.text
        );
        assert!(m.text.chars().count() < 2200, "{}", m.text.chars().count());
    }

    #[test]
    fn the_html_has_bold_labels_monospace_files_a_folded_detail_and_a_named_link() {
        let m = request(
            &req(WALL),
            "🔔 Needs your approval",
            Some("http://x.test/tickets/275?a=1&b=2"),
            Some("Written here when it is merged."),
        );
        let h = m.html.unwrap();
        well_formed(&h);
        assert!(
            h.starts_with("<b>🔔 Needs your approval</b>\n\n<b>acme/webapp #304</b>\n"),
            "{h}"
        );
        assert!(
            h.contains("🟢 <b>Level 1</b> · team approver or owner\n<b>Why</b> made through an AI tool (MCP): a person decides\n<b>From</b> AI tool (MCP) · admin"),
            "{h}"
        );
        // a bare name that ends in .md is made a link by Telegram; in monospace it is not
        assert!(
            h.contains("<code>docs/README.md</code>") && h.contains("<code>docs/status.md</code>"),
            "{h}"
        );
        assert!(
            h.contains("<code>structure-*.md</code>"),
            "the title too: {h}"
        );
        assert!(
            h.contains("<code>Status:</code>"),
            "a backticked word is code: {h}"
        );
        assert!(h.contains("<blockquote expandable><b>Scope</b>\n"), "{h}");
        assert!(h.contains("<b>Steps</b>\n1. Read "), "{h}");
        assert!(
            h.contains("🔗 <a href=\"http://x.test/tickets/275?a=1&amp;b=2\">Open the ticket</a>"),
            "{h}"
        );
        assert!(h.ends_with("<i>Written here when it is merged.</i>"), "{h}");
        assert!(!h.contains('`'), "no backtick is left over: {h}");
    }

    #[test]
    fn a_short_detail_is_a_quote_that_is_not_folded() {
        let m = request(&req("Rotate the keys. Scope: one file."), "H", None, None);
        let h = m.html.unwrap();
        well_formed(&h);
        assert!(
            h.contains("<blockquote><b>Scope</b>\n• one file.</blockquote>"),
            "{h}"
        );
    }

    #[test]
    fn a_plan_written_in_prose_gets_a_lead_and_a_list() {
        let plan = "Read-only task plus one new document. Create the branch docs/code-quality-review from origin/main. First check `git branch --show-current` and `git status`. Read docs/README.md and docs/status.md.";
        let o = outline(plan);
        assert_eq!(
            o.lead,
            "Read-only task plus one new document. Create the branch docs/code-quality-review from origin/main."
        );
        assert_eq!(o.parts.len(), 1);
        assert_eq!(o.parts[0].label, None);
        assert_eq!(
            o.parts[0].items,
            [
                "First check `git branch --show-current` and `git status`.",
                "Read docs/README.md and docs/status.md."
            ]
        );
    }

    #[test]
    fn a_plan_with_lines_headings_and_bullets_keeps_its_shape() {
        let plan = "I read `src/sync_push.py:570-640`. I changed nothing.\n\nFindings:\n- C1 is proved in the code. When the bulk save fails, the code calls prep(d).\n- C2 is not proved\n  because the reply is lost.\n\n**Notes:** the risk is low.";
        let o = outline(plan);
        assert_eq!(
            o.lead,
            "I read `src/sync_push.py:570-640`. I changed nothing."
        );
        assert_eq!(o.parts[0].label.as_deref(), Some("Findings"));
        assert_eq!(
            o.parts[0].items,
            [
                "C1 is proved in the code. When the bulk save fails, the code calls prep(d).",
                "C2 is not proved because the reply is lost."
            ]
        );
        assert_eq!(o.parts[1].label.as_deref(), Some("Notes"));
        assert_eq!(o.parts[1].items, ["the risk is low."]);
    }

    #[test]
    fn a_plan_wrapped_by_hand_is_one_sentence() {
        let o = outline("Rotate  the keys\nand  restart the worker");
        assert_eq!(o.lead, "Rotate the keys and restart the worker");
        assert!(o.parts.is_empty());
        assert_eq!(outline("").lead, "");
        assert_eq!(outline("  \n ").parts.len(), 0);
    }

    #[test]
    fn abbreviations_do_not_end_a_sentence_and_nor_does_a_number() {
        assert_eq!(
            sentences("Use tools, e.g. cargo and git. Then stop. See v1.2 for more! Done"),
            [
                "Use tools, e.g. cargo and git.",
                "Then stop.",
                "See v1.2 for more!",
                "Done"
            ]
        );
        assert_eq!(
            sentences("Fix A. Smith's file etc. Next."),
            ["Fix A. Smith's file etc. Next."]
        );
    }

    #[test]
    fn a_very_long_plan_is_cut_at_sentences_and_says_how_much_is_left() {
        let steps: String = (1..=40)
            .map(|n| format!("({n}) Do step number {n} of the long job. "))
            .collect();
        let m = request(
            &req(&format!("A long job. Steps: {steps}")),
            "H",
            None,
            None,
        );
        let h = m.html.clone().unwrap();
        well_formed(&h);
        assert!(
            m.text.contains("\n8. Do step number 8 of the long job.\n"),
            "{}",
            m.text
        );
        assert!(!m.text.contains("9. Do step number 9"), "{}", m.text);
        assert!(m.text.contains("+32 more in the ticket"), "{}", m.text);
        assert!(
            h.contains("<i>+32 more in the ticket</i></blockquote>"),
            "{h}"
        );
        // however much is written, a message stays far from Telegram's 4096
        let huge = "A sentence that goes on and on. ".repeat(600);
        let m = request(&req(&huge), "H", Some("http://x.test/t/1"), Some("foot"));
        assert!(m.text.chars().count() < 3000 && m.html.unwrap().chars().count() < 3500);
        // one sentence longer than any limit is cut at a word
        let one = format!("{} end", "word ".repeat(200));
        let o = outline(&one);
        assert!(
            o.lead.chars().count() <= LEAD_CHARS && o.lead.ends_with("word…"),
            "{}",
            o.lead
        );
    }

    #[test]
    fn a_plan_made_to_be_slow_is_read_in_one_pass_and_stays_small() {
        // a colon after every word, "(n)" markers by the thousand, one very long line, and no sentence end at all: the
        // shapes that would make a search that looks back, or one that restarts at every marker, quadratic
        for plan in [
            "word: ".repeat(1500),
            (1..=1500).map(|n| format!("({n}) x ")).collect::<String>(),
            format!("{} Scope: end", "a:b ".repeat(1500)),
            "x ".repeat(6000),
            "Steps: ".repeat(800),
            ".\n".repeat(3000),
            // sixty labels as long as a label may be, each with one item: the labels count against the budget too
            (1..=60)
                .map(|n| format!("A heading that is as long as a heading may be, number {n:02}:\n- item {n}\n"))
                .collect::<String>(),
        ] {
            let started = std::time::Instant::now();
            let m = request(&req(&plan), "H", Some("http://x.test/t/1"), None);
            assert!(m.text.chars().count() < 3400, "{}", m.text.chars().count());
            let html = m.html.unwrap();
            well_formed(&html);
            assert!(html.chars().count() < 4096, "{}", html.chars().count());
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn what_a_person_wrote_cannot_become_markup() {
        let mut r = req(
            "Do <b>this</b> & </blockquote><a href=\"x\">that</a>. Steps: (1) Run `<script>` & stop (2) use a&b/c.md",
        );
        r.title = Some("<i>Title</i> & \"quotes\"".into());
        r.reasons = vec!["a < b".into()];
        r.reporter = Some("mcp:<who>&co".into());
        let m = request(
            &r,
            "✅ Approved by <pat>",
            Some("http://x.test/t?\"><b>"),
            Some("<foot>"),
        );
        let h = m.html.unwrap();
        well_formed(&h);
        assert!(
            h.contains("&lt;b&gt;this&lt;/b&gt; &amp; &lt;/blockquote&gt;"),
            "{h}"
        );
        assert!(h.contains("<code>&lt;script&gt;</code>"), "{h}");
        assert!(h.contains("✅ Approved by &lt;pat&gt;"), "{h}");
        assert!(
            h.contains("<b>From</b> AI tool (MCP) · &lt;who&gt;&amp;co"),
            "{h}"
        );
        assert!(
            h.contains("href=\"http://x.test/t?&quot;&gt;&lt;b&gt;\""),
            "{h}"
        );
        // the plain text is the plain text: no entity in it
        assert!(
            !m.text.contains("&lt;") && m.text.contains("<foot>"),
            "{}",
            m.text
        );
    }

    #[test]
    fn a_word_is_code_when_it_is_a_file_or_a_path_and_not_when_it_only_looks_like_one() {
        let h = inline_html(
            "Edit (docs/status.md), README.md. and/or CI/CD on 2026/11/27: origin/main, https://x.test/a.md, v1.2.3",
        );
        assert_eq!(
            h,
            "Edit (<code>docs/status.md</code>), <code>README.md</code>. and/or CI/CD on 2026/11/27: <code>origin/main</code>, https://x.test/a.md, v1.2.3"
        );
        // an unpaired backtick is only a character
        assert_eq!(inline_html("a ` b"), "a ` b");
        assert_eq!(inline_html("a `x y` b"), "a <code>x y</code> b");
    }

    #[test]
    fn the_level_says_who_may_decide_and_the_reason_says_why_a_person_is_needed() {
        let mut r = req("Do it.");
        r.level = Some(3);
        r.reasons = vec!["payments".into(), "secrets".into()];
        assert!(request(&r, "H", None, None)
            .text
            .contains("\n\n🔴 Level 3 · owner only\nWhy: payments, secrets\nFrom: AI tool (MCP) · admin\n\nDo it."));
        r.level = Some(2);
        r.reasons.clear();
        r.mode = "triage".into();
        assert!(request(&r, "H", None, None)
            .text
            .contains("🟡 Level 2 · team approver or owner\nWhy: this repository asks before it changes anything\n"));
        // nothing to say about why: the line is left out
        r.mode = "full".into();
        let m = request(&r, "H", None, None);
        assert!(
            m.text.contains(
                "\n\n🟡 Level 2 · team approver or owner\nFrom: AI tool (MCP) · admin\n\nDo it."
            ),
            "{}",
            m.text
        );
        // no level yet: it is not shown as level 0
        r.level = None;
        let m = request(&r, "H", None, None);
        assert!(
            m.text
                .contains("\n\nWhy: a person is needed\nFrom: AI tool (MCP) · admin\n\nDo it."),
            "{}",
            m.text
        );
        assert!(!m.text.contains("Level"), "{}", m.text);
        // no title, no plan
        r.title = None;
        r.plan = None;
        assert_eq!(
            request(&r, "H", None, None).text,
            "H\n\nacme/webapp #304\n\nWhy: a person is needed\nFrom: AI tool (MCP) · admin"
        );
    }

    #[test]
    fn where_a_ticket_came_from_is_told_from_how_it_was_made() {
        assert_eq!(
            origin(Some("mcp:console:admin"), None),
            "AI tool (MCP) · admin"
        );
        assert_eq!(
            origin(Some("mcp:github:alice"), None),
            "AI tool (MCP) · alice"
        );
        assert_eq!(origin(Some("alert:wazuh"), None), "security alert · wazuh");
        assert_eq!(origin(Some("telegram:123456789"), None), "Telegram chat");
        assert_eq!(origin(Some("console:admin"), None), "console · admin");
        assert_eq!(
            origin(Some("webapp:42"), Some("webapp")),
            "app report · webapp"
        );
        assert_eq!(origin(None, None), "GitHub issue");
        assert_eq!(origin(Some("  "), None), "GitHub issue");
        assert_eq!(origin(Some("odd"), None), "odd");
        assert!(
            origin(Some(&format!("x:{}", "y".repeat(100))), None)
                .chars()
                .count()
                <= 41
        );
    }

    #[test]
    fn no_hash_and_no_internal_id_in_any_form() {
        let m = request(&req(WALL), "H", Some("http://x.test/tickets/275"), None);
        assert!(!m.text.contains("a:275") && !m.html.unwrap().contains("a:275"));
    }
}
