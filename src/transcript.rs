//! Read the recent conversation from a Claude Code session transcript (JSON lines).
//! Only the tail of the file is read; transcripts can be many megabytes.
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};

const TAIL_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    /// Something the user typed: starts a turn.
    User,
    Assistant,
    /// The user's pick in an AskUserQuestion (shown like the user, but not a new turn).
    Answer,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub who: Who,
    pub text: String,
    /// Byte offset of its JSON line in the transcript. Lines are written once and never
    /// change, so "after offset X" means "arrived after X was on screen".
    pub pos: u64,
}

#[derive(Default)]
pub struct Conversation {
    pub title: Option<String>,
    pub items: Vec<Item>,
}

impl Conversation {
    /// Just past the newest item shown (0 when empty): grows when something visible arrives.
    pub fn end(&self) -> u64 {
        self.items.iter().map(|i| i.pos + 1).max().unwrap_or(0)
    }
}

/// Most of a transcript's bytes are things we never show (tool results, thinking, attachments,
/// request records), so the tail is widened until it holds enough turns.
const MAX_TAIL_BYTES: u64 = 16 * 1024 * 1024;
/// The conversation view covers this many of the latest turns (a turn starts at a user prompt).
pub const TURNS: usize = 2;

/// The last `TURNS` turns of a session.
pub fn read(path: &str) -> Conversation {
    let mut tail = TAIL_BYTES;
    loop {
        let (mut c, whole) = read_tail(path, tail);
        let starts: Vec<usize> = c.items.iter().enumerate().filter(|(_, i)| i.who == Who::User).map(|(k, _)| k).collect();
        if starts.len() >= TURNS || whole || tail >= MAX_TAIL_BYTES {
            if let Some(&from) = starts.len().checked_sub(TURNS).and_then(|k| starts.get(k)) {
                c.items.drain(..from);
            }
            return c;
        }
        tail *= 4;
    }
}

/// Short description for the session list: the AI title, else the last prompt's first line.
/// Reads only the last megabyte, so it is cheap enough to call every minute.
pub fn title(path: &str) -> Option<String> {
    let (c, _) = read_tail(path, 1024 * 1024);
    c.title.or_else(|| {
        let u = c.items.iter().rev().find(|i| i.who == Who::User)?;
        u.text.lines().next().map(str::to_string)
    })
}

/// Parse the last `tail` bytes; the flag says whether that was the whole file.
fn read_tail(path: &str, tail: u64) -> (Conversation, bool) {
    let Ok(mut f) = std::fs::File::open(path) else { return (Conversation::default(), true) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(tail);
    (read_from(&mut f, start), start == 0)
}

fn read_from(f: &mut std::fs::File, start: u64) -> Conversation {
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Conversation::default();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Conversation::default();
    }
    // Split the raw bytes, so each line's offset in the file is exact.
    let mut pos = start;
    let mut lines = Vec::new();
    for raw in buf.split(|&b| b == b'\n') {
        lines.push((pos, String::from_utf8_lossy(raw).trim_end_matches('\r').to_string()));
        pos += raw.len() as u64 + 1;
    }
    let skip = usize::from(start > 0); // probably cut in the middle
    parse(lines.iter().skip(skip).map(|(p, l)| (*p, l.as_str())))
}

fn parse<'a>(lines: impl Iterator<Item = (u64, &'a str)>) -> Conversation {
    let mut c = Conversation::default();
    for (pos, l) in lines {
        // Cheap pre-filter: skip the large record types without parsing them.
        if !(l.contains("\"type\":\"user\"") || l.contains("\"type\":\"assistant\"") || l.contains("\"ai-title\"")) {
            continue;
        }
        let Ok(e) = serde_json::from_str::<Value>(l) else { continue };
        let ty = e.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "ai-title" {
            if let Some(t) = e.get("aiTitle").and_then(Value::as_str) {
                c.title = Some(t.to_string());
            }
            continue;
        }
        if !matches!(ty, "user" | "assistant") || flag(&e, "isSidechain") || flag(&e, "isMeta")
            // The summary written when the context is compacted is stored as a "user" message.
            || flag(&e, "isCompactSummary")
            || flag(&e, "isVisibleInTranscriptOnly")
        {
            continue;
        }
        let Some(content) = e.pointer("/message/content") else { continue };
        let before = c.items.len();
        match content {
            Value::String(s) if ty == "user" => push_user(&mut c, s),
            Value::Array(blocks) => {
                for b in blocks {
                    match (ty, b.get("type").and_then(Value::as_str)) {
                        ("user", Some("text")) => push_user(&mut c, str_of(b, "text")),
                        ("assistant", Some("text")) => push(&mut c, Who::Assistant, str_of(b, "text")),
                        // Short lines Claude says between tool calls are stored as "thinking"
                        // blocks marked `staysIfReplyIsCut`; the real thinking is stored empty.
                        ("assistant", Some("thinking")) if flag(&e, "staysIfReplyIsCut") => {
                            push(&mut c, Who::Assistant, str_of(b, "thinking"))
                        }
                        // Tool calls are hidden, except the ones that talk to the user.
                        ("assistant", Some("tool_use")) => match str_of(b, "name") {
                            "AskUserQuestion" => push_questions(&mut c, b.pointer("/input/questions")),
                            "ExitPlanMode" => push(&mut c, Who::Assistant, str_of(&b["input"], "plan")),
                            _ => {}
                        },
                        ("user", Some("tool_result")) => push_answers(&mut c, e.get("toolUseResult")),
                        _ => {} // other tool calls and results, thinking, images...
                    }
                }
            }
            _ => {}
        }
        for it in &mut c.items[before..] {
            it.pos = pos;
        }
    }
    c
}

/// AskUserQuestion: each question with its options, so a pending question is visible on the device.
fn push_questions(c: &mut Conversation, qs: Option<&Value>) {
    for q in qs.and_then(Value::as_array).into_iter().flatten() {
        let mut t = format!("问：{}", str_of(q, "question"));
        for o in q.get("options").and_then(Value::as_array).into_iter().flatten() {
            t += &format!("\n· {}", str_of(o, "label"));
        }
        push(c, Who::Assistant, &t);
    }
}

/// The user's picks for an AskUserQuestion (`toolUseResult.answers`: question -> answer),
/// in question order (the answers object itself is not ordered).
fn push_answers(c: &mut Conversation, result: Option<&Value>) {
    let Some(a) = result.and_then(|r| r.get("answers")).and_then(Value::as_object) else { return };
    let qs = result.and_then(|r| r.get("questions")).and_then(Value::as_array);
    let picked: Vec<&str> = match qs {
        Some(qs) => qs.iter().filter_map(|q| a.get(str_of(q, "question"))?.as_str()).collect(),
        None => a.values().filter_map(Value::as_str).collect(),
    };
    if !picked.is_empty() {
        push(c, Who::Answer, &format!("答：{}", picked.join(" / ")));
    }
}

fn flag(e: &Value, k: &str) -> bool {
    e.get(k).and_then(Value::as_bool).unwrap_or(false)
}
fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn push_user(c: &mut Conversation, s: &str) {
    // Slash-command plumbing and injected context are not something the user typed.
    let t = s.trim_start();
    if t.starts_with('<') || t.starts_with("Caveat:") {
        return;
    }
    push(c, Who::User, s);
}

fn push(c: &mut Conversation, who: Who, s: &str) {
    let text = clean(s);
    if !text.is_empty() {
        c.items.push(Item { who, text, pos: 0 });
    }
}

/// Markdown to plain text for a tiny screen (rules after the Outline reader in eveng2_plugins):
/// code blocks, blank lines and rules (---) go; heading and quote marks go; list items get a
/// bullet (to-dos a box); links keep their text; emphasis marks go; tables become cards (see
/// `table_lines`). Inline code is kept as it is, minus the backticks. Backslash escapes are
/// left alone: Claude's replies are full of Windows paths.
fn clean(s: &str) -> String {
    let mut out = Vec::new();
    let mut in_code = false;
    for l in s.lines() {
        if l.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code || l.trim().is_empty() {
            continue;
        }
        if let Some(l) = clean_line(l) {
            out.push(l);
        }
    }
    tables_to_text(&out).join("\n")
}

fn clean_line(l: &str) -> Option<String> {
    let l = l.trim_end();
    let body = l.trim_start();
    let indent = &l[..l.len() - body.len()];
    // A rule: ---, ***, ___
    if body.len() >= 3 && ['-', '*', '_'].iter().any(|&m| body.chars().all(|c| c == m)) {
        return None;
    }
    let mut body = body;
    // Heading: one to six # and a space.
    let hashes = body.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) && body[hashes..].starts_with(' ') {
        body = body[hashes..].trim_start();
    }
    // Quote.
    while let Some(r) = body.strip_prefix('>') {
        body = r.trim_start();
    }
    // List item, to-do.
    let mut mark = "";
    for m in ["- ", "* ", "+ "] {
        if let Some(r) = body.strip_prefix(m) {
            (mark, body) = ("• ", r);
            for (todo, sign) in [("[ ] ", "□ "), ("[x] ", "■ "), ("[X] ", "■ ")] {
                if let Some(r) = body.strip_prefix(todo) {
                    (mark, body) = (sign, r);
                }
            }
            break;
        }
    }
    let text = inline(body);
    (!text.trim().is_empty() || !mark.is_empty()).then(|| format!("{indent}{mark}{text}"))
}

/// Inline Markdown: code spans kept as written (backticks dropped); elsewhere links become
/// their text, images [图片], and ** ~~ * emphasis marks go.
fn inline(s: &str) -> String {
    s.split('`')
        .enumerate()
        .map(|(k, part)| if k % 2 == 1 { part.to_string() } else { emphasis(&links(part)) })
        .collect()
}

/// [text](url) -> text, ![alt](url) -> [图片].
fn links(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('[') {
        let (before, after) = rest.split_at(i);
        let link = after.find("](").filter(|&c| !after[1..c].contains('[')).and_then(|c| {
            let end = after[c + 2..].find(')')?;
            Some((&after[1..c], c + 2 + end + 1))
        });
        match link {
            Some((text, used)) => {
                match before.strip_suffix('!') {
                    Some(b) => out.push_str(&format!("{b}[图片]")),
                    None => out.push_str(&format!("{before}{text}")),
                }
                rest = &after[used..];
            }
            None => {
                out.push_str(before);
                out.push('[');
                rest = &after[1..];
            }
        }
    }
    out + rest
}

/// Drop **, ~~ and the * around *a word*. A lone * (as in 2 * 3) stays.
fn emphasis(s: &str) -> String {
    let s = s.replace("**", "").replace("~~", "");
    let c: Vec<char> = s.chars().collect();
    let mut drop = vec![false; c.len()];
    let mut i = 0;
    while i < c.len() {
        let opens = c[i] == '*' && c.get(i + 1).is_some_and(|n| !n.is_whitespace());
        if opens {
            if let Some(j) = (i + 2..c.len()).find(|&j| c[j] == '*' && !c[j - 1].is_whitespace()) {
                (drop[i], drop[j]) = (true, true);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    c.iter().zip(drop).filter(|(_, d)| !d).map(|(ch, _)| ch).collect()
}

/// Lines starting with this (a full-width space) are table fields: the renderer indents the
/// lines they wrap onto by the same amount.
pub const INDENT: char = '\u{3000}';
/// Marks a table row's title line.
const CARD: &str = "» ";

enum Row {
    Sep,
    Cells(Vec<String>),
}

/// A Markdown table line: its cells, or the `|---|:--:|` separator. None for other lines.
fn row_of(line: &str) -> Option<Row> {
    let s = line.trim();
    if !s.contains('|') || !(s.starts_with('|') || s.ends_with('|')) {
        return None;
    }
    if s.contains('-') && s.chars().all(|c| " \t:|-".contains(c)) {
        return Some(Row::Sep);
    }
    let inner = s.strip_prefix('|').unwrap_or(s);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    // `\|` is a literal bar inside a cell.
    let cells = inner.replace("\\|", "\u{0}").split('|').map(|c| c.replace('\u{0}', "|").trim().to_string()).collect();
    Some(Row::Cells(cells))
}

fn tables_to_text(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let mut rows = Vec::new();
        while let Some(r) = lines.get(i).and_then(|l| row_of(l)) {
            rows.push(r);
            i += 1;
        }
        if rows.is_empty() {
            out.push(lines[i].clone());
            i += 1;
        } else {
            out.extend(table_lines(&rows));
        }
    }
    out
}

/// A whole table as screen text. With a header and three or more columns, each row becomes a
/// card: its first cell as a title (» …), then one "column：value" line per other cell,
/// indented. A row joined into "a | b | c" doesn't say which value is which column, and the
/// thin bars run together into a block of text. Two columns read as "name: value".
/// (Same rules as the Outline reader in eveng2_plugins.)
fn table_lines(rows: &[Row]) -> Vec<String> {
    let head = match rows {
        [Row::Cells(h), Row::Sep, ..] => Some(h),
        _ => None,
    };
    let body: Vec<&Vec<String>> = rows
        .iter()
        .skip(if head.is_some() { 2 } else { 0 })
        .filter_map(|r| match r {
            Row::Cells(c) => Some(c),
            Row::Sep => None,
        })
        .collect();
    let cols = body.iter().map(|r| r.len()).chain(head.map(|h| h.len())).max().unwrap_or(0);
    let Some(head) = head.filter(|_| cols >= 3) else {
        let all = rows.iter().filter_map(|r| match r {
            Row::Cells(c) => Some(c),
            Row::Sep => None,
        });
        return all.map(|r| row_line(r)).filter(|l| !l.is_empty()).collect();
    };
    let mut out = Vec::new();
    for r in body {
        if !r[0].is_empty() {
            out.push(format!("{CARD}{}", r[0]));
        }
        for (k, v) in r.iter().enumerate().skip(1).filter(|(_, v)| !v.is_empty()) {
            match head.get(k).filter(|h| !h.is_empty()) {
                Some(h) => out.push(format!("{INDENT}{h}：{v}")),
                None => out.push(format!("{INDENT}{v}")),
            }
        }
    }
    out
}

/// One row of a table without a header or with fewer than three columns.
fn row_line(r: &[String]) -> String {
    let cells: Vec<&str> = r.iter().map(String::as_str).collect();
    let first = cells.iter().position(|c| !c.is_empty()).unwrap_or(cells.len());
    let last = cells.iter().rposition(|c| !c.is_empty()).map_or(first, |k| k + 1);
    match &cells[first..last.max(first)] {
        [] => String::new(),
        [a] => a.to_string(),
        [a, b] => format!("{a}: {b}"),
        more => more.join(" | "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_carry_their_line_offsets() {
        let l1 = r#"{"type":"user","message":{"content":"第一句"}}"#;
        let l2 = r#"{"type":"progress","data":"skipped"}"#;
        let l3 = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"回答"}]}}"#;
        let body = format!("{l1}\r\n{l2}\n{l3}\n");
        let path = std::env::temp_dir().join(format!("cc-monitor-test-{}.jsonl", std::process::id()));
        std::fs::write(&path, &body).unwrap();
        let c = read(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        let pos: Vec<u64> = c.items.iter().map(|i| i.pos).collect();
        let third = (l1.len() + 2 + l2.len() + 1) as u64;
        assert_eq!(pos, vec![0, third]);
        assert_eq!(c.end(), third + 1);
    }

    #[test]
    fn markdown_becomes_plain_text() {
        let md = "## 结果\n> 引用\n---\n- 见 [总报告.md](docs/总报告.md) 和 ![图](a.png)\n  * 子项 *重点* 2 * 3\n\
                  - [ ] 待办\n- [x] 做完\n~~旧~~ 新\n#3 号\n`__init__ 和 *args` 不动\nC:\\Users\\x";
        assert_eq!(
            clean(md),
            "结果\n引用\n• 见 总报告.md 和 [图片]\n  • 子项 重点 2 * 3\n□ 待办\n■ 做完\n旧 新\n#3 号\n__init__ 和 *args 不动\nC:\\Users\\x"
        );
    }

    #[test]
    fn tables_become_cards() {
        let md = "结果：\n| 权利 | 从 Silver 重算的审判 | Gold 的审判 | 两边都有 |\n|---|---:|---:|---:|\n| 特許 | 887,533 | 887,533 | 0 |\n| 意匠 | 27,003 | | 0 |\n后记";
        assert_eq!(
            clean(md),
            "结果：\n» 特許\n\u{3000}从 Silver 重算的审判：887,533\n\u{3000}Gold 的审判：887,533\n\u{3000}两边都有：0\n\
             » 意匠\n\u{3000}从 Silver 重算的审判：27,003\n\u{3000}两边都有：0\n后记"
        );
        // Two columns: name: value. No header: rows joined.
        assert_eq!(clean("| 项 | 值 |\n|---|---|\n| a | 1 |"), "项: 值\na: 1");
        assert_eq!(clean("| a | b | c |\n| d | e\\|f | g |"), "a | b | c\nd | e|f | g");
    }

    #[test]
    fn extracts_conversation() {
        let lines = [
            r#"{"type":"user","message":{"role":"user","content":"帮我看看 **构建**"}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"hidden"}}"#,
            r#"{"type":"user","isCompactSummary":true,"isVisibleInTranscriptOnly":true,"message":{"content":"This session is being continued"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"x"},{"type":"text","text":"好的\n\n```\ncode\n```\n## 结果"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"","signature":"x"}]}}"#,
            r#"{"type":"assistant","staysIfReplyIsCut":true,"message":{"content":[{"type":"thinking","thinking":"先编译一下"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo build\ncargo test"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
            r#"{"type":"user","message":{"content":"<command-name>/clear</command-name>"}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"subagent"}]}}"#,
            r#"{"type":"ai-title","aiTitle":"构建检查"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"AskUserQuestion","input":{"questions":[{"question":"用哪个？","options":[{"label":"甲"},{"label":"乙"}]}]}}]}}"#,
            r#"{"type":"user","toolUseResult":{"questions":[{"question":"用哪个？"}],"answers":{"用哪个？":"乙"}},"message":{"content":[{"type":"tool_result","content":"..."}]}}"#,
            "not json",
        ];
        let c = parse(lines.into_iter().enumerate().map(|(k, l)| (k as u64, l)));
        assert_eq!(c.title.as_deref(), Some("构建检查"));
        let got: Vec<(Who, &str)> = c.items.iter().map(|i| (i.who, i.text.as_str())).collect();
        assert_eq!(
            got,
            vec![
                (Who::User, "帮我看看 构建"),
                (Who::Assistant, "好的\n结果"),
                (Who::Assistant, "先编译一下"),
                (Who::Assistant, "问：用哪个？\n· 甲\n· 乙"),
                (Who::Answer, "答：乙"),
            ]
        );
    }
}
