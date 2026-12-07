//! The agent loop (port of the Swift `AgentSession.runTurn` / `executeTools` / `executeOne` / `authorize`), plus
//! session notes, selective memory recall, verified-SQL examples and background memory work.
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use crate::compact;
use crate::events::{self, Emit};
use crate::kernel::{KernelClient, KernelProcess};
use crate::llm::{Client, Delta, LlmError};
use crate::notes::{self, SessionNotes};
use crate::paths::Paths;
use crate::permissions::{self, Choice, Decision, Engine, Mode, Risk, ToolView};
use crate::prompt;
use crate::recall;
use crate::secrets::SecretStore;
use crate::session::{load_transcript, Shared};
use crate::text::{self, estimate_tokens, truncate_middle};
use crate::tools::{validate, Registry, ToolCtx, ToolResult};
use crate::types::{ChatMessage, Config, ModelRef, Role, ToolCall};

fn spec_tokens(t: &crate::types::ToolSpec) -> usize {
    estimate_tokens(&t.name) + estimate_tokens(&t.description) + estimate_tokens(&t.parameters.to_string()) + 10
}

/// Process-wide state: paths, config, secrets, tool registry, index, one kernel per data workspace.
pub struct Core {
    pub paths: Paths,
    pub config: Mutex<Config>,
    pub secrets: Arc<dyn SecretStore>,
    pub registry: Arc<Registry>,
    pub index: Arc<crate::index::Index>,
    /// UI data layer on app.sqlite (shared with the SwiftUI app).
    pub ui: Arc<crate::ui::UiDb>,
    kernels: Mutex<HashMap<PathBuf, Arc<KernelProcess>>>,
}

impl Core {
    pub fn new(paths: Paths, config: Config, secrets: Arc<dyn SecretStore>) -> Result<Arc<Core>, String> {
        let registry = Arc::new(Registry::load(&paths.tool_contracts())?);
        let index = Arc::new(crate::index::Index::open(&paths.app_support.join("index.sqlite"))?);
        let app_db = paths.app_support.join("app.sqlite");
        let ui = Arc::new(crate::ui::UiDb::open(&paths.app_support)?);
        for r in crate::memory::repair(&crate::memory::user_dir(&paths.app_support)) { eprintln!("memory file renamed: {r}"); }
        if app_db.exists() {
            let (q, d) = index.import_legacy(&app_db);
            if q + d > 0 { eprintln!("imported {q} Q-SQL examples and {d} datasets from app.sqlite"); }
        }
        Ok(Arc::new(Core { paths, config: Mutex::new(config), secrets, registry, index, ui, kernels: Mutex::new(HashMap::new()) }))
    }

    fn kernel(&self, workspace: &Path, project_root: Option<&Path>) -> Arc<KernelProcess> {
        let mut g = self.kernels.lock().unwrap();
        g.entry(workspace.to_path_buf()).or_insert_with(|| {
            let k = KernelProcess::new(workspace.to_path_buf(), self.paths.clone(), project_root.map(Path::to_path_buf));
            k.set_small_rows(self.config.lock().unwrap().settings.small_row_threshold as u64);
            Arc::new(k)
        }).clone()
    }

    /// Stop kernels idle for `secs` (none of `busy` workspaces). Returns how many were stopped.
    pub fn reap_idle(&self, secs: f64, busy: &HashSet<PathBuf>) -> usize {
        let ks: Vec<(PathBuf, Arc<KernelProcess>)> = self.kernels.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        ks.into_iter().filter(|(w, k)| !busy.contains(w) && k.reap_if_idle(secs)).count()
    }

    /// Any kernel process alive (the weekly automatic backup waits until all are idle-stopped).
    pub fn kernels_running(&self) -> bool { self.kernels.lock().unwrap().values().any(|k| k.is_running()) }

    /// Stop every kernel (before a restore rewrites their files); the next call starts them again.
    pub fn close_all_kernels(&self) {
        let ks: Vec<Arc<KernelProcess>> = self.kernels.lock().unwrap().drain().map(|(_, k)| k).collect();
        for k in ks { k.shutdown(); }
    }

    /// Project removed from the app: stop its kernel and forget it.
    pub fn close_workspace(&self, workspace: &Path) -> bool {
        let k = self.kernels.lock().unwrap().remove(workspace);
        if let Some(k) = &k { k.shutdown(); }
        k.is_some()
    }

    /// One-shot completion with the fast model (falls back to the main model), no tools.
    pub fn fast_complete(&self, system: &str, user: &str) -> Result<String, String> {
        let roles = self.config.lock().unwrap().roles.clone();
        let mut m = roles.fast.or(roles.main).ok_or("尚未配置模型 / no model configured")?;
        let mut caps = m.caps();
        caps.thinking_enabled = false;
        m.capabilities = Some(caps);
        let c = self.client_for(&m)?;
        let r = c.complete(&m, &[ChatMessage::system(system), ChatMessage::user(user)]).map_err(|e| e.to_string())?;
        Ok(r.content.trim().to_string())
    }

    pub fn shutdown(&self) {
        for (_, k) in self.kernels.lock().unwrap().drain() { k.shutdown(); }
        crate::chrome::shutdown_all();
        crate::ssh_tunnel::shutdown_all();
        crate::mcp::shutdown();
    }

    pub fn client_for(&self, m: &ModelRef) -> Result<Client, String> {
        let p = {
            let cfg = self.config.lock().unwrap();
            cfg.providers.iter().find(|p| p.id == m.provider_id).or(cfg.providers.first())
                .ok_or_else(|| format!("找不到模型服务 / Provider not found for {}", m.model))?.clone()
        };
        let key = self.secrets.api_key(&p.id);
        self.client_for_provider(p, key)
    }

    /// Global proxy setting for model clients ("system" is resolved per URL / PAC by the client).
    pub fn global_proxy(&self) -> Option<String> {
        let cfg = self.config.lock().unwrap();
        let s = &cfg.settings;
        match s.proxy_mode.as_str() {
            "custom" if !s.proxy_host.is_empty() && s.proxy_port > 0 => Some(format!("http://{}:{}", s.proxy_host, s.proxy_port)),
            "system" => Some("system".to_string()),
            _ => None,
        }
    }

    pub fn client_for_provider(&self, p: crate::types::Provider, api_key: Option<String>) -> Result<Client, String> {
        Client::new(p, api_key, self.global_proxy())
    }

    /// Create (id = None) or reopen a session. Layout matches the Swift `SessionStore`.
    pub fn open(self: &Arc<Self>, id: Option<&str>, project_root: Option<PathBuf>) -> Result<Agent, String> {
        let new = id.is_none();
        let id = id.map(String::from).unwrap_or_else(text::session_id);
        let (dir, workspace) = match &project_root {
            Some(r) => (r.join(".datapilot/sessions").join(&id), r.join(".datapilot/data")),
            None => { let d = self.paths.sessions_dir().join(&id); (d.clone(), d.join("workspace")) }
        };
        std::fs::create_dir_all(workspace.join("uploads")).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        if let Some(r) = &project_root {
            for x in crate::memory::repair(&crate::memory::project_dir(r)) { eprintln!("memory file renamed: {x}"); }
            let pj = r.join(".datapilot/project.json");
            if !pj.exists() {
                let name = r.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let _ = std::fs::write(&pj, serde_json::to_string_pretty(&json!({"id": text::short_id(12), "name": name, "app": "DataPilot", "version": 1})).unwrap());
            }
        }
        let cfg = self.config.lock().unwrap().clone();
        let model = cfg.roles.main.clone().ok_or("尚未配置主对话模型 / No main model configured")?;
        let mode = Mode::parse(&cfg.settings.default_mode).unwrap_or(Mode::Ask);
        let process = self.kernel(&workspace, project_root.as_deref());
        let kernel = KernelClient { process, ns: project_root.as_ref().map(|_| id.clone()) };
        let mut sh = Shared::new(id.clone(), self.paths.clone(), workspace, project_root, kernel, Engine::new(mode, cfg.rules.clone()),
                                 cfg.settings.clone(), self.secrets.clone(), dir.join("transcript.jsonl"), self.index.clone());
        sh.ui = Some(self.ui.clone());
        let shared = Arc::new(sh);
        self.ui.ensure_session(&id, shared.project_root.as_ref().map(|p| p.to_string_lossy().to_string()).as_deref());
        self.index.upsert_session(&id, shared.project_root.as_ref().map(|p| p.to_string_lossy().to_string()).as_deref());
        let mut context = vec![];
        let mut last_tokens = 0;
        if new {
            shared.record(json!({"type": "session_meta", "payload": {"id": id, "created": text::now(), "app": "DataPilot", "core": "rust"}}));
        } else {
            let l = load_transcript(&shared.transcript);
            *shared.todos.lock().unwrap() = l.todos;
            *shared.datasets.lock().unwrap() = l.datasets;
            *shared.family.lock().unwrap() = l.family;
            context = l.context;
            last_tokens = l.last_tokens;
        }
        let notes_path = if shared.project_root.is_some() { dir.join("notes.md") } else { shared.workspace.join("notes.md") };
        let notes = Arc::new(SessionNotes::new(notes_path, &self.paths));
        let client = Arc::new(self.client_for(&model)?);
        let fast = cfg.roles.fast.clone();
        let fast_client = fast.as_ref().and_then(|f| self.client_for(f).ok()).map(Arc::new);
        let memory_cursor = context.len();
        Ok(Agent { shared, registry: self.registry.clone(), model, fast, client, fast_client, context, ctx_blocks: vec![], ctx_appended: 0, memory_frozen: Mutex::new(None),
                   last_context_tokens: last_tokens, compact_failures: 0, cache_base: None, notes, recalled_files: HashSet::new(), recalled_bytes: 0,
                   recall_rx: Mutex::new(None), memory_cursor, after_turn_slot: Arc::new(Mutex::new((false, None, vec![]))), loaded_mcp: Mutex::new(vec![]),
                   recent_chats: Mutex::new(None) })
    }
}

pub struct Agent {
    pub shared: Arc<Shared>,
    pub registry: Arc<Registry>,
    pub model: ModelRef,
    pub fast: Option<ModelRef>,
    pub(crate) client: Arc<Client>,
    pub(crate) fast_client: Option<Arc<Client>>,
    pub context: Vec<ChatMessage>,
    /// Per-turn context blocks (key, text) as the live context currently states them, and the tokens of the update
    /// messages appended since the last full injection (append-only context keeps the server's prefix cache).
    ctx_blocks: Vec<(String, String)>,
    ctx_appended: usize,
    /// Memory indexes of the system prompt, frozen for the session (until compaction): a memory written mid-session
    /// would otherwise change the system prompt and invalidate the whole prefix cache. New topics still come via recall.
    memory_frozen: Mutex<Option<String>>,
    last_context_tokens: usize,
    compact_failures: u32,
    /// prefix-cache baseline of the previous model call (cache diagnostics, core.log)
    cache_base: Option<CacheState>,
    pub notes: Arc<SessionNotes>,
    /// Project memory topics already surfaced by recall in the live context, and their bytes (reset on compaction).
    recalled_files: HashSet<String>,
    recalled_bytes: usize,
    recall_rx: Mutex<Option<Receiver<Vec<recall::Picked>>>>,
    memory_cursor: usize,
    /// (running, pending job) of the background after-turn worker
    /// (worker running, pending job, messages whose extraction failed once: retried with the next turn)
    after_turn_slot: Arc<Mutex<(bool, Option<AfterTurnJob>, Vec<ChatMessage>)>>,
    /// MCP tools loaded by tool_search (offered after the others, in load order)
    loaded_mcp: Mutex<Vec<String>>,
    /// Recent chats of this project, computed once per session (stable context → prefix cache kept).
    recent_chats: Mutex<Option<Option<String>>>,
}

struct AfterTurnJob {
    update_notes: bool, extract: bool, memory_on: bool, est: usize, snapshot: Vec<ChatMessage>, new_msgs: Vec<ChatMessage>,
    /// carries messages of an earlier failed extraction (a second failure drops them)
    retried: bool,
    project: Option<PathBuf>, sid: String, kernel: Option<KernelClient>, emit: Emit,
}

pub(crate) enum Gate { Allowed, Denied(String, Option<Value>) }

impl Agent {
    pub fn id(&self) -> &str { &self.shared.id }

    fn append(&mut self, m: ChatMessage) { self.shared.record_message(&m); self.context.push(m); }

    pub fn system_prompt(&self, mode: Mode) -> String {
        let p = &self.shared.paths;
        let s = &self.shared.settings;
        let mut parts = vec![prompt::prompt(p, "base")];
        parts.push(match s.response_language.as_str() {
            "en" => "Respond in English.".into(),
            "zh-Hans" => "使用简体中文回复。".into(),
            _ => "使用用户所用的语言回复 / Reply in the user's language.".to_string(),
        });
        parts.push(format!("小表阈值 / small-table threshold: {} 行。", s.small_row_threshold));
        if cfg!(windows) {
            parts.push("运行环境：Windows。bash 工具实际执行的是 PowerShell（用 Get-ChildItem、Select-String 等 PowerShell 命令，路径分隔符为 \\）；数据分析仍优先用 python / sql_query。".into());
        }
        let budget = 1500.max(self.model.caps().context_window * 2 / 100 * 3);
        if let Some(c) = prompt::skills_catalog(&prompt::skills_for(p, &self.shared.settings), budget) { parts.push(c); }
        if let Some(c) = crate::subagent::catalog(p, self.shared.project_root.as_deref()) { parts.push(c); }
        if let Some(i) = prompt::instruction_block(&p.app_support, self.shared.project_root.as_deref()) { parts.push(i); }
        if s.memory_enabled {
            let mut frozen = self.memory_frozen.lock().unwrap();
            let m = frozen.get_or_insert_with(|| {
                let mut v = vec![];
                if let Some(u) = prompt::user_memory_block(p) { v.push(u); }
                if let Some(r) = &self.shared.project_root { v.push(prompt::project_memory_block(p, r)); }
                v.join("\n\n")
            });
            if !m.is_empty() { parts.push(m.clone()); }
        }
        if mode == Mode::Plan { parts.push(prompt::prompt(p, "plan_mode")); }
        // Computer Use rules (confirmations, hand-overs, refusals) only when the tool is offered
        if cfg!(target_os = "macos") && s.computer_use_enabled && mode != Mode::Plan {
            parts.push(prompt::prompt(p, if self.local_model() { "computer_use_en" } else { "computer_use" }));
        }
        parts.join("\n\n")
    }

    /// Tools offered to the model this round (built-in, then MCP). Local models get the English descriptions.
    fn tool_specs(&self, mode: Mode) -> Vec<crate::types::ToolSpec> {
        let en = self.local_model();
        let mut specs: Vec<_> = self.registry.tools.iter()
            .filter(|t| t.name() != "computer" || self.shared.settings.computer_use_enabled) // off by default: not offered
            .filter(|t| mode != Mode::Plan || t.contract.plan_mode || t.name() == "exit_plan_mode").map(|t| t.spec_for(en)).collect();
        // a model without image input gets nothing from screenshots: don't offer the browser's (each one wastes a round)
        if !self.model.caps().supports_vision {
            for s in specs.iter_mut().filter(|s| s.name == "browser") { without_screenshot(s); }
        }
        // MCP tools after the built-in ones, sorted by name: the same tool list every round (servers connect in any
        // order), so the request prefix stays identical and the gateway's prefix cache keeps hitting
        if mode != Mode::Plan {
            let mut mcp: Vec<_> = crate::mcp::tools().iter().map(|t| t.spec()).collect();
            mcp.sort_by(|a, b| a.name.cmp(&b.name));
            mcp.dedup_by(|a, b| a.name == b.name);
            // many / large MCP tools: offer only tool_search; tools it loads are appended at the end (prefix unchanged)
            if defer_mcp(mcp.iter().map(spec_tokens).sum(), self.model.caps().context_window) {
                specs.push(tool_search_spec(&mcp));
                for n in self.loaded_mcp.lock().unwrap().iter() {
                    if let Some(s) = mcp.iter().find(|s| &s.name == n) { specs.push(s.clone()); }
                }
            } else {
                specs.extend(mcp);
            }
        }
        specs
    }

    /// tool_search: find MCP tools by keywords (or `select:a,b`), return their definitions and offer them from the
    /// next model call on.
    fn tool_search(&self, a: &Value) -> String {
        let mut all: Vec<_> = crate::mcp::tools().iter().map(|t| t.spec()).collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all.dedup_by(|a, b| a.name == b.name);
        let q = a["query"].as_str().unwrap_or("").trim().to_string();
        let limit = a["max_results"].as_u64().unwrap_or(5).clamp(1, 10) as usize;
        let idx = search_mcp(&q, &all.iter().map(|s| (s.name.as_str(), s.description.as_str())).collect::<Vec<_>>(), limit);
        if idx.is_empty() {
            return format!("没有匹配的 MCP 工具 / no matching MCP tool for {q:?}. Available: {}", all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", "));
        }
        let mut loaded = self.loaded_mcp.lock().unwrap();
        let mut out = vec![];
        for i in idx {
            let s = &all[i];
            if !loaded.contains(&s.name) { loaded.push(s.name.clone()); }
            out.push(format!("## {}\n{}\nparameters: {}", s.name, s.description, s.parameters));
        }
        format!("Loaded {} tool(s); call them directly from now on.\n\n{}", out.len(), out.join("\n\n"))
    }

    /// `/context`: estimated token use by part (system prompt pieces, tool definitions, conversation), plus the window.
    pub fn context_breakdown(&self) -> Value {
        let mode = self.shared.perms.mode();
        let (p, st) = (&self.shared.paths, &self.shared.settings);
        let window = self.model.caps().context_window;
        let tok = |s: Option<String>| s.map(|s| estimate_tokens(&s)).unwrap_or(0);
        let system = estimate_tokens(&self.system_prompt(mode));
        let skills = tok(prompt::skills_catalog(&prompt::skills_for(p, st), 1500.max(window * 2 / 100 * 3)));
        let instr = tok(prompt::instruction_block(&p.app_support, self.shared.project_root.as_deref()));
        let memory = if st.memory_enabled { tok(self.shared.project_root.as_ref().map(|r| prompt::project_memory_block(p, r))) + tok(prompt::user_memory_block(p)) } else { 0 };
        let mcp_names: HashSet<String> = crate::mcp::tools().iter().map(|t| t.name().to_string()).collect();
        let (mut builtin, mut mcp, mut n_tools) = (0usize, 0usize, 0usize);
        for t in self.tool_specs(mode) {
            let n = spec_tokens(&t);
            if mcp_names.contains(&t.name) { mcp += n } else { builtin += n }
            n_tools += 1;
        }
        let (mut user, mut assistant, mut tool_results, mut injected, mut summary, mut images, mut n_msgs) = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
        for m in &self.context {
            let t = estimate_tokens(&m.content) + m.tool_calls.iter().flatten().map(|c| estimate_tokens(&c.arguments)).sum::<usize>();
            images += m.images.as_ref().map(|i| i.len() * 1000).unwrap_or(0);
            n_msgs += 1;
            match m.role {
                Role::Tool => tool_results += t,
                Role::Assistant => assistant += t,
                _ if m.is_meta && m.content.starts_with(compact::SUMMARY_PREFIX) => summary += t,
                _ if m.is_meta => injected += t,
                _ => user += t,
            }
        }
        let other_sys = system.saturating_sub(skills + instr + memory);
        let parts = json!([
            {"key": "system", "tokens": other_sys}, {"key": "skills", "tokens": skills}, {"key": "instructions", "tokens": instr},
            {"key": "memory", "tokens": memory}, {"key": "tools", "tokens": builtin, "count": n_tools}, {"key": "mcp", "tokens": mcp},
            {"key": "injected", "tokens": injected}, {"key": "summary", "tokens": summary}, {"key": "user", "tokens": user},
            {"key": "assistant", "tokens": assistant}, {"key": "tool_results", "tokens": tool_results}, {"key": "images", "tokens": images},
        ]);
        let total = system + builtin + mcp + user + assistant + tool_results + injected + summary + images;
        json!({"window": window, "estimated": total, "last_actual": self.last_context_tokens, "messages": n_msgs,
               "compact_threshold": st.compact_threshold, "model": self.model.model, "parts": parts})
    }

    fn project_block(&self) -> Option<String> {
        let root = self.shared.project_root.as_ref()?;
        let name = root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let mut s = format!("## 项目 / Project: {name}\n路径: {}\n", root.display());
        s += "规则：项目文件夹中的原始文件只读（data_import / read_file 可直接用相对路径，如 data/sales.xlsx）；新生成的文件写到 outputs/；同一项目的会话共享 DuckDB 数据库。找文件用 glob，搜文件内容（口径说明、SQL、文档中的关键词）用 grep。\n";
        let files = prompt::data_files(root, 40);
        if !files.is_empty() { s += &format!("数据文件: {}\n", files.join(", ")); }
        if !root.join("DATAPILOT.md").exists() { s += "（项目还没有 DATAPILOT.md，可建议用户输入 /init 生成；DATAPILOT 指令和项目记忆索引在系统提示中）"; }
        Some(s)
    }

    fn kernel_status(&self) -> Option<String> {
        if !self.shared.workspace.join("data.duckdb").exists() { return None; }
        let k = &self.shared.kernel;
        let r = k.call("tables", json!({}), 30).ok()?;
        let tables: Vec<String> = r.result["tables"].as_array().into_iter().flatten()
            .filter_map(|t| t["table"].as_str().map(|n| format!("{n}({} 行)", t["rows"].as_i64().unwrap_or(0)))).collect();
        let vars: Vec<String> = k.call("vars", json!({}), 15).ok().and_then(|v| v.result["vars"].as_array().cloned()).unwrap_or_default().iter()
            .filter_map(|v| v["name"].as_str().map(|n| format!("{n}: {}", v["type"].as_str().unwrap_or("")))).collect();
        if tables.is_empty() && vars.is_empty() { return None; }
        let mut s = format!("## 工作区状态 / Workspace state\nDuckDB 表: {}", if tables.is_empty() { "无".into() } else { tables.join(", ") });
        if !vars.is_empty() { s += &format!("\nPython 变量: {}", vars.iter().take(20).cloned().collect::<Vec<_>>().join(", ")); }
        Some(s)
    }

    /// Project rules limited to tables (`tables:` front matter) that match a table of this session's workspace.
    fn table_rules(&self) -> Option<String> {
        let root = self.shared.project_root.as_ref()?;
        if !prompt::has_conditional_rules(root) || !self.shared.workspace.join("data.duckdb").exists() { return None; }
        let r = self.shared.kernel.call("tables", json!({}), 30).ok()?;
        let tables: Vec<String> = r.result["tables"].as_array().into_iter().flatten().filter_map(|t| t["table"].as_str().map(String::from)).collect();
        prompt::conditional_rules(root, &tables)
    }

    /// Verified question → SQL pairs on this session's datasets (own, or the same report seen before), most similar first.
    fn examples_block(&self, question: &str) -> Option<String> {
        if !self.shared.settings.memory_enabled { return None; }
        let ex = self.shared.index.search_qsql(question, &self.shared.all_datasets(), &self.shared.id, 3);
        if ex.is_empty() { return None; }
        let body = ex.iter().map(|e| format!("问：{}\n```sql\n{}\n```", e.question, e.sql)).collect::<Vec<_>>().join("\n");
        Some(format!("## 已验证的查询示例 / Verified examples（同一数据集上以前答对的问题；口径可参考，表名列名以当前 schema 为准）\n{body}"))
    }

    /// User-layer preferences repeated next to the question every turn (weak models follow the system prompt's index
    /// only loosely): one line per topic description, newest first, ≤ 1200 chars.
    fn preferences_block(&self) -> Option<String> {
        if !self.shared.settings.memory_enabled { return None; }
        let ts = crate::memory::topics(&crate::memory::user_dir(&self.shared.paths.app_support), 20);
        let lines: Vec<String> = ts.iter().filter(|t| matches!(t.kind.as_str(), "user" | "feedback"))
            .map(|t| format!("- {}{}", text::prefix(&t.description.replace('\n', " "), 200),
                             if t.body.contains("**状态：** pending") { "（推断，未确认）" } else { "" })).collect();
        if lines.is_empty() { return None; }
        Some(text::prefix(&format!("## 用户偏好 / User preferences（跨项目，本次回答必须遵守；与用户本次要求冲突时以本次为准；表格、明细里的数值也要遵守）\n{}", lines.join("\n")), 1200))
    }

    /// Last turn's question → SQL pairs become verified unless this message corrects them.
    fn settle_pending_qsql(&self, user_text: &str) {
        let ids: Vec<i64> = std::mem::take(&mut *self.shared.pending_qsql.lock().unwrap());
        if ids.is_empty() { return; }
        const CUES: &[&str] = &["不对", "错了", "不是这样", "算错", "有误", "不正确", "应该是", "重新算", "wrong", "incorrect"];
        let low = user_text.to_lowercase();
        if CUES.iter().any(|c| low.contains(c)) { for id in ids { self.shared.index.delete_qsql(id); } }
        else { self.shared.index.verify_qsql(&ids, true); }
    }

    /// This turn's context blocks (key, text) in a fixed order.
    fn turn_blocks(&self, question: &str) -> Vec<(String, String)> {
        let total = 1500.max(self.model.caps().context_window / 10);
        let mut blocks: Vec<(String, String)> = vec![];
        let mut used = 0;
        let mut add = |k: &str, s: Option<String>, cap: usize| {
            let Some(s) = s.filter(|s| !s.is_empty()) else { return };
            let t = estimate_tokens(&s);
            if used + t.min(cap) > total { return; }
            blocks.push((k.to_string(), if t > cap { truncate_middle(&s, cap * 2) } else { s }));
            used += t.min(cap);
        };
        add("today", Some(format!("当前日期 / Today: {}", text::today_line())), 50);
        let mut ks = self.kernel_status();
        if let Some(pb) = self.project_block() { ks = Some(pb + &ks.map(|k| format!("\n\n{k}")).unwrap_or_default()); }
        add("workspace", ks, 600);
        if self.shared.project_root.is_some() && self.shared.settings.memory_enabled {
            let t = self.recent_chats.lock().unwrap().get_or_insert_with(|| crate::worklog::timeline(&self.shared.index,
                &crate::index::Scope::of(self.shared.project_root.as_deref()), &self.shared.id)).clone();
            add("recent chats", t, 600);
        }
        add("table rules", self.table_rules(), 1500);
        add("examples", self.examples_block(question), 800);
        add("user preferences", self.preferences_block(), 400);
        if !self.notes.is_effectively_empty() {
            add("session notes", self.notes.text().map(|n| format!("## 会话笔记 / Session notes\n{n}")), 3000.min(total / 3));
        }
        blocks
    }

    /// Context for this turn, append-only: the first time (and after compaction, rewind, restart or too many updates)
    /// the full block set replaces earlier context messages; otherwise only what changed is appended, so every
    /// earlier message stays byte-identical and the server's prefix cache survives (vLLM, llama.cpp, Ollama, hybrid models…).
    fn inject_context(&mut self, user_text: &str, turn: &str, emit: &Emit) {
        let cur = self.turn_blocks(user_text);
        let update = if self.ctx_blocks.is_empty() { None } else { context_update(&self.ctx_blocks, &cur) };
        let msg = match update {
            Some(u) if self.ctx_appended + estimate_tokens(&u) <= CONTEXT_UPDATES_MAX => { self.ctx_appended += estimate_tokens(&u); u }
            None if !self.ctx_blocks.is_empty() => { self.ctx_blocks = cur; return; }
            _ => {
                let Some(full) = context_full(&cur) else { return };
                self.context.retain(|m| !(m.is_meta && m.role == Role::User && m.content.starts_with("<context>")));
                self.ctx_appended = 0;
                full
            }
        };
        self.ctx_blocks = cur;
        self.append(ChatMessage::meta(msg.clone(), turn));
        emit(events::context_injected(&msg));
    }

    /// First message → fallback title now, fast-model title in the background.
    fn auto_title(&self, first: &str, emit: &Emit) {
        let (idx, id, ui) = (self.shared.index.clone(), self.shared.id.clone(), self.shared.ui.clone());
        if idx.title(&id).map(|t| t != "新会话").unwrap_or(false) { return; }
        let quick = text::prefix(first.trim(), 24);
        idx.set_title(&id, &quick);
        if let Some(u) = &ui { u.rename(&id, &quick); }
        emit(events::title_changed(&quick));
        let emit = emit.clone();
        // no fast model configured → the main model writes the title (same fallback as compaction / notes)
        let (fm, fc) = self.fast_pair();
        let (q, sys) = (text::prefix(first, 500), prompt::prompt(&self.shared.paths, "session_title"));
        std::thread::spawn(move || {
            let mut m = fm;
            let mut caps = m.caps();
            caps.thinking_enabled = false;
            caps.max_output_tokens = 40;
            m.capabilities = Some(caps);
            if let Ok(r) = fc.complete(&m, &[ChatMessage::system(sys), ChatMessage::user(q)]) {
                let t = r.content.trim().trim_matches(|c: char| "\"'《》“”#".contains(c)).trim().to_string();
                if !t.is_empty() && t.chars().count() <= 40 {
                    idx.set_title(&id, &t);
                    if let Some(u) = &ui { u.rename(&id, &t); }
                    emit(events::title_changed(&t));
                }
            }
        });
    }

    /// One user turn. Returns the finish reason (done | cancelled | max_turns | error).
    pub fn run_turn(&mut self, user_text: &str, skill: Option<&str>, emit: &Emit) -> String {
        let turn = text::short_id(10);
        self.shared.broker.cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        self.shared.computer_steps.store(0, std::sync::atomic::Ordering::SeqCst);
        *self.shared.model_caps.lock().unwrap() = Some(self.model.caps());
        emit(events::turn_started(&turn));
        let turn_t0 = std::time::Instant::now();
        let (mut llm_calls, mut tool_calls, mut slow) = (0usize, 0usize, 0usize);
        crate::log::info("turn_start", &self.shared.id, &[("turn", turn.clone()), ("model", self.model.model.clone()),
                                                           ("project", (self.shared.project_root.is_some() as u8).to_string())]);
        // non-project chats: workspace snapshot so `session/rewind` can restore files too (project data is shared)
        if self.shared.project_root.is_none() {
            if let Some(dir) = self.shared.transcript.parent() { crate::snapshots::take(dir, &self.shared.workspace, &turn); }
        }
        // `/dream` (consolidate project memory now) and `/dream undo` are handled without the model
        let cmd = user_text.trim();
        if cmd == "/dream" || cmd == "/dream undo" {
            let msg = self.dream_command(cmd == "/dream undo");
            emit(events::notice(&msg));
            emit(events::turn_finished(&turn, "done"));
            return "done".into();
        }
        // project: changed / added / deleted source files (modified → auto re-import; others → ask)
        let sync_note = self.sync_sources(&turn, emit);
        if self.shared.cancelled() { emit(events::turn_finished(&turn, "cancelled")); return "cancelled".into(); }
        self.settle_pending_qsql(user_text);
        if !self.context.iter().any(|m| m.role == Role::User && !m.is_meta) { self.auto_title(user_text, emit); }
        self.inject_context(user_text, &turn, emit);
        if let Some(name) = skill {
            if let Some(sk) = prompt::skills_for(&self.shared.paths, &self.shared.settings).into_iter().find(|s| s.name == name) {
                let msg = format!("<skill name=\"{}\" source=\"{}\">\nBase directory: {}\n\n{}\n</skill>\n用户通过 /{} 显式调用了这个 skill：本轮请严格按上面的说明执行（无需再调用 skill 工具加载）。若其中步骤依赖本环境没有的工具或命令，说明原因并用可用工具替代。",
                                  sk.name, sk.source, sk.dir.display(), sk.body, sk.name);
                self.append(ChatMessage::meta(msg, &turn));
                emit(events::notice(&format!("📘 已加载 skill「{}」（来源：{}，{} 字说明已放入上下文）", sk.name, sk.source, sk.body.chars().count())));
            }
        }
        if let Some(n) = sync_note { self.append(ChatMessage::meta(n, &turn)); }
        self.start_recall(user_text);
        *self.shared.user_text.lock().unwrap() = user_text.to_string();
        let mut um = ChatMessage::user(user_text);
        um.turn_id = Some(turn.clone());
        self.append(um);

        let max_turns = self.shared.settings.max_turns;
        let mut rounds = 0;
        let mut sigs: HashMap<String, usize> = HashMap::new();
        let mut had_tools = false;
        let mut cuts = 0;
        let mut continued = 0;   // automatic continuations after an answer cut by the output limit
        let reason = loop {
            if self.shared.cancelled() { break "cancelled"; }
            rounds += 1;
            if rounds > max_turns { emit(events::notice(&max_turns_notice(max_turns))); break "max_turns"; }
            let mode = self.shared.perms.mode();
            let specs = self.tool_specs(mode);
            let system = self.system_prompt(mode);
            let overhead = estimate_tokens(&system) + specs.iter().map(spec_tokens).sum::<usize>();
            if self.shared.compact_requested.swap(false, std::sync::atomic::Ordering::SeqCst) { self.compact(emit, true); } else { self.maybe_compact(emit, overhead); }
            self.consume_recall(&turn, emit);
            // old screenshots go in batches (more than 6 → keep 3): every pruning rewrites history and costs the prefix cache
            if self.context.iter().filter(|m| m.images.as_ref().map(|i| !i.is_empty()).unwrap_or(false)).count() > 6 { compact::prune_images(&mut self.context, 3); }
            let mut msgs = vec![ChatMessage::system(system)];
            msgs.extend(self.context.iter().cloned());
            let e2 = emit.clone();
            let first = std::rc::Rc::new(std::cell::Cell::new(None::<std::time::Instant>));
            let f2 = first.clone();
            let mut on = move |d: Delta| {
                if f2.get().is_none() { f2.set(Some(std::time::Instant::now())); }
                match d {
                    Delta::Content(s) => e2(events::assistant_delta(&s)),
                    Delta::Reasoning(s) => e2(events::reasoning_delta(&s)),
                    Delta::ToolCallStarted(i, n) => e2(events::tool_call_streaming(i, &n)),
                }
            };
            let llm_t0 = std::time::Instant::now();
            llm_calls += 1;
            let streamed = self.client.stream(&self.model, &msgs, &specs, &self.shared.broker.cancel, &mut on);
            slow += self.log_llm(&streamed, llm_t0, first.get());
            let mut result = match streamed {
                Ok(r) => r,
                Err(LlmError::Cancelled) => break "cancelled",
                Err(LlmError::ContextTooLong(b)) => {
                    self.learn_context_limit(&b, emit);
                    emit(events::notice("上下文过长，强制压缩后重试 / context too long, compacting"));
                    if self.compact(emit, true) { continue; }
                    emit(events::error("压缩失败")); break "error";
                }
                // the connection dropped mid-answer: retry this step (≤ 2). A long silence with native tool calls means
                // the server sends tool arguments only when complete (vLLM) and the gateway's idle timeout cut it:
                // hermes tool calls stream the arguments as text, so switch (and remember) before retrying.
                Err(LlmError::Cut { idle_secs, msg }) if cuts < 2 && !self.shared.cancelled() => {
                    cuts += 1;
                    let mut gone = ChatMessage::new(Role::Assistant, "");
                    gone.reasoning = Some(String::new());
                    emit(events::assistant_message(&gone));   // close the half-streamed bubble (UI drops an empty one)
                    let mut caps = self.model.caps();
                    if idle_secs >= 30 && caps.tool_call_mode != "hermes" && !specs.is_empty() {
                        caps.tool_call_mode = "hermes".into();
                        self.model.capabilities = Some(caps.clone());
                        self.persist_main_caps(&caps);
                        emit(events::notice(&format!("模型 {idle_secs} 秒没有输出，连接被网关断开（{msg}）。这个模型的原生工具调用要等参数全部生成完才返回，较长的参数会超过网关的空闲时限；已改用 Hermes 工具调用（参数随文字逐字返回）并记住，正在重试这一步 / switched to hermes tool calls, retrying", )));
                    } else {
                        emit(events::notice(&format!("输出过程中连接断开（{msg}），正在重试这一步 / stream interrupted, retrying")));
                    }
                    rounds -= 1;
                    continue;
                }
                Err(e) => {
                    if self.shared.cancelled() { break "cancelled"; }
                    emit(events::error(&e.to_string())); break "error";
                }
            };
            if result.tool_calls.is_empty() && result.content.contains("```") && self.text_tool_fallback() {
                let known: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
                if let Some((rest, call)) = crate::llm::fenced_tool_call(&result.content, &known) {
                    crate::log::info("text_tool_call", &self.shared.id, &[("name", call.name.clone())]);
                    result.content = rest;
                    result.tool_calls.push(call);
                }
            }
            if let Some(u) = &result.usage {
                if let Some(cached) = u.cached_tokens {
                    let cur = CacheState { cached, system: hash_of(&msgs[0].content), tools: hash_of(&specs.iter().map(|t| format!("{}\u{1}{}\u{1}{}", t.name, t.description, t.parameters)).collect::<Vec<_>>().join("\u{2}")), model: self.model.model.clone() };
                    if let Some(why) = cache_drop(self.cache_base.as_ref(), &cur) {
                        crate::log::log("WARN", "cache_drop", &self.shared.id, &[("why", why), ("cached", cached.to_string()), ("prompt", u.prompt_tokens.to_string())]);
                    }
                    self.cache_base = Some(cur);
                }
                self.last_context_tokens = u.prompt_tokens + u.completion_tokens;
                self.shared.record(json!({"type": "usage", "tokens": self.last_context_tokens}));
                emit(events::usage(u, self.last_context_tokens, self.model.caps().context_window));
            }
            let mut a = ChatMessage::new(Role::Assistant, result.content.clone());
            if !result.reasoning.is_empty() { a.reasoning = Some(result.reasoning.clone()); }
            if !result.tool_calls.is_empty() { a.tool_calls = Some(result.tool_calls.clone()); }
            a.turn_id = Some(turn.clone());
            self.append(a.clone());
            emit(events::assistant_message(&a));
            if result.tool_calls.is_empty() {
                if result.finish.as_deref() == Some("length") {
                    // cut by the output limit after some text: ask the model to go on where it stopped (≤ 3 times)
                    if should_continue(&result.content, continued) && !self.shared.cancelled() {
                        continued += 1;
                        emit(events::notice(&format!("回复达到长度上限，自动接着写（第 {continued} 次）/ output limit reached, continuing")));
                        self.append(ChatMessage::meta(CONTINUE_PROMPT, &turn));
                        continue;
                    }
                    emit(events::notice("回复因长度限制被截断 / output truncated (max tokens)"));
                }
                // the user typed something while the model was answering → continue the same turn with it
                if !self.shared.cancelled() && self.deliver_interjections(&turn, emit) { continue; }
                break "done";
            }
            had_tools = true;
            self.notes.add_tool_calls(result.tool_calls.len());
            // repeat hints go after the tool results: nothing may sit between tool_calls and their tool messages (HTTP 400)
            let mut hints = vec![];
            for c in &result.tool_calls {
                let n = sigs.entry(format!("{}{}", c.name, c.arguments)).or_insert(0);
                *n += 1;
                if *n >= 3 { hints.push(format!("[系统提示] 你已经用相同参数调用 {} 3 次。请换一种方法，或向用户说明困难。", c.name)); }
            }
            tool_calls += result.tool_calls.len();
            let outs = self.execute_tools(&result.tool_calls, &turn, emit);
            for m in outs { self.append(m); }
            for h in hints { self.append(ChatMessage::meta(h, &turn)); }
            if self.shared.cancelled() { break "cancelled"; }
            self.deliver_interjections(&turn, emit);
        };
        // compaction asked for during the last round: do it now rather than at the start of the next turn
        // (not after Stop: the UI must become idle at once; the request stays queued for the next turn)
        if !self.shared.cancelled() && self.shared.compact_requested.swap(false, std::sync::atomic::Ordering::SeqCst) { self.compact(emit, true); }
        emit(events::turn_finished(&turn, reason));
        let ms = turn_t0.elapsed().as_millis();
        if ms > crate::log::SLOW_TURN_MS { slow += 1; }
        let level = if reason == "error" || ms > crate::log::SLOW_TURN_MS { "WARN" } else { "INFO" };
        let mut f = vec![("turn", turn.clone()), ("reason", reason.to_string()), ("ms", ms.to_string()), ("rounds", rounds.to_string()),
                         ("llm", llm_calls.to_string()), ("tools", tool_calls.to_string())];
        if slow > 0 { f.push(("slow", slow.to_string())); }
        crate::log::log(level, "turn_end", &self.shared.id, &f);
        self.after_turn(had_tools, emit);
        reason.to_string()
    }

    /// Diagnostic log line for one model call; returns 1 when it counts as slow (TTFT over the threshold).
    fn log_llm(&self, r: &Result<crate::llm::Completion, LlmError>, t0: std::time::Instant, first: Option<std::time::Instant>) -> usize {
        let ms = t0.elapsed().as_millis();
        let ttft = first.map(|f| f.duration_since(t0).as_millis());
        let slow = ttft.map(|t| t > crate::log::SLOW_TTFT_MS).unwrap_or(ms > crate::log::SLOW_TTFT_MS);
        let mut f = vec![("model", self.model.model.clone()), ("ms", ms.to_string()),
                         ("ttft", ttft.map(|t| t.to_string()).unwrap_or_else(|| "-".into()))];
        let level = match r {
            Ok(c) => {
                if let Some(u) = &c.usage { f.push(("in", u.prompt_tokens.to_string())); f.push(("out", u.completion_tokens.to_string())); }
                f.push(("tool_calls", c.tool_calls.len().to_string()));
                if let Some(x) = &c.finish { f.push(("finish", x.clone())); }
                if slow { "WARN" } else { "INFO" }
            }
            Err(LlmError::Cancelled) => { f.push(("status", "cancelled".into())); "INFO" }
            Err(e) => {
                let kind = match e { LlmError::Http(c, _) => format!("http_{c}"), LlmError::ContextTooLong(_) => "context_too_long".into(),
                                     LlmError::Bad(_) => "bad_reply".into(), LlmError::Net(_) => "network".into(),
                                     LlmError::Cut { idle_secs, .. } => format!("cut_idle_{idle_secs}s"), LlmError::Cancelled => unreachable!() };
                f.push(("status", kind)); f.push(("err", crate::log::err_text(&e.to_string())));
                "WARN"
            }
        };
        if slow { f.push(("slow", "ttft".into())); }
        crate::log::log(level, "llm", &self.shared.id, &f);
        slow as usize
    }

    /// Diagnostic log line for one tool call (name, duration, ok/fail, redacted error text only on failure).
    fn log_tool(&self, name: &str, err: bool, ms: i64, text: &str) {
        let slow = ms as u128 > crate::log::SLOW_TOOL_MS;
        let mut f = vec![("name", name.to_string()), ("ms", ms.to_string()), ("ok", (!err as u8).to_string())];
        if err { f.push(("err", crate::log::err_text(text))); }
        if slow { f.push(("slow", "1".into())); }
        crate::log::log(if err || slow { "WARN" } else { "INFO" }, "tool", &self.shared.id, &f);
    }

    /// Consecutive concurrency-safe calls run in parallel (max 10 at once), others serially; results keep call order.
    pub fn execute_tools(&self, calls: &[ToolCall], turn: &str, emit: &Emit) -> Vec<ChatMessage> {
        let mut batches: Vec<(bool, Vec<&ToolCall>)> = vec![];
        for c in calls {
            let safe = self.registry.get(&c.name).map(|t| t.contract.concurrency_safe).unwrap_or(false);
            match batches.last_mut() { Some((true, b)) if safe => b.push(c), _ => batches.push((safe, vec![c])) }
        }
        let mut out = vec![];
        for (safe, b) in batches {
            if self.shared.cancelled() {
                out.extend(b.iter().map(|c| ChatMessage::tool("[cancelled by user]", &c.id, &c.name, turn)));
                continue;
            }
            if safe && b.len() > 1 {
                for chunk in b.chunks(10) {
                    let res: Vec<ChatMessage> = std::thread::scope(|s| {
                        let hs: Vec<_> = chunk.iter().map(|c| s.spawn(move || self.execute_one(c, turn, emit))).collect();
                        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| ChatMessage::tool("Error: tool panicked", "", "", turn))).collect()
                    });
                    out.extend(res);
                }
            } else {
                for c in b { out.push(self.execute_one(c, turn, emit)); }
            }
        }
        out
    }

    pub fn execute_one(&self, call: &ToolCall, turn: &str, emit: &Emit) -> ChatMessage {
        // computer: one window's accessibility tree must stay readable in one piece
        let max = if call.name == "computer" { self.shared.settings.tool_output_max_chars.max(16000) } else { self.shared.settings.tool_output_max_chars };
        let reply = |text: &str, err: bool, display: Option<Value>, ms: i64| -> ChatMessage {
            self.log_tool(&call.name, err, ms, text);
            let m = ChatMessage::tool(spill_long(text, max, &self.shared.workspace.join("tool-results"), &call.id), &call.id, &call.name, turn);
            if let Some(d) = &display { self.shared.record(json!({"type": "display", "callId": call.id, "payload": d})); }
            emit(events::tool_finished(&call.id, &m, display.as_ref(), err, ms));
            m
        };
        if call.name == TOOL_SEARCH {
            let a = call.parsed().unwrap_or(json!({}));
            emit(events::tool_started(&call.id, &call.name, &format!("查找 MCP 工具：{}", a["query"].as_str().unwrap_or(""))));
            let t0 = std::time::Instant::now();
            let text = self.tool_search(&a);
            return reply(&text, false, None, t0.elapsed().as_millis() as i64);
        }
        let mcp_tool = crate::mcp::tool(&call.name);
        let Some(tool) = self.registry.get(&call.name).or(mcp_tool.as_deref()) else {
            emit(events::tool_started(&call.id, &call.name, &call.name));
            return reply(&format!("Error: unknown tool '{}'. Available: {}", call.name, self.registry.names().join(", ")), true, None, 0);
        };
        let Some(mut args) = call.parsed() else {
            emit(events::tool_started(&call.id, &call.name, &call.name));
            return reply(&format!("Error: arguments are not valid JSON: {}. Retry with a valid JSON object.", text::prefix(&call.arguments, 300)), true, None, 0);
        };
        crate::tools::coerce(&mut args, &tool.contract.parameters);
        let summary = tool.summary(&args);
        emit(events::tool_started(&call.id, &call.name, &summary));
        if let Some(e) = validate(&args, &tool.contract.parameters) {
            return reply(&format!("Error: {e}. Schema: {}", tool.contract.parameters), true, None, 0);
        }
        if let Gate::Denied(msg, display) = self.authorize(tool, &args, &call.id, &summary, emit, None) {
            let err = display.is_none();
            return reply(&msg, err, display, 0);
        }
        let t0 = std::time::Instant::now();
        let r: Result<ToolResult, String> = if tool.name() == "agent" {
            self.run_subagent(&args, &call.id, turn, emit)
        } else {
            let ctx = ToolCtx { shared: &self.shared, turn_id: turn.to_string(), call_id: call.id.clone(), emit: emit.clone(),
                                kernel_override: None, agent_memory_dir: None };
            tool.run(&args, &ctx)
        };
        let ms = t0.elapsed().as_millis() as i64;
        match r {
            Ok(r) => {
                if let Some((k, t, d)) = crate::worklog::entry(&call.name, &args, &r) {
                    let root = self.shared.project_root.as_ref().map(|p| p.to_string_lossy().to_string());
                    self.shared.index.worklog_add(&self.shared.id, root.as_deref(), k, &crate::memory::redact(&t), &crate::memory::redact(&d));
                }
                let vision = self.model.caps().supports_vision;
                let text = if r.images.is_some() && !vision {
                    let hint = if call.name == "office" { "页面图片未附上，请根据每页文字和页数检查" } else { "截图未附上；请改用 snapshot" };
                    format!("{}\n（当前模型不支持图片输入，{hint}。）", r.content)
                } else { r.content.clone() };
                let mut m = reply(&text, r.is_error, r.display, ms);
                if vision { m.images = r.images; }
                m
            }
            Err(e) => reply(&format!("Error: {e}"), true, None, ms),
        }
    }

    /// local-only → network switch card → mode/rules decision → approval card. `origin` labels sub-agent cards.
    pub(crate) fn authorize(&self, tool: &crate::tools::Tool, args: &Value, call_id: &str, summary: &str, emit: &Emit, origin: Option<&str>) -> Gate {
        let s = &self.shared;
        let labelled = origin.map(|o| format!("[{o}] {summary}"));
        let summary = labelled.as_deref().unwrap_or(summary);
        let risk = tool.risk_for(args);
        let view = ToolView { name: tool.name(), risk, plan_mode: tool.contract.plan_mode, summary };
        let mut decision = s.perms.decide(&view, args);
        let denied = matches!(decision, Decision::Deny(_));
        if !denied && tool.needs_network(args) && s.settings.local_only {
            return Gate::Denied("本地模式下禁止联网 / Local-only mode: network tools are disabled. 请告诉用户：如需联网，先关闭本地模式。".into(), None);
        }
        if !denied && tool.needs_network(args) && !s.network() {
            let host = permissions::host(args).unwrap_or_default();
            emit(events::approval_required(call_id, tool.name(), summary, "network", args, "network", &host));
            let (choice, _) = s.broker.wait_approval(call_id);
            if choice == Choice::Deny {
                return Gate::Denied(format!("联网已关闭，用户拒绝开启 / Network is off and the user declined to enable it. 请告诉用户：需要打开输入框下方的「联网」开关才能访问 {}。不要声称网络故障。",
                                            if host.is_empty() { "网络".to_string() } else { host }), None);
            }
            s.set_network(true);
            emit(events::network_changed(true));
            if risk == Risk::Network && decision == Decision::Ask { decision = Decision::Allow; }
        }
        match decision {
            Decision::Deny(why) => {
                if why.starts_with(permissions::PLAN_BLOCKED_PREFIX) { return Gate::Denied(why.clone(), Some(json!({"kind": "blocked", "reason": why}))); }
                Gate::Denied(format!("Permission denied: {why}"), None)
            }
            Decision::Ask => {
                emit(events::approval_required(call_id, tool.name(), summary, risk.as_str(), args, "tool", &permissions::suggest(args).unwrap_or_default()));
                let (choice, fb) = s.broker.wait_approval(call_id);
                if choice == Choice::Deny {
                    if let Some(fb) = fb.filter(|f| !f.is_empty()) {
                        return Gate::Denied(format!("用户拒绝了此操作，并给出指示 / The user denied this action and said: {fb}\n请按用户的指示调整做法。"), None);
                    }
                    return Gate::Denied("用户拒绝了此操作 / The user denied this action. Do not retry it; ask the user or choose another approach.".into(), None);
                }
                if let Some(r) = s.perms.record(choice, tool.name(), args) {
                    if let Err(e) = permissions::persist_rule(&s.paths.app_support.join("config.json"), &r) { eprintln!("persist rule: {e}"); }
                }
                Gate::Allowed
            }
            Decision::Allow => Gate::Allowed,
        }
    }

    // ---------- compaction ----------
    pub fn last_context_tokens(&self) -> usize { self.last_context_tokens }
    pub fn estimate_context(&self) -> usize { compact::estimate_context(&self.context) }

    /// `overhead`: system prompt + tool definitions of this request. The model's last reported size wins when larger
    /// (also restored from the transcript after a restart).
    fn maybe_compact(&mut self, emit: &Emit, overhead: usize) {
        let window = self.model.caps().context_window;
        let req = |a: &Self| a.estimate_context().saturating_sub(2000) + overhead.max(2000);
        let before = req(self);
        let mut est = before.max(self.last_context_tokens);
        if (est as f64) <= window as f64 * 0.6 { return; }
        // clearing old tool output: subtract what was freed from the model's real count too (not just the estimate)
        if compact::microcompact(&mut self.context, 6, 1500) > 0 {
            let after = req(self);
            est = after.max(self.last_context_tokens.saturating_sub(before.saturating_sub(after)));
            self.last_context_tokens = 0;
        }
        if est <= self.compact_limit() { return; }
        self.compact(emit, false);
    }

    /// Auto-compaction point in tokens: window × threshold, capped by `compactTokenLimit` when set (smaller wins).
    pub fn compact_limit(&self) -> usize {
        let st = &self.shared.settings;
        let caps = self.model.caps();
        let auto = auto_compact_point(caps.context_window, caps.max_output_tokens, st.compact_threshold);
        if st.compact_token_limit > 0 { auto.min(st.compact_token_limit) } else { auto }
    }

    /// The server said the context is too long and named its limit: shrink this session's window and remember it
    /// in config.json (roles.main) so later sessions start with the real value.
    fn learn_context_limit(&mut self, body: &str, emit: &Emit) {
        let Some(n) = crate::llm::context_limit_from_error(body) else { return };
        let mut caps = self.model.caps();
        if n >= caps.context_window { return; }
        caps.context_window = n;
        caps.context_source = "learned".into();
        caps.max_output_tokens = caps.max_output_tokens.min(n / 4);
        self.model.capabilities = Some(caps.clone());
        self.persist_main_caps(&caps);
        emit(events::notice(&format!("模型服务报告上下文上限为 {n} tokens，已按此调整并记住 / context window learned: {n}")));
    }

    /// Learned capabilities → config.json roles.main, when this session runs the main model (later sessions start with them).
    fn persist_main_caps(&self, caps: &crate::types::Capabilities) {
        let cfg = self.shared.paths.app_support.join("config.json");
        let raw = crate::server::ui_rpc::read_raw(&cfg);
        let main = &raw["roles"]["main"];
        if main["model"].as_str() == Some(self.model.model.as_str()) && main["providerId"].as_str() == Some(self.model.provider_id.as_str()) {
            let _ = crate::server::ui_rpc::patch_config(&cfg, &json!({"roles": {"main": {"capabilities": serde_json::to_value(caps).unwrap()}}}));
        }
    }

    pub fn compact(&mut self, emit: &Emit, force: bool) -> bool {
        if self.compact_failures >= 3 && !force { return false; }
        let before = self.estimate_context();
        let window = self.model.caps().context_window;
        let (mut head, mut tail) = compact::split(&self.context, window);
        // manual compaction with a large window (1M: the recent tail alone keeps 40k tokens) would find nothing to
        // fold; the user asked for it, so keep a short tail instead (as for a 32k model)
        if head.is_empty() && force && window > 32_768 { (head, tail) = compact::split(&self.context, 32_768); }
        if head.is_empty() {
            if force {
                emit(events::notice(&format!("对话还很短（约 {} tokens，上限 {} 的 {}%），没有需要压缩的内容 / Nothing to compact yet",
                    before, window, before * 100 / window.max(1))));
            }
            return false;
        }
        // only the previous summary is left to fold: compacting again would just re-summarise the summary
        if head.len() == 1 && head[0].is_meta && head[0].content.starts_with(compact::SUMMARY_PREFIX) {
            if force { emit(events::notice("上下文刚压缩过，暂时没有可再压缩的内容 / Nothing new to compact")); }
            return false;
        }
        let (fm, fc) = self.fast_pair();
        // a background notes update may be running: wait for it (≤ 15 s; one older than 60 s counts as stuck)
        self.notes.wait_if_updating(std::time::Duration::from_secs(15), std::time::Duration::from_secs(60));
        // refresh notes first so definitions survive; fresh notes replace the summary call when they fit
        let notes_updated = self.notes.update(&self.shared.paths, &self.context, &fc, &fm, before);
        let mut via_notes = None;
        if notes_updated && !self.notes.is_effectively_empty() {
            if let Some(n) = self.notes.text().map(|t| notes::capped_sections(&t, notes::SECTION_CAP_CHARS)) {
                let summary = format!("{}{n}", notes::NOTES_SUMMARY_PREFIX);
                let est = 2000 + estimate_tokens(&compact::summary_message(&summary).content) + tail.iter().map(|m| estimate_tokens(&m.content)).sum::<usize>();
                if est < self.compact_limit() { via_notes = Some(summary); }
            }
        }
        let used_notes = via_notes.is_some();
        let (sm, sc) = if self.shared.settings.compact_model == "main" { (self.model.clone(), self.client.clone()) } else { (fm, fc) };
        let notes_fallback = || self.notes.text().filter(|_| !self.notes.is_effectively_empty())
            .map(|t| format!("{}{}", notes::NOTES_SUMMARY_PREFIX, notes::capped_sections(&t, notes::SECTION_CAP_CHARS)));
        let r = match via_notes {
            Some(s) => Ok(s),
            None => match compact::summarize(&self.shared.paths, &head, self.notes.text().as_deref(), &sc, &sm) {
                // the summary call failed (gateway timeout, overload…): the session notes still carry goals and definitions
                Err(e) => match notes_fallback() {
                    Some(s) => { emit(events::notice(&format!("总结模型调用失败（{e}），改用会话笔记完成压缩 / summary failed, compacted from session notes"))); Ok(s) }
                    None => Err(e),
                },
                ok => ok,
            },
        };
        // an empty summary falls through as an error above (notes fallback applies there too)
        match r {
            Ok(summary) if !summary.is_empty() => {
                // Codex-style: the user's own words survive verbatim (newest first within the budget), then the recent tail
                let retained = compact::retained_user_messages(&head, compact::retain_budget(self.model.caps().context_window));
                let kept: Vec<String> = retained.iter().chain(tail.iter()).map(|m| m.id.clone()).collect();
                self.context = std::iter::once(compact::summary_message(&summary)).chain(retained).chain(tail).collect();
                self.shared.record(json!({"type": "compacted", "summary": summary, "keptMessageIds": kept}));
                self.ctx_blocks.clear(); self.last_context_tokens = 0; self.compact_failures = 0; self.cache_base = None;
                *self.memory_frozen.lock().unwrap() = None;
                self.recalled_files.clear(); self.recalled_bytes = 0;
                self.memory_cursor = self.memory_cursor.min(self.context.len());
                if used_notes { emit(events::notice("已用会话笔记完成压缩（未额外调用总结模型）/ compacted from session notes")); }
                emit(events::compacted(&summary, before, self.estimate_context()));
                true
            }
            r => {
                self.compact_failures += 1;
                let why = match r { Err(e) => e, _ => "empty summary".into() };
                emit(events::notice(&format!("压缩失败（{}/3）：{why}", self.compact_failures)));
                false
            }
        }
    }

    fn fast_pair(&self) -> (ModelRef, Arc<Client>) {
        match (&self.fast, &self.fast_client) { (Some(m), Some(c)) => (m.clone(), c.clone()), _ => (self.model.clone(), self.client.clone()) }
    }

    /// Queued interjections → user messages + one meta hint. True when something was delivered.
    fn deliver_interjections(&mut self, turn: &str, emit: &Emit) -> bool {
        let batch: Vec<(String, String)> = std::mem::take(&mut *self.shared.interjections.lock().unwrap());
        if batch.is_empty() { return false; }
        for (id, t) in &batch {
            let mut m = ChatMessage::user(t.as_str());
            m.turn_id = Some(turn.to_string());
            self.append(m);
            emit(events::interjection_delivered(id, t));
        }
        self.append(ChatMessage::meta("[系统提示] 上面是用户在你执行任务过程中补充的消息。请据此调整接下来的做法（必要时修改计划或回答）；已完成的工具结果仍然有效，不要重复执行。/ The user added the message(s) above while you were working — adapt accordingly.", turn));
        true
    }

    /// Drop this turn and everything after it (context + transcript `rewind` record); non-project chats also restore
    /// the workspace snapshot taken before the turn (the kernel is stopped first).
    pub fn rewind(&mut self, turn_id: &str) -> Result<bool, String> {
        let mut restored = false;
        if self.shared.project_root.is_none() {
            if let Some(dir) = self.shared.transcript.parent().map(Path::to_path_buf) {
                if crate::snapshots::exists(&dir, turn_id) {
                    self.shared.kernel.process.shutdown();
                    crate::snapshots::restore(&dir, &self.shared.workspace, turn_id)?;
                    restored = true;
                }
            }
        }
        let Some(i) = self.context.iter().position(|m| m.turn_id.as_deref() == Some(turn_id)) else { return Err("turn not found in the live context".into()) };
        self.context.truncate(i);
        self.shared.record(json!({"type": "rewind", "payload": {"turnId": turn_id}}));
        self.ctx_blocks.clear(); self.last_context_tokens = 0;
        self.memory_cursor = self.memory_cursor.min(self.context.len());
        self.recalled_files.clear(); self.recalled_bytes = 0;
        Ok(restored)
    }

    /// `/btw`: side question answered from the recent conversation, no tools, not added to the context.
    pub fn btw(&self, question: &str) -> Result<String, String> {
        let msgs = btw_messages(&self.context, question, self.model.caps().context_window);
        let r = self.client.complete(&self.model, &msgs).map_err(|e| e.to_string())?;
        let t = r.content.trim().to_string();
        Ok(if t.is_empty() { "（模型没有返回内容 / empty answer）".into() } else { t })
    }

    /// Text tool-call fallback for this model: capabilities `textToolFallback` on / off, or auto = local models only
    /// (same rule as local-only mode: local mark, name, or a localhost / private address).
    fn text_tool_fallback(&self) -> bool {
        match self.model.caps().text_tool_fallback.as_str() {
            "on" => true,
            "off" => false,
            _ => self.local_model(),
        }
    }

    /// The session's main model is local (same rule as local-only mode: local mark, name, localhost / private address).
    fn local_model(&self) -> bool { self.is_local(&self.model, &self.client.provider.base_url) }
    pub(crate) fn is_local(&self, m: &ModelRef, base_url: &str) -> bool {
        let raw = crate::server::ui_rpc::read_raw(&self.shared.paths.app_support.join("config.json"));
        crate::server::ui_rpc::is_local_model(&m.provider_id, &m.model, base_url, &raw["settings"]["localMarks"])
    }

    pub fn set_model(&mut self, m: ModelRef, client: Client) {
        self.model = m;
        self.client = Arc::new(client);
    }

    /// 👍 / 👎 on an SQL answer: save the question → SQL pair as verified (or drop it).
    pub fn qsql_feedback(&self, question: &str, sql: &str, up: bool) -> bool {
        let Some(fp) = self.shared.datasets.lock().unwrap().last().cloned() else { return false };
        let Some(id) = self.shared.index.save_qsql(&fp, question, sql, &self.shared.id) else { return false };
        if up { self.shared.index.verify_qsql(&[id], true); } else { self.shared.index.delete_qsql(id); }
        true
    }

    // ---------- project source sync (port of Swift AgentSession+SourceSync) ----------
    /// Runs at the start of a turn in a project. Returns a note for the model (None when nothing changed / cancelled).
    fn sync_sources(&mut self, turn: &str, emit: &Emit) -> Option<String> {
        use crate::source_sync as ss;
        let root = self.shared.project_root.clone()?;
        let _gate = ss::begin(&root)?;
        let data = self.shared.workspace.clone();
        let c = ss::detect(&root, &data);
        if c.is_empty() { return None; }
        let mut notes: Vec<String> = vec![];
        let mut kept: Vec<String> = vec![];
        let tables = |es: &[ss::Entry]| -> Vec<String> {
            let mut t: Vec<String> = es.iter().flat_map(|e| e.tables.clone()).collect::<HashSet<_>>().into_iter().collect();
            t.sort(); t
        };

        // 1. modified → re-import automatically with the recorded options
        if !c.modified.is_empty() {
            let n = c.modified.iter().map(|e| e.path.as_str()).collect::<HashSet<_>>().len();
            emit(events::notice(&format!("🔄 检测到 {n} 个源文件已修改，正在自动重新导入… / Source files changed, re-importing…")));
            for e in &c.modified {
                let ok = self.sync_import(&e.path, &e.params, turn, emit, &format!("重新导入（源文件已修改） {}", e.path));
                let t = e.tables.join(", ");
                notes.push(if ok { format!("已自动重新导入（源文件已修改）：{} → {t}", e.path) }
                           else { format!("源文件已修改但重新导入失败：{}（表 {t} 可能是旧数据）", e.path) });
            }
            let changed = tables(&c.modified);
            if let Ok(r) = self.shared.kernel.call("rebuild_derived", json!({"changed": changed}), 900) {
                let rebuilt = crate::tools::strs(&r.result["rebuilt"]);
                let failed: Vec<String> = r.result["failed"].as_array().into_iter().flatten().filter_map(|f| f["name"].as_str().map(String::from)).collect();
                if !rebuilt.is_empty() { notes.push(format!("已按新数据重建派生表：{}", rebuilt.join(", "))); }
                if !failed.is_empty() { notes.push(format!("派生表重建失败（可能列已变化，需要重新生成）：{}", failed.join(", "))); }
            }
            if let Ok(r) = self.shared.kernel.call("relation_revalidate", json!({"changed": changed}), 600) {
                for d in r.result["dropped"].as_array().into_iter().flatten() {
                    let rel = d["relation"].as_str().unwrap_or("");
                    let before = d["before"].as_f64().map(|b| format!("{:.0}%", b * 100.0)).unwrap_or_else(|| "?".into());
                    match d["after"].as_f64() {
                        Some(a) => {
                            let samples = crate::tools::strs(&d["unmatched_samples"]).into_iter().take(4).collect::<Vec<_>>().join(", ");
                            notes.push(format!("已确认的表间关系 {rel} 在数据更新后匹配率从 {before} 降到 {:.0}%（未匹配样例：{samples}）。用到这条关系前先告诉用户，必要时用 relation_test 重新确认转换规则。", a * 100.0));
                        }
                        None => notes.push(format!("已确认的表间关系 {rel} 在数据更新后无法验证（{}），请向用户确认。", d["error"].as_str().unwrap_or(""))),
                    }
                }
            }
        }
        for p in &c.modified_append {
            notes.push(format!("源文件已修改：{p}。它是以追加（append）方式导入的，没有自动重导，请向用户确认如何处理。"));
        }

        // 2. new files → ask
        if !c.added.is_empty() {
            let mut list = c.added.iter().take(12).cloned().collect::<Vec<_>>().join("、");
            if c.added.len() > 12 { list += &format!(" 等 {} 个", c.added.len()); }
            let (yes, no) = ("导入新文件", "暂不导入");
            let a = self.sync_ask(&format!("项目文件夹里新增了 {} 个数据文件：{list}。要导入到数据库吗？", c.added.len()), &[yes, no], emit)?;
            if ss::is_yes(&a, yes) {
                let done: Vec<String> = c.added.iter().filter(|f| self.sync_import(f, &Map::new(), turn, emit, &format!("导入新增文件 {f}"))).cloned().collect();
                let failed: Vec<String> = c.added.iter().filter(|f| !done.contains(f)).cloned().collect();
                notes.push(format!("用户同意导入新增文件，已导入：{}{}", done.join(", "),
                                   if failed.is_empty() { String::new() } else { format!("；失败：{}", failed.join(", ")) }));
            } else {
                notes.push(format!("项目新增了文件（用户暂不导入）：{}", c.added.join(", ")));
            }
        }

        // 3. deleted sources → ask whether to drop their tables
        if !c.deleted.is_empty() {
            let ts = tables(&c.deleted);
            let mut paths: Vec<String> = c.deleted.iter().map(|e| e.path.clone()).collect::<HashSet<_>>().into_iter().collect();
            paths.sort();
            let (yes, no) = ("删除对应的表", "保留这些表");
            let q = format!("这些已导入的源文件已从项目文件夹中删除：{}。要从数据库中删除对应的表（{}）吗？", paths.join("、"), ts.join(", "));
            let a = self.sync_ask(&q, &[yes, no], emit)?;
            if ss::is_yes(&a, yes) {
                match self.shared.kernel.call("drop_tables", json!({"tables": ts}), 60) {
                    Ok(_) => {
                        let id = format!("sync_drop_{}", text::short_id(6));
                        let m = ChatMessage::tool(format!("已删除表：{}", ts.join(", ")), &id, "data_import", turn);
                        emit(events::tool_finished(&id, &m, None, false, 0));
                        notes.push(format!("源文件已删除，用户同意后已删除表：{}", ts.join(", ")));
                    }
                    Err(e) => notes.push(format!("删除表失败：{e}")),
                }
            } else {
                kept = paths;
                notes.push(format!("源文件已删除，但用户选择保留表：{}（这些表不会再随文件更新）", ts.join(", ")));
            }
        }
        ss::mark_handled(&root, &data, &kept);
        Some(format!("[数据源同步 / source sync]\n{}", notes.iter().map(|n| format!("- {n}")).collect::<Vec<_>>().join("\n")))
    }

    /// Question card; None when the turn was stopped while it was open (files are then asked about again next turn).
    fn sync_ask(&self, question: &str, options: &[&str], emit: &Emit) -> Option<String> {
        let id = format!("srcq_{}", text::short_id(8));
        emit(events::notice("📂 项目文件夹有变化，需要你确认一下（见下方卡片，也可以直接在输入框回答）/ Project files changed — please answer the card below"));
        emit(events::question(&id, question, &options.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
        let a = self.shared.broker.wait_answer(&id);
        if self.shared.cancelled() || a == "[cancelled]" { None } else { Some(a) }
    }

    /// Re-uses the data_import tool (dataset fingerprints, import card in the chat).
    fn sync_import(&self, path: &str, params: &Map<String, Value>, turn: &str, emit: &Emit, label: &str) -> bool {
        let Some(tool) = self.registry.get("data_import") else { return false };
        let mut args = params.clone();
        args.insert("path".into(), json!(path));
        let id = format!("sync_{}", text::short_id(8));
        emit(events::tool_started(&id, "data_import", label));
        let t0 = std::time::Instant::now();
        let ctx = ToolCtx { shared: &self.shared, turn_id: turn.to_string(), call_id: id.clone(), emit: emit.clone(), kernel_override: None, agent_memory_dir: None };
        let r = tool.run(&Value::Object(args), &ctx).unwrap_or_else(|e| ToolResult::err(format!("导入失败：{e}")));
        let m = ChatMessage::tool(r.content.clone(), &id, "data_import", turn);
        emit(events::tool_finished(&id, &m, r.display.as_ref(), r.is_error, t0.elapsed().as_millis() as i64));
        !r.is_error
    }

    /// This chat's summary for later chats (turns + work log + notes; no model call), rewritten after each turn.
    fn update_summary(&self) {
        let ix = &self.shared.index;
        let mut log = ix.worklog_recent(&crate::index::Scope::All, Some(&self.shared.id), "", 15);
        log.reverse();
        let notes = if self.notes.is_effectively_empty() { None } else { self.notes.text() };
        if let Some((one, body)) = crate::worklog::summary(&self.context, &log, notes.as_deref()) {
            let root = self.shared.project_root.as_ref().map(|p| p.to_string_lossy().to_string());
            ix.summary_set(&self.shared.id, root.as_deref(), &ix.title(&self.shared.id).unwrap_or_default(), &one, &body);
        }
    }

    fn memory_layers(&self) -> recall::Layers {
        recall::Layers { project: self.shared.project_root.as_deref().map(crate::memory::project_dir),
                         user: crate::memory::user_dir(&self.shared.paths.app_support) }
    }

    // ---------- selective memory recall (project + user layer) (runs in parallel with the main model, never awaited) ----------
    fn start_recall(&mut self, question: &str) {
        *self.recall_rx.lock().unwrap() = None;
        if !self.shared.settings.memory_enabled { return; }
        let layers = self.memory_layers();
        if !layers.any_exists() { return; }
        let (tx, rx) = std::sync::mpsc::channel();
        *self.recall_rx.lock().unwrap() = Some(rx);
        let (exclude, left) = (self.recalled_files.clone(), recall::SESSION_BYTES.saturating_sub(self.recalled_bytes));
        let (fm, fc) = self.fast_pair();
        let paths = self.shared.paths.clone();
        let q = question.to_string();
        let ix = self.shared.index.clone();
        let k = self.shared.kernel.clone();
        std::thread::spawn(move || {
            let mut p = recall::select(&paths, &q, &layers, &exclude, left, Some((&fc, &fm)), Some(&ix));
            if !p.is_empty() { if let Some(fps) = crate::memory::table_fps(&k) { recall::annotate(&mut p, &layers, &fps); } }
            let _ = tx.send(p);
        });
    }

    fn consume_recall(&mut self, turn: &str, emit: &Emit) {
        let picked = self.recall_rx.lock().unwrap().as_ref().and_then(|rx| rx.try_recv().ok());
        let Some(picked) = picked else { return };
        *self.recall_rx.lock().unwrap() = None;
        let fresh: Vec<recall::Picked> = picked.into_iter().filter(|p| !self.recalled_files.contains(&p.file)).collect();
        if fresh.is_empty() { return; }
        for f in &fresh { self.recalled_files.insert(f.file.clone()); self.recalled_bytes += f.text.len(); }
        let block = recall::block(&fresh);
        self.append(ChatMessage::meta(block.clone(), turn));
        recall::mark_usage(&self.memory_layers(), &fresh.iter().map(|f| f.file.clone()).collect::<Vec<_>>(), "recalled");
        emit(events::context_injected(&block));
    }

    /// Background work after a turn (never blocks the next turn): citation counts, session notes, memory extraction,
    /// daily consolidation. One job at a time; a newer request is merged into the pending one (its messages and flags
    /// are kept, so no turn misses extraction); an extraction that fails is retried once with the next turn.
    fn after_turn(&mut self, had_tools: bool, emit: &Emit) {
        self.update_summary();
        let new_msgs: Vec<ChatMessage> = self.context[self.memory_cursor.min(self.context.len())..].to_vec();
        self.memory_cursor = self.context.len();
        if self.shared.settings.memory_enabled {
            let cited: Vec<String> = new_msgs.iter().filter(|m| m.role == Role::Assistant).flat_map(|m| recall::citations(&m.content)).collect();
            recall::mark_usage(&self.memory_layers(), &cited, "cited");
        }
        let est = self.estimate_context().max(self.last_context_tokens);
        let update_notes = self.notes.should_update(est, had_tools);
        let memory_on = self.shared.settings.memory_enabled;
        // skip extraction when the main agent already wrote memory this turn (mutual exclusion)
        let wrote = new_msgs.iter().any(|m| m.role == Role::Tool && m.name.as_deref() == Some("memory_write") && m.content.starts_with("已保存"));
        let extract = memory_on && !wrote && new_msgs.iter().any(|m| m.role == Role::User && !m.is_meta);
        if !update_notes && !extract && !memory_on { return; }
        let (fm, fc) = self.fast_pair();
        let (notes, paths, snapshot) = (self.notes.clone(), self.shared.paths.clone(), self.context.clone());
        let job = AfterTurnJob { update_notes, extract, memory_on, est, snapshot, new_msgs, retried: false,
                                 project: self.shared.project_root.clone(), sid: self.shared.id.clone(),
                                 kernel: Some(self.shared.kernel.clone()), emit: emit.clone() };
        let slot = self.after_turn_slot.clone();
        let ix = self.shared.index.clone();
        let mut g = slot.lock().unwrap();
        let carry = std::mem::take(&mut g.2);
        g.1 = Some(merge_jobs(g.1.take(), job, carry));
        if g.0 { return; }
        g.0 = true;
        drop(g);
        std::thread::spawn(move || loop {
            let next = { let mut g = slot.lock().unwrap(); let j = g.1.take(); if j.is_none() { g.0 = false; } j };
            let Some(j) = next else { break };
            let job_start = crate::text::now();
            if j.update_notes { notes.update(&paths, &j.snapshot, &fc, &fm, j.est); }
            let pdir = j.project.as_ref().map(|r| crate::memory::project_dir(r));
            if j.extract {
                let ok = crate::extract::extract(&paths, &j.new_msgs, &fc, &fm, pdir.as_deref(), Some(&j.emit), Some(&ix));
                if !ok && !j.retried {
                    // failed (gateway down …): try these messages once more together with the next turn
                    let mut g = slot.lock().unwrap();
                    match g.1.as_mut() {
                        Some(p) => { let mut m = j.new_msgs.clone(); m.append(&mut p.new_msgs); p.new_msgs = m; p.extract = true; p.retried = true; }
                        None => g.2 = j.new_msgs.clone(),
                    }
                } else if !ok {
                    // failed twice: keep them on disk, retried after a later successful extraction (never dropped silently)
                    crate::extract::save_pending(&paths, pdir.as_deref(), &j.new_msgs);
                } else {
                    crate::extract::retry_pending(&paths, &fc, &fm, Some(&ix));
                }
            }
            if let (true, Some(r), Some(d)) = (j.memory_on, &j.project, &pdir) {
                if d.exists() {
                    let ctx = crate::dream::Ctx { paths: paths.clone(), dir: d.clone(), sessions_dir: r.join(".datapilot/sessions"), current: j.sid.clone(),
                                                  kernel: j.kernel.clone(), client: fc.clone(), model: fm.clone() };
                    let rep = crate::dream::run(&ctx, crate::dream::Trigger::Due);
                    if rep.skipped.is_none() { (j.emit)(events::notice(&rep.text())); }
                }
            }
            // memories written / re-verified in this job (and older unbound ones) remember the tables' current schema
            if let (true, Some(d), Some(k)) = (j.memory_on, &pdir, &j.kernel) {
                if d.exists() { if let Some(fps) = crate::memory::table_fps(k) { crate::memory::bind_since(d, &fps, job_start); } }
            }
            // once a day: inferred topics unused for 90 days → archive/ (still found by memory_search)
            if j.memory_on {
                for d in [pdir.clone(), Some(crate::memory::user_dir(&paths.app_support))].into_iter().flatten() {
                    if !crate::memory::archive_due(&d, job_start) { continue; }
                    let moved = crate::memory::archive_stale(&d, job_start);
                    if !moved.is_empty() {
                        (j.emit)(events::notice(&format!("🗄️ {} 条推断的记忆 {} 天没有用到，已移到归档：{}。memory_search 仍能找到，也可以在「记忆」面板恢复。",
                                                         moved.len(), crate::memory::ARCHIVE_AFTER_DAYS as i64, moved.join("、"))));
                    }
                }
            }
            // user layer: same gates (≥ 24 h + ≥ 5 other chats), sessions = the non-project chats
            if j.memory_on {
                let ud = crate::memory::user_dir(&paths.app_support);
                if ud.exists() {
                    let ctx = crate::dream::Ctx { paths: paths.clone(), dir: ud, sessions_dir: paths.sessions_dir(), current: j.sid.clone(),
                                                  kernel: None, client: fc.clone(), model: fm.clone() };
                    let rep = crate::dream::run(&ctx, crate::dream::Trigger::Due);
                    if rep.skipped.is_none() { (j.emit)(events::notice(&rep.text().replace("记忆整理", "用户记忆整理"))); }
                }
            }
        });
    }

    /// `/dream` → run consolidation now (any gate skipped); `/dream undo` → restore the pre-dream memory.
    pub fn dream_command(&self, undo: bool) -> String {
        if !self.shared.settings.memory_enabled { return "记忆功能已关闭，无法整理。".into(); }
        // outside a project `/dream` consolidates the user layer
        let Some(ctx) = self.dream_ctx().or_else(|| Some(self.user_dream_ctx())) else { return String::new() };
        if undo {
            return match crate::dream::rollback(&ctx.dir) { Ok(n) => format!("↩️ 已撤销上次记忆整理，恢复为 {n} 条记忆。"), Err(e) => format!("无法撤销：{e}") };
        }
        if !self.wait_background(std::time::Duration::from_secs(120)) { return "后台记忆任务仍在运行，请稍后再试。".into(); }
        crate::dream::run(&ctx, crate::dream::Trigger::Manual).text()
    }

    /// Dream context for this session's project memory (None outside a project).
    pub fn dream_ctx(&self) -> Option<crate::dream::Ctx> {
        let r = self.shared.project_root.as_ref()?;
        let (fm, fc) = self.fast_pair();
        Some(crate::dream::Ctx { paths: self.shared.paths.clone(), dir: crate::memory::project_dir(r), sessions_dir: r.join(".datapilot/sessions"),
                                 current: self.shared.id.clone(), kernel: Some(self.shared.kernel.clone()), client: fc, model: fm })
    }

    /// Dream context for the user layer (AppSupport/memory; sessions = non-project chats).
    pub fn user_dream_ctx(&self) -> crate::dream::Ctx {
        let (fm, fc) = self.fast_pair();
        crate::dream::Ctx { paths: self.shared.paths.clone(), dir: crate::memory::user_dir(&self.shared.paths.app_support),
                            sessions_dir: self.shared.paths.sessions_dir(), current: self.shared.id.clone(), kernel: None, client: fc, model: fm }
    }

    /// Block until the background after-turn worker (notes / memory extraction / consolidation) is idle.
    pub fn wait_background(&self, timeout: std::time::Duration) -> bool {
        let t0 = std::time::Instant::now();
        loop {
            { let g = self.after_turn_slot.lock().unwrap(); if !g.0 && g.1.is_none() { return true; } }
            if t0.elapsed() > timeout { return false; }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    pub fn shutdown(&self) { self.shared.broker.cancel_all(); }
}

/// Tool output longer than `max` characters: the full text goes to `<dir>/<call id>.txt` and the model gets the head
/// and tail plus that path (read_file reads the rest). If the file cannot be written, the middle is cut as before.
pub fn spill_long(text: &str, max: usize, dir: &Path, call_id: &str) -> String {
    if text.chars().count() <= max || max <= 200 { return text.to_string(); }
    let safe: String = call_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').take(64).collect();
    let file = dir.join(format!("{}.txt", if safe.is_empty() { text::short_id(12) } else { safe }));
    let saved = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&file, text)).is_ok();
    if !saved { return truncate_middle(text, max); }
    let preview = truncate_middle(text, max.saturating_sub(160).max(201));
    format!("{preview}\n[完整结果共 {} 字符，已保存到 {}；需要中间部分时用 read_file（offset/limit）读取 / full output saved there]",
            text.chars().count(), file.display())
}

/// Auto-compaction point: the smaller of window × threshold and window − output reserve − buffer, so the next answer
/// still fits (reserve = max output tokens, ≤ 20k; buffer = 13k or a tenth of the window). Never below half the window.
pub fn auto_compact_point(window: usize, max_out: usize, threshold: f64) -> usize {
    let by_ratio = (window as f64 * threshold) as usize;
    let room = window.saturating_sub(max_out.min(20_000)).saturating_sub(13_000.min(window / 10));
    by_ratio.min(room.max(window / 2))
}

/// MCP tools loaded on demand (like Claude Code's MCP tool search / Codex `tool_search`): when their definitions
/// would cost more than min(3000 tokens, a tenth of the window), only this tool is offered.
pub const TOOL_SEARCH: &str = "tool_search";
pub fn defer_mcp(mcp_tokens: usize, window: usize) -> bool { mcp_tokens > (window / 10).min(3000) }

pub fn tool_search_spec(mcp: &[crate::types::ToolSpec]) -> crate::types::ToolSpec {
    let names: Vec<&str> = mcp.iter().take(300).map(|s| s.name.as_str()).collect();
    crate::types::ToolSpec {
        name: TOOL_SEARCH.into(),
        description: format!("Load MCP tools on demand. These MCP tools exist but their definitions are not loaded yet: {}. \
            Call tool_search with keywords (e.g. \"browser click\") or \"select:name1,name2\" to load the ones you need; \
            loaded tools can be called directly afterwards.", names.join(", ")),
        parameters: json!({"type": "object", "properties": {
            "query": {"type": "string", "description": "keywords, or select:name1,name2"},
            "max_results": {"type": "integer", "description": "default 5, max 10"}}, "required": ["query"]}),
    }
}

/// Indices of the best matches among (name, description): `select:a,b` picks by name; otherwise keyword score
/// (name part 3, description 1 per term), best first.
pub fn search_mcp(query: &str, tools: &[(&str, &str)], limit: usize) -> Vec<usize> {
    if let Some(sel) = query.strip_prefix("select:") {
        let want: Vec<&str> = sel.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        return tools.iter().enumerate().filter(|(_, t)| want.iter().any(|w| *w == t.0 || t.0.ends_with(&format!("__{w}")))).map(|(i, _)| i).collect();
    }
    let terms: Vec<String> = query.to_lowercase().split(|c: char| !c.is_alphanumeric() && c != '_').filter(|t| !t.is_empty()).map(String::from).collect();
    let mut scored: Vec<(usize, usize)> = tools.iter().enumerate().map(|(i, (n, d))| {
        let (n, d) = (n.to_lowercase(), d.to_lowercase());
        (terms.iter().map(|t| if n.contains(t.as_str()) { 3 } else if d.contains(t.as_str()) { 1 } else { 0 }).sum(), i)
    }).filter(|x| x.0 > 0).collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().take(limit).map(|x| x.1).collect()
}

/// Automatic continuation after an answer cut by the output limit.
pub const MAX_CONTINUATIONS: usize = 3;
pub const CONTINUE_PROMPT: &str = "[系统提示] 你上一条回复因输出长度上限被截断。请从断开的地方直接接着写，不要重复已经写过的内容，也不要道歉或解释。";
/// Continue only when some answer text came out (an empty answer means the budget went to reasoning: handled elsewhere).
pub fn should_continue(content: &str, done: usize) -> bool { !content.trim().is_empty() && done < MAX_CONTINUATIONS }

/// What a model call sent that decides prefix-cache reuse, and how many prompt tokens came from the cache.
#[derive(Clone, Debug, PartialEq)]
pub struct CacheState { pub cached: usize, pub system: u64, pub tools: u64, pub model: String }

fn hash_of(s: &str) -> u64 { use std::hash::{Hash, Hasher}; let mut h = std::collections::hash_map::DefaultHasher::new(); s.hash(&mut h); h.finish() }

/// Cached prompt tokens fell clearly (below 95 % of the previous call and by ≥ 2000): what changed since then.
/// None without a baseline (first call, after compaction) or when the drop is small.
pub fn cache_drop(prev: Option<&CacheState>, cur: &CacheState) -> Option<String> {
    let p = prev?;
    if !(cur.cached * 100 < p.cached * 95 && p.cached - cur.cached >= 2000) { return None; }
    let mut why = vec![];
    if p.model != cur.model { why.push(format!("model {} → {}", p.model, cur.model)); }
    if p.system != cur.system { why.push("system prompt changed".into()); }
    if p.tools != cur.tools { why.push("tool list changed".into()); }
    if why.is_empty() { why.push("same prefix (server evicted the cache, or a different replica answered)".into()); }
    Some(format!("{} → {} cached tokens: {}", p.cached, cur.cached, why.join("; ")))
}

/// Update messages appended since the last full context injection, in tokens; beyond it the full context is
/// injected again (one cache miss) so stale blocks don't pile up.
pub const CONTEXT_UPDATES_MAX: usize = 4000;
/// Blocks that belong to one question: when absent they simply don't apply (no "no longer applies" line).
const PER_QUESTION_BLOCKS: &[&str] = &["examples"];

/// Full context message; None when there is nothing besides the date.
pub fn context_full(cur: &[(String, String)]) -> Option<String> {
    if cur.len() <= 1 { return None; }
    Some(format!("<context>\n{}\n</context>", cur.iter().map(|b| b.1.as_str()).collect::<Vec<_>>().join("\n\n")))
}

/// Appended context update: new or changed blocks, plus the keys of blocks that no longer apply. None: no change.
pub fn context_update(prev: &[(String, String)], cur: &[(String, String)]) -> Option<String> {
    let changed: Vec<&str> = cur.iter().filter(|b| !prev.contains(b)).map(|b| b.1.as_str()).collect();
    let gone: Vec<&str> = prev.iter().filter(|(k, _)| !PER_QUESTION_BLOCKS.contains(&k.as_str()) && !cur.iter().any(|(c, _)| c == k))
        .map(|b| b.0.as_str()).collect();
    if changed.is_empty() && gone.is_empty() { return None; }
    let mut parts = vec!["上下文更新 / Context update（只列出变化的部分，其余以前面的 <context> 为准 / only what changed; earlier context still applies）".to_string()];
    parts.extend(changed.iter().map(|s| s.to_string()));
    if !gone.is_empty() { parts.push(format!("不再适用 / no longer applies: {}", gone.join(", "))); }
    Some(format!("<context>\n{}\n</context>", parts.join("\n\n")))
}

/// After-turn job queued while the worker is busy (or with messages of a failed extraction): nothing is dropped —
/// older messages go first, flags are OR-ed, the newest snapshot / estimate win.
fn merge_jobs(pending: Option<AfterTurnJob>, mut job: AfterTurnJob, carry: Vec<ChatMessage>) -> AfterTurnJob {
    let mut older = carry;
    let retried = !older.is_empty();
    if let Some(p) = pending {
        if p.extract { older.extend(p.new_msgs); }
        job.update_notes |= p.update_notes;
        job.extract |= p.extract;
        job.retried |= p.retried;
    }
    if retried { job.retried = true; job.extract = job.memory_on; }
    if !older.is_empty() { older.append(&mut job.new_msgs); job.new_msgs = older; }
    job
}

#[cfg(test)]
mod after_turn_tests {
    use super::*;
    #[test]
    fn context_is_append_only() {
        let b = |v: &[(&str, &str)]| v.iter().map(|(k, t)| (k.to_string(), t.to_string())).collect::<Vec<_>>();
        assert_eq!(context_full(&b(&[("today", "d1")])), None);
        let t1 = b(&[("today", "d1"), ("workspace", "tables: a"), ("examples", "ex1")]);
        assert_eq!(context_full(&t1).unwrap(), "<context>\nd1\n\ntables: a\n\nex1\n</context>");
        assert_eq!(context_update(&t1, &t1), None);
        // only the changed block; a per-question block that drops out is not reported
        let t2 = b(&[("today", "d1"), ("workspace", "tables: a, b")]);
        let u = context_update(&t1, &t2).unwrap();
        assert!(u.starts_with("<context>\n上下文更新") && u.contains("tables: a, b") && !u.contains("d1") && !u.contains("no longer applies"));
        let t3 = b(&[("today", "d2")]);
        let u = context_update(&t2, &t3).unwrap();
        assert!(u.contains("d2") && u.ends_with("no longer applies: workspace\n</context>"));
    }
    fn job(text: &str, extract: bool, notes: bool) -> AfterTurnJob {
        AfterTurnJob { update_notes: notes, extract, memory_on: true, est: 1, snapshot: vec![], new_msgs: vec![ChatMessage::user(text)],
                       retried: false, project: None, sid: "s".into(), kernel: None, emit: Arc::new(|_| {}) }
    }
    #[test]
    fn long_tool_output_spills_to_file() {
        let d = std::env::temp_dir().join(format!("dp-spill-{}", std::process::id()));
        assert_eq!(spill_long("short", 1000, &d, "c1"), "short");
        let long: String = (0..5000).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        let out = spill_long(&long, 1000, &d, "call/../x1");
        let f = d.join("callx1.txt");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), long);
        assert!(out.contains("read_file") && out.contains("callx1.txt") && out.chars().count() < 1300);
        std::fs::remove_dir_all(&d).ok();
    }
    #[test]
    fn compact_point_leaves_room_for_the_answer() {
        assert_eq!(auto_compact_point(262_144, 8192, 0.8), 209_715);            // big window: ratio wins (unchanged)
        assert_eq!(auto_compact_point(32_768, 8192, 0.8), 21_300);              // 32k − 8k − 3.2k < 26.2k
        assert_eq!(auto_compact_point(65_536, 32_768, 0.8), 38_983);            // reserve capped at 20k
        assert_eq!(auto_compact_point(16_384, 16_384, 0.8), 8_192);             // floor: half the window
    }
    #[test]
    fn mcp_tool_search() {
        assert!(!defer_mcp(2500, 262_144) && defer_mcp(5800, 262_144) && defer_mcp(2000, 16_384));
        let t = [("mcp__playwright__browser_click", "[MCP playwright] Perform click on a web page"),
                 ("mcp__playwright__browser_navigate", "[MCP playwright] Navigate to a URL"),
                 ("mcp__fs__read_file", "[MCP fs] Read a file")];
        assert_eq!(search_mcp("browser click", &t, 5), [0, 1]);
        assert_eq!(search_mcp("select:mcp__fs__read_file,browser_navigate", &t, 5), [1, 2]);
        assert!(search_mcp("weather", &t, 5).is_empty());
        let spec = tool_search_spec(&[crate::types::ToolSpec { name: t[0].0.into(), description: String::new(), parameters: json!({}) }]);
        assert!(spec.description.contains("mcp__playwright__browser_click"));
    }
    #[test]
    fn continuation_rules() {
        assert!(should_continue("报告第一部分……", 0) && should_continue("x", 2));
        assert!(!should_continue("x", 3) && !should_continue("  ", 0));
    }
    #[test]
    fn cache_drop_names_the_change() {
        let s = |cached, system, tools, model: &str| CacheState { cached, system, tools, model: model.into() };
        assert_eq!(cache_drop(None, &s(10, 1, 1, "m")), None);
        assert_eq!(cache_drop(Some(&s(40_000, 1, 1, "m")), &s(38_000, 1, 1, "m")), None);   // exactly 95 %: no
        assert_eq!(cache_drop(Some(&s(3_000, 1, 1, "m")), &s(1_500, 1, 1, "m")), None);     // < 2000 tokens
        let w = cache_drop(Some(&s(30_000, 1, 1, "m")), &s(28_000, 2, 3, "m")).unwrap();
        assert!(w.contains("system prompt changed") && w.contains("tool list changed") && !w.contains("model"));
        assert!(cache_drop(Some(&s(30_000, 1, 1, "m")), &s(0, 1, 1, "m")).unwrap().contains("evicted"));
    }
    #[test]
    fn queued_jobs_merge_without_losing_turns() {
        let m = merge_jobs(Some(job("第一轮", true, true)), job("第二轮", false, false), vec![]);
        let t: Vec<&str> = m.new_msgs.iter().map(|x| x.content.as_str()).collect();
        assert_eq!(t, ["第一轮", "第二轮"]);
        assert!(m.extract && m.update_notes && !m.retried);
        // a pending job that skipped extraction (memory already written) does not bring its messages
        let m = merge_jobs(Some(job("写过记忆", false, false)), job("新一轮", true, false), vec![]);
        assert_eq!(m.new_msgs.len(), 1);
        // messages of a failed extraction come first and are marked as the retry
        let m = merge_jobs(None, job("新一轮", false, false), vec![ChatMessage::user("失败那轮")]);
        assert_eq!(m.new_msgs[0].content, "失败那轮");
        assert!(m.extract && m.retried);
    }
}

/// Context for /btw: recent conversation (tool calls flattened), within ~1/3 of the window (port of Swift `btwMessages`).
pub fn btw_messages(context: &[ChatMessage], question: &str, window: usize) -> Vec<ChatMessage> {
    let budget = 4000.max(window / 3);
    let (mut lines, mut used) = (vec![], 0);
    for m in context.iter().rev() {
        let t = match m.role {
            Role::User => format!("{}{}", if m.is_meta { "[背景] " } else { "用户：" }, m.content),
            Role::Assistant => {
                let mut t = format!("助手：{}", m.content);
                if let Some(c) = m.tool_calls.as_ref().filter(|c| !c.is_empty()) {
                    t += &format!(" [调用工具 {}]", c.iter().map(|x| x.name.as_str()).collect::<Vec<_>>().join(", "));
                }
                t
            }
            Role::Tool => format!("工具结果({})：{}", m.name.clone().unwrap_or_default(), truncate_middle(&m.content, 1500)),
            Role::System => continue,
        };
        let n = estimate_tokens(&t);
        if used + n > budget { break; }
        used += n;
        lines.push(t);
    }
    lines.reverse();
    let sys = "你是 DataPilot 的旁问助手。用户在主任务进行中顺便问了一个问题（/btw）。只根据下面的对话记录和你的常识简短回答，不能调用任何工具，不要改变或继续主任务；记录里没有的信息就直接说不知道。用用户的语言回答，尽量简洁。\nYou answer a quick side question (/btw) from the conversation below; no tools, be brief.";
    vec![ChatMessage::system(sys), ChatMessage::user(format!("<conversation>\n{}\n</conversation>\n\n/btw {question}", lines.join("\n\n")))]
}

/// Shown when a turn hits the step limit: how to go on and where to raise it.
pub fn max_turns_notice(n: usize) -> String {
    format!("已执行 {n} 步，达到「最大轮数」上限，先停在这里。回复「继续」可从这里接着做；如果经常需要更多步（如浏览器长流程），可在 设置 → 通用 → 最大轮数 调高（最高 300）。\n\
             Step limit ({n}) reached — reply \"continue\" to go on; raise it in Settings → General → Max turns (up to 300).")
}

/// The browser tool spec without the screenshot action (models without image input).
pub fn without_screenshot(s: &mut crate::types::ToolSpec) {
    if let Some(e) = s.parameters.pointer_mut("/properties/action/enum").and_then(|v| v.as_array_mut()) { e.retain(|v| v != "screenshot"); }
    s.description = s.description.replace(" | screenshot", "");
}

#[cfg(test)]
mod notice_tests {
    use super::*;
    #[test]
    fn browser_spec_without_screenshot() {
        let mut t = crate::types::ToolSpec { name: "browser".into(), description: "x | extract_tables | screenshot".into(),
            parameters: json!({"properties": {"action": {"enum": ["snapshot", "screenshot"]}}}) };
        without_screenshot(&mut t);
        assert_eq!(t.parameters["properties"]["action"]["enum"], json!(["snapshot"]));
        assert!(!t.description.contains("screenshot"));
        let n = max_turns_notice(120);
        assert!(n.contains("120") && n.contains("继续") && n.contains("最大轮数"));
    }
}
