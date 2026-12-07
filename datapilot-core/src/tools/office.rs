//! office: check generated Word / PowerPoint / Excel files the way a person would — render pages to images (layout,
//! overflow, overlap), convert formats, recalculate formulas and list the cells that end in errors. Runs LibreOffice
//! (system install or downloaded once after an approval card) through `crate::office` (macOS: inside Seatbelt).
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::agent::{free_name, resolve_in, write_url};
use super::{imp, sv, Impl, ToolCtx, ToolResult};
use crate::text;

pub fn register(m: &mut HashMap<&'static str, Impl>) {
    m.insert("office", imp(office, |a| {
        let name = Path::new(&sv(a, "path")).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
        match sv(a, "action").as_str() {
            "convert" => format!("转换 {name} → {}", sv(a, "to")),
            "recalc" => format!("重算公式 {name}"),
            _ => format!("渲染检查 {name}"),
        }
    }));
}

/// LibreOffice for this tool: when none is found, ask once (approval card, kind `office_install`) to download the
/// official package from The Document Foundation.
fn soffice_or_install(c: &ToolCtx) -> Result<PathBuf, String> {
    let sup = &c.shared.paths.app_support;
    if let Some(x) = crate::office::find(sup) { return Ok(x); }
    if c.shared.settings.local_only { return Err("本机没有 LibreOffice，本地模式下不能下载。请告诉用户：可以手动安装 LibreOffice，或关闭本地模式后再试；这次先跳过排版检查。".into()); }
    let id = format!("office_{}", text::short_id(8));
    (c.emit)(crate::events::approval_required(&id, "office", "下载 LibreOffice（约 300 MB，仅首次）", "network", &json!({}),
                                              "office_install", crate::office::HOST));
    let (choice, _) = c.shared.broker.wait_approval(&id);
    if matches!(choice, crate::permissions::Choice::Deny) {
        return Err("用户暂不安装 LibreOffice。请跳过渲染 / 重算这一步，并在回复里说明文件没有做排版检查。".into());
    }
    let agent = super::web::download_agent(c, crate::office::BASE)?;
    let progress = |m: &str| (c.emit)(crate::events::tool_progress(&c.call_id, m));
    match crate::office::install(sup, &agent, &c.shared.broker.cancel, &progress) {
        Ok(exe) => { (c.emit)(crate::events::notice("✅ LibreOffice 已安装，之后可以检查 Word / PPT / Excel 文件的排版和公式。")); Ok(exe) }
        Err(e) => { (c.emit)(crate::events::notice(&format!("⚠️ LibreOffice 安装失败：{e}"))); Err(format!("LibreOffice 安装失败：{e}")) }
    }
}

fn ext(p: &Path) -> String { p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default() }
fn stem(p: &Path) -> String { p.file_stem().map(|e| e.to_string_lossy().to_string()).unwrap_or_else(|| "file".into()) }

/// `--convert-to` filter for a target format.
pub fn filter(to: &str) -> Option<&'static str> {
    Some(match to {
        "pdf" => "pdf",
        "docx" => "docx:MS Word 2007 XML",
        "xlsx" => "xlsx:Calc Office Open XML",
        "pptx" => "pptx:Impress MS PowerPoint 2007 XML",
        _ => return None,
    })
}

const DOCS: &[&str] = &["docx", "doc", "dotx", "odt", "rtf", "pptx", "ppt", "odp", "xlsx", "xlsm", "xls", "ods", "csv", "txt", "html", "htm"];
const SHEETS: &[&str] = &["xlsx", "xlsm", "xls", "ods"];

/// Files the agent may change: the session workspace and the project's outputs/ (same rule as the sandbox).
fn writable(c: &ToolCtx, p: &Path) -> bool {
    let canon = |x: &Path| crate::platform::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
    let p = canon(p);
    [Some(c.workspace().to_path_buf()), c.shared.outputs_dir()].into_iter().flatten().any(|r| p.starts_with(canon(&r)))
}

/// One conversion into a fresh folder under the workspace tmp/office/; returns the produced file.
fn run_convert(c: &ToolCtx, exe: &Path, src: &Path, to: &str, dir: &Path) -> Result<PathBuf, String> {
    let roots: Vec<PathBuf> = c.shared.project_root.iter().cloned().collect();
    let j = crate::office::Job { exe, app_support: &c.shared.paths.app_support, workspace: c.workspace(), read_roots: &roots, cancel: &c.shared.broker.cancel };
    (c.emit)(crate::events::tool_progress(&c.call_id, "LibreOffice 转换中…"));
    crate::office::convert(&j, filter(to).ok_or("to 只能是 pdf / docx / xlsx / pptx")?, dir, src, 240)?;
    let out = dir.join(format!("{}.{to}", stem(src)));
    if out.is_file() { Ok(out) } else { Err("LibreOffice 没有生成文件（文件可能已损坏或加了密码）".into()) }
}

fn office(a: &Value, c: &ToolCtx) -> Result<ToolResult, String> {
    let src = resolve_in(&sv(a, "path"), &c.read_roots())?;
    if !src.is_file() { return Ok(ToolResult::err(format!("文件不存在：{}", sv(a, "path")))); }
    let e = ext(&src);
    let action = match sv(a, "action").as_str() { "" => "render".to_string(), x => x.to_string() };
    if !matches!(action.as_str(), "render" | "convert" | "recalc") { return Ok(ToolResult::err("action 只能是 render / convert / recalc")); }
    if action == "recalc" && !SHEETS.contains(&e.as_str()) { return Ok(ToolResult::err("recalc 只适用于 Excel / ODS 表格")); }
    if !(DOCS.contains(&e.as_str()) || (action == "render" && e == "pdf")) { return Ok(ToolResult::err(format!("不支持的文件类型：.{e}"))); }
    let dir = c.workspace().join("tmp").join("office").join(text::short_id(8));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    match action.as_str() {
        "convert" => {
            let to = sv(a, "to").to_lowercase();
            if filter(&to).is_none() { return Ok(ToolResult::err("to 只能是 pdf / docx / xlsx / pptx")); }
            if to == e { return Ok(ToolResult::err("源文件已经是这个格式")); }
            let exe = soffice_or_install(c)?;
            let out = run_convert(c, &exe, &src, &to, &dir)?;
            let target = write_url(c, &format!("{}.{to}", stem(&src)))?;
            let dst = free_name(target.parent().unwrap_or(c.workspace()), &target.file_name().unwrap_or_default().to_string_lossy());
            std::fs::create_dir_all(dst.parent().unwrap_or(c.workspace())).map_err(|e| e.to_string())?;
            std::fs::copy(&out, &dst).map_err(|e| format!("保存失败：{e}"))?;
            let _ = std::fs::remove_dir_all(&dir);
            Ok(ToolResult::with(format!("已转换为 {}", dst.display()), json!({"kind": "file", "path": dst.display().to_string()})))
        }
        "recalc" => {
            let exe = soffice_or_install(c)?;
            let out = run_convert(c, &exe, &src, "xlsx", &dir)?;
            let r = c.kernel("office_formulas", json!({"path": out.display().to_string()}), 120)?;
            let mut lines = vec![format!("公式 {} 个；错误 {} 个；重算后仍为空 {} 个。", r["formulas"], r["error_count"], r["empty_count"])];
            for x in r["errors"].as_array().into_iter().flatten().take(40) {
                lines.push(format!("- {} {} ← {}", x["cell"].as_str().unwrap_or(""), x["error"].as_str().unwrap_or(""), x["formula"].as_str().unwrap_or("")));
            }
            if let Some(em) = r["empty"].as_array().filter(|v| !v.is_empty()) {
                lines.push(format!("空值单元格（可能引用了 LibreOffice 不支持的函数，或引用为空）：{}",
                                   em.iter().take(20).filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", ")));
            }
            let mut display = json!({"kind": "office", "action": "recalc", "errors": r["error_count"], "formulas": r["formulas"]});
            if a["save"].as_bool().unwrap_or(false) {
                if e != "xlsx" { lines.push("（save 只支持 .xlsx，没有保存）".into()); }
                else {
                    // in place for files the agent made (workspace / outputs); originals in the project stay untouched
                    let dst = if writable(c, &src) { src.clone() } else {
                        let t = write_url(c, &format!("{}.xlsx", stem(&src)))?;
                        free_name(t.parent().unwrap_or(c.workspace()), &t.file_name().unwrap_or_default().to_string_lossy())
                    };
                    let tmp = dst.with_extension("xlsx.part");
                    std::fs::copy(&out, &tmp).and_then(|_| std::fs::rename(&tmp, &dst)).map_err(|e| { let _ = std::fs::remove_file(&tmp); format!("保存失败：{e}") })?;
                    lines.push(format!("已保存带计算结果的文件：{}", dst.display()));
                    display = json!({"kind": "file", "path": dst.display().to_string()});
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
            Ok(ToolResult::with(lines.join("\n"), display))
        }
        _ => {
            let pdf = if e == "pdf" { src.clone() } else { let exe = soffice_or_install(c)?; run_convert(c, &exe, &src, "pdf", &dir)? };
            let max = a["max_pages"].as_u64().unwrap_or(6).clamp(1, 12);
            (c.emit)(crate::events::tool_progress(&c.call_id, "生成页面图片…"));
            let r = c.kernel("office_render", json!({"path": pdf.display().to_string(), "out_dir": dir.display().to_string(),
                                                     "pages": a.get("pages").cloned().unwrap_or(Value::Null), "max_pages": max}), 180)?;
            let pages = r["pages"].as_array().cloned().unwrap_or_default();
            let mut text_out = vec![format!("共 {} 页，已渲染 {} 页{}。逐页检查：文字是否溢出 / 被截断、元素是否重叠、表格是否超出页边、字体是否缺失（方框）、空白页。",
                                            r["total"], pages.len(), if r["more"].as_bool().unwrap_or(false) { "（其余页可用 pages 指定）" } else { "" })];
            let (mut images, mut paths) = (vec![], vec![]);
            use base64::Engine as _;
            for p in &pages {
                let path = p["path"].as_str().unwrap_or("");
                if let Ok(b) = std::fs::read(path) {
                    images.push(crate::types::ImagePart { data_url: format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(b)) });
                    paths.push(path.to_string());
                }
                let t = p["text"].as_str().unwrap_or("");
                text_out.push(format!("--- 第 {} 页（{} 字）---\n{}", p["page"], p["chars"], text::prefix(t, 1500)));
            }
            Ok(ToolResult { content: text_out.join("\n"), is_error: false,
                            display: Some(json!({"kind": "office", "action": "render", "images": paths, "total": r["total"], "pdf": pdf.display().to_string()})),
                            images: if images.is_empty() { None } else { Some(images) } })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters() {
        assert_eq!(filter("xlsx"), Some("xlsx:Calc Office Open XML"));
        assert_eq!(filter("pdf"), Some("pdf"));
        assert!(filter("exe").is_none());
        assert_eq!(stem(Path::new("/a/报告 v2.docx")), "报告 v2");
        assert_eq!(ext(Path::new("/a/B.XLSX")), "xlsx");
    }
}
