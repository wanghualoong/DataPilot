//! Project / agent / user topic memories: `<dir>/MEMORY.md` index + one markdown file per topic with frontmatter.
//! Same file format as the Swift `ProjectMemory` (both cores read and write the same folders).
use std::path::{Path, PathBuf};

pub const TYPES: &[&str] = &["user", "feedback", "project", "reference"];
pub const INDEX_MAX_LINES: usize = 200;
pub const INDEX_MAX_CHARS: usize = 25_000;

#[derive(Clone, Debug)]
pub struct Topic { pub file: String, pub name: String, pub description: String, pub kind: String, pub body: String, pub modified: f64 }

pub fn project_dir(root: &Path) -> PathBuf { root.join(".datapilot/memory") }
pub fn user_dir(app_support: &Path) -> PathBuf { app_support.join("memory") }

pub fn parse(text: &str, file: &str, modified: f64) -> Option<Topic> {
    if !text.starts_with("---") { return None; }
    let lines: Vec<&str> = text.split('\n').collect();
    let end = lines.iter().skip(1).position(|l| l.trim() == "---")? + 1;
    let mut meta = std::collections::HashMap::new();
    for l in &lines[1..end] {
        if let Some((k, v)) = l.split_once(':') {
            let mut v = v.trim().to_string();
            if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) { v = v[1..v.len() - 1].to_string(); }
            if !k.trim().is_empty() && !v.is_empty() { meta.insert(k.trim().to_string(), v); }
        }
    }
    let body = lines[end + 1..].join("\n").trim().to_string();
    let kind = meta.get("type").filter(|t| TYPES.contains(&t.as_str())).cloned().unwrap_or_else(|| "project".into());
    Some(Topic { file: file.into(), name: meta.get("name").cloned().unwrap_or_else(|| file.trim_end_matches(".md").into()),
                 description: meta.get("description").cloned().unwrap_or_default(), kind, body, modified })
}

pub fn render(t: &Topic) -> String {
    let q = |s: &str| if s.contains(':') || s.contains('#') { format!("\"{}\"", s.replace('"', "'")) } else { s.to_string() };
    format!("---\nname: {}\ndescription: {}\ntype: {}\n---\n\n{}\n", q(&t.name), q(&t.description.replace('\n', " ")), t.kind, t.body)
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for ch in s.to_lowercase().chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '_' { out.push(ch) } else if !out.ends_with('-') { out.push('-') }
    }
    let out = out.trim_matches('-').to_string();
    let out = if out.is_empty() { format!("memory-{}", crate::text::short_id(6)) } else { out };
    out.chars().take(60).collect()
}

fn mtime(p: &Path) -> f64 {
    std::fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Topics, newest first.
pub fn topics(d: &Path, limit: usize) -> Vec<Topic> {
    let mut out: Vec<Topic> = std::fs::read_dir(d).into_iter().flatten().flatten().filter_map(|e| {
        let p = e.path();
        let f = p.file_name()?.to_str()?.to_string();
        if !f.ends_with(".md") || f == "MEMORY.md" || f.starts_with('.') { return None; }
        let t = std::fs::read_to_string(&p).ok()?;
        let m = mtime(&p);
        Some(parse(&t, &f, m).unwrap_or(Topic { file: f.clone(), name: f.trim_end_matches(".md").into(), description: crate::text::prefix(&t, 80),
                                                 kind: "project".into(), body: t, modified: m }))
    }).collect();
    out.sort_by(|a, b| b.modified.partial_cmp(&a.modified).unwrap_or(std::cmp::Ordering::Equal));
    out.truncate(limit);
    out
}

/// MEMORY.md as loaded into the prompt, at most 200 lines / 25k chars (the file itself is untouched). When it is
/// longer, the lines kept are: everything that is not a topic line (the consolidation's core block, headings), then
/// topic lines ranked by use (.usage.json count) and recency (file mtime) — new topics are appended at the end of the
/// file, so a plain head cut would drop exactly the newest ones. The rest stays reachable via recall / memory_search.
pub fn load_index(d: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(d.join("MEMORY.md")).ok()?;
    let text = raw.trim();
    if text.is_empty() { return None; }
    let lines: Vec<&str> = text.split('\n').collect();
    let fits = |ls: &[&str]| ls.len() <= INDEX_MAX_LINES && ls.iter().map(|l| l.chars().count() + 1).sum::<usize>() <= INDEX_MAX_CHARS;
    if fits(&lines) { return Some(text.to_string()); }
    let file_of = |l: &str| -> Option<String> {
        let a = l.find("](")? + 2;
        let b = l[a..].find(')')? + a;
        Some(l[a..b].to_string()).filter(|f| f.ends_with(".md"))
    };
    let usage: serde_json::Value = std::fs::read_to_string(d.join(".usage.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let now = crate::text::now();
    let mut topics: Vec<(f64, usize)> = vec![];
    let mut keep: Vec<bool> = vec![false; lines.len()];
    let (mut n, mut chars) = (0usize, 0usize);
    for (i, l) in lines.iter().enumerate() {
        match file_of(l) {
            Some(f) => {
                let uses = usage[&f]["count"].as_f64().unwrap_or(0.0);
                let age = ((now - mtime(&d.join(&f))) / 86400.0).max(0.0);
                topics.push(((1.0 + uses).ln() + 1.0 / (1.0 + age / 30.0), i));
            }
            None if n < INDEX_MAX_LINES / 2 => { keep[i] = true; n += 1; chars += l.chars().count() + 1; }
            None => {}
        }
    }
    topics.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let budget_lines = INDEX_MAX_LINES.saturating_sub(2);
    let budget_chars = INDEX_MAX_CHARS.saturating_sub(200);
    let mut dropped = 0;
    for (_, i) in topics {
        let c = lines[i].chars().count() + 1;
        if n < budget_lines && chars + c <= budget_chars { keep[i] = true; n += 1; chars += c; } else { dropped += 1; }
    }
    let mut s: String = lines.iter().zip(&keep).filter(|(_, k)| **k).map(|(l, _)| *l).collect::<Vec<_>>().join("\n");
    if chars > INDEX_MAX_CHARS { s = s.chars().take(budget_chars).collect(); }
    s += &format!("\n\n> 另有 {dropped} 条记忆没有列在这里（按使用次数和新旧挑选了上面的条目）：与问题相关的会自动附上，也可以用 memory_search 查找。");
    Some(s)
}

fn set_index_line(d: &Path, file: &str, line: Option<&str>) -> std::io::Result<()> {
    let u = d.join("MEMORY.md");
    let cur = std::fs::read_to_string(&u).unwrap_or_default();
    let mut lines: Vec<String> = if cur.is_empty() { vec![] } else { cur.split('\n').map(String::from).collect() };
    let key = format!("]({file})");
    match lines.iter().position(|l| l.contains(&key)) {
        Some(i) => { if let Some(l) = line { lines[i] = l.into() } else { lines.remove(i); } }
        None => { if let Some(l) = line { lines.push(l.into()) } }
    }
    std::fs::write(&u, lines.join("\n").trim_matches('\n').to_string() + "\n")
}

pub fn write(d: &Path, name: &str, description: &str, kind: &str, body: &str, file: Option<&str>) -> Result<Topic, String> {
    std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    let name = redact(name.trim());
    if name.is_empty() { return Err("memory name is required".into()); }
    // an explicit file updates that topic; an empty one ("" or ".md", as some models pass) counts as none
    let given = file.map(|f| Path::new(f).file_name().and_then(|x| x.to_str()).unwrap_or(f).trim().to_string())
        .filter(|f| !f.trim_end_matches(".md").trim().is_empty());
    let mut f = match given {
        Some(mut f) => { if !f.ends_with(".md") { f += ".md"; } f }
        None => free_file(d, &name),
    };
    if f == "MEMORY.md" { f = "memory-index-topic.md".into(); }
    let desc = if description.is_empty() { crate::text::prefix(body, 80) } else { description.to_string() };
    let t = Topic { file: f.clone(), name, description: redact(&desc), kind: if TYPES.contains(&kind) { kind.into() } else { "project".into() },
                    body: redact(body.trim()), modified: crate::text::now() };
    std::fs::write(d.join(&f), render(&t)).map_err(|e| e.to_string())?;
    let line = format!("- [{}]({}) — {}", t.name, f, crate::text::prefix(&t.description.replace('\n', " "), 150));
    set_index_line(d, &f, Some(&line)).map_err(|e| e.to_string())?;
    Ok(t)
}

/// File for a new topic named `name`: its slug, or slug-2, slug-3… when that file holds a topic with another name
/// (a topic with the same name is updated in place, as before) — two topics never share a file.
fn free_file(d: &Path, name: &str) -> String {
    let base = slug(name);
    for i in 1..1000 {
        let f = if i == 1 { format!("{base}.md") } else { format!("{base}-{i}.md") };
        let Ok(text) = std::fs::read_to_string(d.join(&f)) else { return f };
        if parse(&text, &f, 0.0).map(|t| t.name == name).unwrap_or(false) { return f; }
    }
    format!("{base}-{}.md", crate::text::short_id(6))
}

/// Topic files with an empty name (".md", written by older versions when a model passed an empty `file`; hidden from
/// `topics` and overwritten by the next such write) get a real name, and their MEMORY.md line follows. Returns renames.
pub fn repair(d: &Path) -> Vec<String> {
    let mut out = vec![];
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let Some(f) = e.file_name().to_str().map(String::from) else { continue };
        if !f.ends_with(".md") || !f.trim_end_matches(".md").trim().is_empty() { continue; }
        let Ok(text) = std::fs::read_to_string(e.path()) else { continue };
        let Some(t) = parse(&text, &f, 0.0) else { continue };
        let to = free_file(d, &t.name);
        if d.join(&to).exists() || std::fs::rename(e.path(), d.join(&to)).is_err() { continue; }
        let _ = set_index_line(d, &f, None);
        let _ = index_topic(d, &to);
        out.push(format!("{f} → {to}"));
    }
    out
}

/// Add / refresh the MEMORY.md line of an existing topic file (after a restore copied it in).
pub fn index_topic(d: &Path, file: &str) -> Result<(), String> {
    let text = std::fs::read_to_string(d.join(file)).map_err(|e| e.to_string())?;
    let t = parse(&text, file, 0.0).ok_or_else(|| format!("{file}: not a memory topic"))?;
    let line = format!("- [{}]({}) — {}", t.name, file, crate::text::prefix(&t.description.replace('\n', " "), 150));
    set_index_line(d, file, Some(&line)).map_err(|e| e.to_string())
}

pub fn delete(d: &Path, file: &str) -> Result<(), String> {
    let f = Path::new(file).file_name().and_then(|x| x.to_str()).unwrap_or(file).to_string();
    let _ = std::fs::remove_file(d.join(&f));
    set_index_line(d, &f, None).map_err(|e| e.to_string())
}

/// Replace secrets before anything is persisted (same intent as the Swift `SecretRedactor`).
pub fn redact(s: &str) -> String {
    use std::sync::OnceLock;
    static RES: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    let res = RES.get_or_init(|| vec![
        (regex::Regex::new(r"\bsk-[A-Za-z0-9_\-]{16,}").unwrap(), "[REDACTED_SECRET]"),
        (regex::Regex::new(r"\b(ghp|gho|xox[abp])_?[A-Za-z0-9_\-]{16,}").unwrap(), "[REDACTED_SECRET]"),
        (regex::Regex::new(r"(?i)\b(password|passwd|pwd|token|api[_-]?key|secret)(\s*[:=：]\s*)\S+").unwrap(), "${1}${2}[REDACTED_SECRET]"),
        (regex::Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._\-]{16,}").unwrap(), "Bearer [REDACTED_SECRET]"),
    ]);
    let mut out = s.to_string();
    for (re, rep) in res { out = re.replace_all(&out, *rep).into_owned(); }
    out
}

/// Character bigrams without whitespace / punctuation (Swift `Retriever.bigrams`).
pub fn bigrams(s: &str) -> std::collections::HashSet<String> {
    let c: Vec<char> = s.to_lowercase().chars().filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation() && !"，。、；：？！“”‘’（）【】《》—…".contains(*c)).collect();
    if c.len() < 2 { return c.iter().map(|x| x.to_string()).collect(); }
    c.windows(2).map(|w| w.iter().collect()).collect()
}

/// |a ∩ b| / |a|
pub fn overlap(a: &std::collections::HashSet<String>, b: &std::collections::HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() { return 0.0; }
    a.intersection(b).count() as f64 / a.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        let d = std::env::temp_dir().join(format!("dpmem-{}", crate::text::short_id(6)));
        let t = write(&d, "GMV 口径", "只算已支付", "project", "规则 password=abc123 sk-abcdefghijklmnopqrstu", None).unwrap();
        let back = topics(&d, 10);
        assert_eq!(back[0].name, "GMV 口径");
        assert!(back[0].body.contains("[REDACTED_SECRET]") && !back[0].body.contains("abc123"));
        assert!(load_index(&d).unwrap().contains(&t.file));
        delete(&d, &t.file).unwrap();
        assert!(topics(&d, 10).is_empty());
    }
    #[test]
    fn chinese_names_never_overwrite() {
        let d = std::env::temp_dir().join(format!("dpmem-{}", crate::text::short_id(6)));
        let a = write(&d, "ERP 项目选择方法", "a", "feedback", "规则 A", Some("")).unwrap();
        let b = write(&d, "报表导出口径", "b", "feedback", "规则 B", Some(".md")).unwrap();
        assert_eq!(a.file, "erp-项目选择方法.md");
        assert_eq!(b.file, "报表导出口径.md");
        // same slug, different name → numbered file; same name → updated in place
        assert_eq!(write(&d, "报表-导出口径", "c", "feedback", "规则 C", None).unwrap().file, "报表-导出口径.md");
        assert_eq!(write(&d, "报表 导出口径", "e", "feedback", "规则 E", None).unwrap().file, "报表-导出口径-2.md");
        assert_eq!(write(&d, "报表 导出口径", "e2", "feedback", "规则 E2", None).unwrap().file, "报表-导出口径-2.md");
        assert_eq!(topics(&d, 10).len(), 4);
        // an old ".md" topic gets a real name and its index line follows
        std::fs::write(d.join(".md"), "---\nname: 旧记忆\ndescription: x\ntype: user\n---\n\nbody\n").unwrap();
        let idx = std::fs::read_to_string(d.join("MEMORY.md")).unwrap() + "- [旧记忆](.md) — x\n";
        std::fs::write(d.join("MEMORY.md"), idx).unwrap();
        assert_eq!(repair(&d), vec![".md → 旧记忆.md".to_string()]);
        let idx = load_index(&d).unwrap();
        assert!(idx.contains("](旧记忆.md)") && !idx.contains("](.md)"));
        assert_eq!(topics(&d, 10).len(), 5);
        assert!(repair(&d).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn long_index_keeps_newest_and_core() {
        let d = std::env::temp_dir().join(format!("dpmemidx-{}", crate::text::short_id(6)));
        for i in 0..260 { write(&d, &format!("规则{i:03}"), &format!("说明 {i}"), "project", "x", None).unwrap(); }
        // core block written by consolidation sits at the top
        let idx = std::fs::read_to_string(d.join("MEMORY.md")).unwrap();
        std::fs::write(d.join("MEMORY.md"), format!("<!-- core:start -->\n## 核心口径\n- GMV 只算已支付\n<!-- core:end -->\n\n{idx}")).unwrap();
        let old = d.join("规则000.md");
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(300 * 86400)).unwrap();
        let s = load_index(&d).unwrap();
        assert!(s.lines().count() <= INDEX_MAX_LINES + 2, "{}", s.lines().count());
        assert!(s.contains("GMV 只算已支付") && s.contains("规则259") && s.contains("另有"));
        assert!(!s.contains("[规则000]"), "the oldest unused topic is the one left out");
        let _ = std::fs::remove_dir_all(&d);
    }
}
