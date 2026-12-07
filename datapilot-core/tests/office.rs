//! office tool end to end with a real LibreOffice (ignored: DP_SOFFICE=…/soffice cargo test --release --test office -- --ignored).
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

use datapilot_core::agent::Core;
use datapilot_core::events::Emit;
use datapilot_core::paths::Paths;
use datapilot_core::secrets::StaticSecrets;
use datapilot_core::tools::ToolCtx;
use datapilot_core::types::{Config, ModelRef, Provider};

#[test]
#[ignore]
fn office_tool_real() {
    assert!(std::env::var("DP_SOFFICE").is_ok(), "set DP_SOFFICE");
    let repo = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let support = std::env::temp_dir().join(format!("dp-office-{}", datapilot_core::text::short_id(6)));
    let mut cfg = Config::default();
    cfg.providers.push(Provider { id: "x".into(), name: "x".into(), base_url: "http://127.0.0.1:9".into(), proxy_mode: Some("none".into()), ..Default::default() });
    cfg.roles.main = Some(ModelRef { provider_id: "x".into(), model: "x".into(), capabilities: None });
    cfg.settings.memory_enabled = false;
    let core = Core::new(Paths::dev(support.clone()), cfg, Arc::new(StaticSecrets::default())).unwrap();
    let agent = core.open(None, None).unwrap();
    let ws = agent.shared.workspace.clone();
    // a docx and an xlsx with a good and a broken formula, made with the bundled Python
    let py = repo.join("build/vendor/python/bin/python3");
    let st = std::process::Command::new(&py).arg("-I").arg("-c").arg(r#"
import sys, docx, openpyxl
d = docx.Document(); d.add_heading('测试报告', 0)
for i in range(60): d.add_paragraph(f'第 {i} 段：' + '内容' * 30)
d.save(sys.argv[1] + '/r.docx')
wb = openpyxl.Workbook(); s = wb.active; s['A1'] = 2; s['A2'] = 3; s['A3'] = '=A1*A2'; s['A4'] = '=A1/0'; wb.save(sys.argv[1] + '/t.xlsx')
"#).arg(&ws).status().unwrap();
    assert!(st.success());
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let ev = events.clone();
    let emit: Emit = Arc::new(move |e: Value| ev.lock().unwrap().push(e));
    let ctx = ToolCtx { shared: &agent.shared, turn_id: "t".into(), call_id: "c".into(), emit, kernel_override: None, agent_memory_dir: None };
    let tool = core.registry.get("office").expect("office registered");

    let r = tool.run(&json!({"path": "r.docx"}), &ctx).unwrap();
    println!("{}", r.content.lines().next().unwrap_or(""));
    assert!(!r.is_error && r.images.as_ref().map(|v| v.len()).unwrap_or(0) >= 2, "{}", r.content);
    let d = r.display.unwrap();
    assert!(d["total"].as_u64().unwrap() >= 2 && d["images"][0].as_str().unwrap().ends_with("page-1.jpg"));

    let r = tool.run(&json!({"path": "t.xlsx", "action": "recalc", "save": true}), &ctx).unwrap();
    println!("{}", r.content);
    assert!(r.content.contains("错误 1 个") && r.content.contains("#DIV/0!") && r.content.contains("Sheet!A4"), "{}", r.content);

    let r = tool.run(&json!({"path": "t.xlsx", "action": "convert", "to": "pdf"}), &ctx).unwrap();
    assert!(!r.is_error, "{}", r.content);
    let r2 = tool.run(&json!({"path": "t.xlsx", "action": "convert", "to": "pdf"}), &ctx).unwrap();
    assert!(r2.content.contains("t (1).pdf"), "never overwrites: {}", r2.content);
    assert!(tool.run(&json!({"path": "t.xlsx", "action": "recalc", "to": "exe"}), &ctx).is_ok());
    assert!(tool.run(&json!({"path": "r.docx", "action": "recalc"}), &ctx).unwrap().is_error);
    assert!(tool.run(&json!({"path": "/etc/hosts"}), &ctx).is_err());
    agent.shutdown();
    core.shutdown();
    let _ = std::fs::remove_dir_all(&support);
}
