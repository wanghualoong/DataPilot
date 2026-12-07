//! Cross-session memory, the "what happened" side (memory = the "what is true" side). Design follows claude-mem
//! (per-chat summary + observations, timeline of titles at session start, search → timeline → get) and Codex (per-chat
//! summaries in a DB, bounded lookup steps, "say it's from memory and may be stale"); no code from either.
//! Differences: observations come straight from tool results (no model call per tool — DataPilot knows what each tool
//! did), and the chat summary is assembled from the conversation, the work log and the session notes (no extra call).
use serde_json::Value;

use crate::index::{Index, Scope};
use crate::text::{local_time, prefix};
use crate::tools::ToolResult;
use crate::types::{ChatMessage, Role};

/// One work-log line for a successful tool call: (kind, title, detail). None = not worth remembering across chats
/// (schema looks, previews, failed calls, file listings …).
pub fn entry(tool: &str, args: &Value, r: &ToolResult) -> Option<(&'static str, String, String)> {
    if r.is_error { return None; }
    let a = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let one = |s: &str| s.replace('\n', " ");
    let c = &r.content;
    match tool {
        "data_import" if args.get("preview").and_then(|v| v.as_bool()) != Some(true) => {
            let tables: Vec<&str> = c.lines().filter(|l| l.starts_with("✅")).collect();
            if tables.is_empty() { return None; }
            Some(("import", format!("导入 {}：{}", a("path"), prefix(&tables.join("；").replace("✅ ", ""), 160)), prefix(c, 1500)))
        }
        "sql_query" => {
            let q = a("question");
            let title = if q.is_empty() { format!("查询 {}", prefix(&one(&a("sql")), 100)) } else { format!("查询：{}", prefix(&q, 100)) };
            Some(("sql", title, format!("```sql\n{}\n```\n{}", prefix(&a("sql"), 1200), prefix(c, 1500))))
        }
        "data_transform" => {
            let p = a("purpose");
            Some(("table", prefix(&one(c.lines().next().unwrap_or("")).replace("✅ ", ""), 160) + &if p.is_empty() { String::new() } else { format!("（{}）", prefix(&p, 60)) },
                  format!("```sql\n{}\n```\n{}", prefix(&a("sql"), 1500), prefix(c, 800))))
        }
        "chart_create" => Some(("chart", format!("图表「{}」（{}）", a("title"), a("type")), format!("```sql\n{}\n```", prefix(&a("sql"), 1200)))),
        "dashboard_create" => {
            let t = args["spec"]["title"].as_str().unwrap_or("").to_string();
            Some(("dashboard", format!("看板「{t}」"), prefix(c, 600)))
        }
        "dashboard_update" => Some(("dashboard", format!("修改看板 {}", a("id")), prefix(c, 400))),
        "data_export" => Some(("export", prefix(&one(c).replace("✅ ", ""), 160), prefix(c, 400))),
        "db_extract" | "db_refresh" => Some(("db", format!("从数据库 {} 抽取：{}", a("connection"), prefix(&one(c).replace("✅ ", ""), 140)), prefix(c, 1000))),
        "memory_write" => Some(("memory", format!("记住「{}」", a("name")), prefix(&a("content"), 600))),
        "relation_define" if args.get("action").is_none() => Some(("relation", prefix(&one(c), 160), prefix(c, 400))),
        _ => None,
    }
}

pub fn ymd(secs: f64) -> String { let (y, m, d, ..) = local_time(secs); format!("{y:04}-{m:02}-{d:02}") }
fn md(secs: f64) -> String { let (_, m, d, ..) = local_time(secs); format!("{m:02}-{d:02}") }

/// (question, final answer of that turn) pairs of a conversation, oldest first.
pub fn turns(msgs: &[ChatMessage]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for m in msgs {
        if m.role == Role::User && !m.is_meta { out.push((m.content.clone(), String::new())); }
        else if m.role == Role::Assistant && !m.content.trim().is_empty() {
            if let Some(last) = out.last_mut() { last.1 = m.content.clone(); }
        }
    }
    out
}

/// First meaningful line of an answer (headings / table borders skipped), for the one-line conclusion.
fn first_line(s: &str) -> String {
    s.lines().map(|l| l.trim().trim_start_matches(['#', '>', '-', '*', ' '])).find(|l| l.chars().count() >= 6 && !l.starts_with('|') && !l.starts_with("```"))
        .map(|l| prefix(&l.replace("**", ""), 100)).unwrap_or_default()
}

/// Notes sections worth carrying to another chat.
const NOTE_SECTIONS: &[&str] = &["当前状态", "关键发现", "产物", "口径与定义"];

fn note_sections(notes: &str) -> String {
    let mut out = vec![];
    let mut keep = false;
    for l in notes.lines() {
        if l.starts_with("# ") { keep = NOTE_SECTIONS.iter().any(|s| l.contains(s)); if keep { out.push(l.to_string()); } continue; }
        if keep && !l.trim().is_empty() && !(l.starts_with('_') && l.ends_with('_')) { out.push(l.to_string()); }
    }
    let s = out.join("\n");
    if out.iter().all(|l| l.starts_with("# ")) { String::new() } else { prefix(&s, 2500) }
}

/// The chat summary stored for later chats: (one-line conclusion, body). Built from the conversation (question →
/// answer per turn, newest kept), the work log of the chat and the session notes — no model call.
pub fn summary(msgs: &[ChatMessage], log: &[(i64, String, f64, String, String)], notes: Option<&str>) -> Option<(String, String)> {
    let ts = turns(msgs);
    if ts.is_empty() { return None; }
    let mut body = vec![];
    if let Some(c) = msgs.iter().find(|m| m.is_meta && m.content.starts_with(crate::compact::SUMMARY_PREFIX)) {
        body.push(format!("## 更早的部分（压缩摘要）\n{}", prefix(&c.content[crate::compact::SUMMARY_PREFIX.len()..], 1200)));
    }
    let n = ts.len();
    let qa: Vec<String> = ts.iter().enumerate().skip(n.saturating_sub(6))
        .map(|(i, (q, a))| format!("{}. 问：{}\n   答：{}", i + 1, prefix(&q.replace('\n', " "), 160), prefix(&a.replace('\n', " "), 360))).collect();
    body.push(format!("## 问答（共 {n} 轮{}）\n{}", if n > 6 { "，只列最近 6 轮" } else { "" }, qa.join("\n")));
    if !log.is_empty() {
        body.push(format!("## 做过的操作\n{}", log.iter().rev().take(15).rev().map(|(id, _, t, _, title)| format!("- {} {title} [log:{id}]", md(*t))).collect::<Vec<_>>().join("\n")));
    }
    if let Some(s) = notes.map(note_sections).filter(|s| !s.is_empty()) { body.push(format!("## 会话笔记\n{s}")); }
    let last = ts.iter().rev().find(|(_, a)| !a.trim().is_empty()).map(|(_, a)| first_line(a)).unwrap_or_default();
    let oneline = if last.is_empty() { prefix(&ts[n - 1].0.replace('\n', " "), 80) } else { last };
    Some((crate::memory::redact(&oneline), crate::memory::redact(&prefix(&body.join("\n\n"), 6000))))
}

/// Recent chats of this project for the start of a new chat (claude-mem style: titles + ids, details on demand).
pub fn timeline(ix: &Index, scope: &Scope, current: &str) -> Option<String> {
    let mut lines: Vec<String> = ix.summaries_recent(scope, current, 5).into_iter()
        .map(|(sid, title, t, one)| format!("- {} 《{}》 {} [id:{sid}]", ymd(t), prefix(&title, 40), prefix(&one, 90))).collect();
    // chats from before 0.2.0 have no summary yet: list them by title
    if lines.len() < 5 {
        let root = if let Scope::Project(p) = scope { Some(p.as_str()) } else { None };
        let have: Vec<String> = lines.clone();
        for s in ix.list_sessions(root, 12) {
            if lines.len() >= 5 { break; }
            let sid = s["id"].as_str().unwrap_or("");
            if sid == current || sid.is_empty() || have.iter().any(|l| l.contains(sid)) { continue; }
            if root.is_none() && !s["project_root"].is_null() { continue; }
            let title = s["title"].as_str().unwrap_or("");
            if title.is_empty() || title == "新会话" { continue; }
            lines.push(format!("- {} 《{}》 [id:{sid}]", ymd(s["updated"].as_f64().unwrap_or(0.0)), prefix(title, 40)));
        }
    }
    if lines.is_empty() { return None; }
    let log: Vec<String> = ix.worklog_recent(scope, None, current, 8).into_iter()
        .map(|(id, _, t, _, title)| format!("- {} {} [log:{id}]", md(t), prefix(&title, 90))).collect();
    let mut s = format!("## 最近的对话 / Recent chats（用户提到「上次 / 之前 / 刚才」时先看这里；要细节用 history_get，找更早的用 history_search；\
                         里面的数字来自旧对话，数据可能已变，引用时说明出处）\n{}", lines.join("\n"));
    if !log.is_empty() { s += &format!("\n最近的操作：\n{}", log.join("\n")); }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn entries_and_summary() {
        let ok = |s: &str| ToolResult::ok(s);
        assert!(entry("sql_query", &json!({"sql": "SELECT 1"}), &ToolResult::err("x")).is_none());
        assert!(entry("data_schema", &json!({}), &ok("x")).is_none());
        assert!(entry("data_import", &json!({"path": "a.csv", "preview": true}), &ok("✅ a: 1 行")).is_none());
        let (k, t, _) = entry("data_import", &json!({"path": "a.csv"}), &ok("✅ orders: 10 行 × 3 列，策略=x\n下一步")).unwrap();
        assert_eq!(k, "import");
        assert!(t.contains("orders: 10 行"), "{t}");
        let (_, t, d) = entry("sql_query", &json!({"sql": "SELECT sum(x) FROM o", "question": "10 月 GMV"}), &ok("row_count=1\n| 1234 |")).unwrap();
        assert_eq!(t, "查询：10 月 GMV");
        assert!(d.contains("SELECT sum(x)") && d.contains("1234"));

        let mut msgs = vec![ChatMessage::user("10 月 GMV 是多少？"), ChatMessage::new(Role::Assistant, "## 结果\n10 月 GMV 为 **1234.5 万**，环比 +8%。")];
        msgs.push(ChatMessage::user("按大区拆一下"));
        let mut meta = ChatMessage::user("<context>x</context>"); meta.is_meta = true; msgs.push(meta);
        let log = vec![(7, "s".to_string(), crate::text::now(), "sql".to_string(), "查询：10 月 GMV".to_string())];
        let notes = "# 当前状态 / Current state\n_正在做什么_\n按大区拆分 GMV\n# 错误与纠正\n不要带这一节";
        let (one, body) = summary(&msgs, &log, Some(notes)).unwrap();
        assert_eq!(one, "10 月 GMV 为 1234.5 万，环比 +8%。");
        assert!(body.contains("1. 问：10 月 GMV") && body.contains("2. 问：按大区拆一下") && body.contains("[log:7]"), "{body}");
        assert!(body.contains("按大区拆分 GMV") && !body.contains("不要带这一节") && !body.contains("<context>"));
        assert!(summary(&[], &[], None).is_none());
    }
    #[test]
    fn timeline_lists_project_chats_only() {
        let ix = Index::memory();
        let sa = Scope::Project("/p/a".into());
        for (s, p, t) in [("a1", Some("/p/a"), "GMV 分析"), ("a2", Some("/p/a"), "客户分层"), ("b1", Some("/p/b"), "库存"), ("cur", Some("/p/a"), "新会话")] {
            ix.upsert_session(s, p); ix.set_title(s, t);
        }
        ix.summary_set("a1", Some("/p/a"), "GMV 分析", "10 月 GMV 1234.5 万", "…");
        ix.worklog_add("a1", Some("/p/a"), "sql", "查询：10 月 GMV", "");
        let t = timeline(&ix, &sa, "cur").unwrap();
        assert!(t.contains("《GMV 分析》 10 月 GMV 1234.5 万 [id:a1]") && t.contains("《客户分层》 [id:a2]") && t.contains("查询：10 月 GMV"), "{t}");
        assert!(!t.contains("库存") && !t.contains("[id:cur]"));
        assert!(timeline(&Index::memory(), &sa, "cur").is_none());
    }
}
