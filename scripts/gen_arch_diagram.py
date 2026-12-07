"""Usage: python3 -I scripts/gen_arch_diagram.py docs/diagrams  (Chrome screenshot of architecture.html → architecture.png)
DataPilot architecture: layered SVG (Visio style) + XMind mind map from one tree."""
import json, sys, uuid, zipfile, html, os, re

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
_rd = lambda f: open(os.path.join(REPO, f), encoding="utf-8").read()
VERSION = re.search(r'^version = "([^"]+)"', _rd("datapilot-core/Cargo.toml"), re.M).group(1)
N_RPC = len(json.loads(_rd("protocol/rpc.schema.json"))["$defs"]["Method"]["enum"])
_tools = json.loads(_rd("protocol/tools.snapshot.json"))
N_TOOLS = len(_tools["tools"] if isinstance(_tools, dict) else _tools)
N_SKILLS = sum(os.path.isfile(os.path.join(REPO, "Resources/skills", d, "SKILL.md")) for d in os.listdir(os.path.join(REPO, "Resources/skills")))

OUT = sys.argv[1]
T = lambda t, *items: {"t": t, "c": list(items)}

UI = T("界面层 · apps/desktop（Tauri 2 + React，Mac / Windows 共用）",
  T("Tauri 壳（src-tauri）", "core.rs：启动 / 崩溃重启核心", "newapi_login.rs：网关登录窗口", "folder_picker.rs：Windows 文件夹选择", "插件：对话框 · 通知 · 打开文件"),
  T("聊天界面", "侧栏：会话 · 项目 · 搜索 · 网关账号", "消息流 · 工具卡片", "审批 / 计划 / 提问卡", "输入框：斜杠命令 · @表 · 插话", "引导页 · 登录并选择 Key"),
  T("检查器与设置", "检查器：数据 · ER 图 · 数据库连接", "看板 · 记忆 · 任务 · 文件", "设置：模型服务 · 角色 · 通用 · 权限", "扩展 · 备份 · 关于", "原页对照（OCR）"),
  T("状态与协议", "store.ts（zustand）", "transport.ts：请求 / 事件", "protocol/*.ts：由 schema 生成", "iframe：看板 · 图表 · ER 图", "dev-bridge：WebSocket（端到端测试）"),
)
CORE = T("核心层 · datapilot-core（Rust，stdio JSON-RPC）",
  T("RPC 服务", "server.rs / server_ui.rs", f"{N_RPC} 个方法 + agent/event 事件流", "config · secret · session · project", "kernel/call 转发到数据内核"),
  T("Agent 循环", "agent.rs：多步工具循环 · 长回复自动续写", "llm.rs：OpenAI 兼容 SSE · 代理 / PAC · 限流重试", "prompt.rs：系统提示 + Skills + 条件规则", "每轮上下文只追加（保留服务端前缀缓存）", "compact.rs 压缩 · notes.rs 笔记", "subagent.rs 子代理", "permissions.rs：审批模式 / 规则"),
  T(f"工具 tools/（{N_TOOLS} 个）", "数据：sql_query · data_import · python", "数据库：db_query · db_schema · db_extract", "看板：chart_create · dashboard_*", "联网：web_search · web_fetch · browser", "文件 · 任务 · 记忆 · ask_user · skill · save_copy", "office：渲染页面检查排版 · 转换 · 重算公式", "本地模型用英文说明 · 超长结果存 tool-results/", "computer（仅 macOS）：DSH 辅助程序 · 按应用授权 · Excel 脚本读写 / 格式"),
  T("记忆", "memory.rs：主题文件（MEMORY.md 超长时保留核心口径和常用条目）", "recall.rs：在全部记忆里检索 + 按使用次数和新旧排序", "extract.rs：回合后抽取 · 失败存盘重试", "dream.rs：离线整理", "worklog.rs：跨对话（操作记录 · 对话摘要 · 最近的对话）", "history_search → history_get（默认只看本项目）"),
  T("会话与数据层", "session.rs：对话记录", "snapshots.rs：回合快照 / 回退", "ui.rs：app.sqlite（会话 / 项目）", "index.rs：index.sqlite（消息 · 记忆 · 操作记录 · 对话摘要）", "backup.rs 备份 · source_sync.rs"),
  T("外部服务客户端", "docparse.rs：MinerU 文档识别", "chrome.rs：Chrome DevTools", "office.rs：LibreOffice（按需下载 · 沙箱运行）", "mcp.rs：MCP 客户端 · tool_search 按需加载", "ssh_tunnel.rs：SSH 隧道", "newapi.rs（Key · 账号名）· model_sync.rs · model_table.rs", "defaults.rs：内置默认值"),
  T("平台与安全", "kernel.rs：内核进程管理", "sandbox/：Seatbelt（macOS）", "AppContainer + Job（Windows）", "secrets.rs：钥匙串 / 凭据管理器", "platform/：macOS · Windows 适配", "log.rs：日志与诊断"),
)
KERNEL = T("数据内核层 · Resources/kernel（Python，运行在沙箱中）",
  T("Python 数据内核", "kernel.py：JSON-lines 协议", "engine.py：DuckDB 查询 · 派生表 · 导出", "importer.py：CSV / Excel / Parquet / JSON", "connectors.py + dbops.py：7 种数据库", "relations.py 表关系 · sqlguard.py 只读校验", "profile.py 画像 · compare.py 对比", "ocr.py 识别合并 · office.py 文档读取"),
  T("Resources 资源", "prompts/：提示词", f"skills/：内置 {N_SKILLS} 个 Skill", "web/：dashboard.js · er.js · host.js · ECharts", "sandbox/：Seatbelt 规则", "defaults.json（+ 本地 defaults.local.json）", "about/：更新日志 · 许可"),
  T("内置 Python 运行时", "python-build-standalone 3.12", "pandas · duckdb · pyarrow", "openpyxl · calamine · sqlglot", "pg8000 · pymysql 等数据库驱动"),
)
EXT = T("外部服务",
  T("模型服务（OpenAI 兼容）", "New API · vLLM · Ollama", "核心经 HTTPS / SSE 调用"),
  T("MinerU 文档识别服务器", "扫描版 PDF / 图片 OCR", "核心经 HTTP 上传扫描页"),
  T("数据库", "PostgreSQL · MySQL · SQL Server", "Oracle · ClickHouse", "SQLite · DuckDB 文件", "内核经驱动只读访问，可走 SSH 隧道"),
  T("Chrome", "网页搜索 · 浏览器自动化", "核心经 DevTools 协议（CDP）"),
  T("MCP 服务器", "核心经 stdio / HTTP 调用"),
  T("本机应用（仅 macOS）", "DataPilot Computer Use 辅助程序（DSH，辅助功能 / 屏幕录制）", "Microsoft Excel：Apple Events 脚本接口", "LibreOffice：文档渲染 / 转换 / 重算"),
  T("系统凭据", "macOS 钥匙串 · Windows 凭据管理器", "核心读写，界面拿不到明文"),
)
STORE = T("本机存储",
  T("应用数据（AppSupport/DataPilot）", "config.json · app.sqlite · index.sqlite", "sessions/ · memory/ · memory-pending/ · ocr-cache/", "backups/ · logs/"),
  T("项目文件夹 /.datapilot", "DuckDB 数据 · 看板 · 项目记忆"),
)
ROOT = T(f"DataPilot {VERSION}", UI, CORE, KERNEL, EXT, STORE)

# ---------------- SVG ----------------
FONT = "PingFang SC, Microsoft YaHei, Helvetica, sans-serif"
def tw(s, fs):  # rough text width
    return sum(fs if ord(ch) > 0x2E80 else fs * 0.56 for ch in s)
def wrap(s, fs, w):
    out, cur = [], ""
    for ch in s:
        if tw(cur + ch, fs) > w and cur:
            out.append(cur); cur = "  " + ch if ch != " " else "  "
        else:
            cur += ch
    return out + [cur]

PAL = {  # layer: (container fill, header, box fill, box stroke)
  "ui": ("#EEF4FF", "#2F5FD0", "#FFFFFF", "#9DB6EE"),
  "core": ("#F1F8F3", "#2E8B57", "#FFFFFF", "#9CCFAE"),
  "kernel": ("#FFF6EC", "#C26A12", "#FFFFFF", "#EBC08F"),
  "ext": ("#F6F2FC", "#6B4BB0", "#FFFFFF", "#C2B1E4"),
  "store": ("#F3F4F6", "#4B5563", "#FFFFFF", "#C4C8CF"),
}
svg = []
def e(s): return html.escape(s, quote=True)
def text(x, y, s, fs=13, color="#1F2937", weight="normal", anchor="start"):
    svg.append(f'<text x="{x:.1f}" y="{y:.1f}" font-size="{fs}" font-weight="{weight}" fill="{color}" text-anchor="{anchor}" font-family="{FONT}">{e(s)}</text>')
def rect(x, y, w, h, fill, stroke, r=10, sw=1.2, dash=""):
    d = f' stroke-dasharray="{dash}"' if dash else ""
    svg.append(f'<rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}" rx="{r}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"{d}/>')

FS, LH, PADX = 13, 19, 12
def box_h(node, w):
    n = sum(len(wrap("· " + s, FS, w - 2 * PADX)) for s in node["c"])
    return 36 + n * LH + 10
def draw_box(node, x, y, w, h, pal):
    _, head, fill, stroke = pal
    rect(x, y, w, h, fill, stroke, 8)
    svg.append(f'<rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="28" rx="8" fill="{stroke}" fill-opacity="0.35"/>')
    text(x + PADX, y + 19, node["t"], 14, head, "bold")
    yy = y + 28 + LH
    for s in node["c"]:
        for ln in wrap("· " + s, FS, w - 2 * PADX):
            text(x + PADX, yy, ln, FS); yy += LH

def layer(node, key, x, y, w, rows):
    """rows: list of lists of child indexes; returns bottom y."""
    cf, head, *_ = PAL[key]
    gap, top = 16, 44
    heights = []
    for row in rows:
        bw = (w - 2 * gap - gap * (len(row) - 1)) / len(row)
        heights.append(max(box_h(node["c"][i], bw) for i in row))
    H = top + sum(heights) + gap * len(rows)
    rect(x, y, w, H, cf, head, 14, 1.6)
    text(x + 18, y + 28, node["t"], 18, head, "bold")
    yy = y + top
    for row, rh in zip(rows, heights):
        bw = (w - 2 * gap - gap * (len(row) - 1)) / len(row)
        for k, i in enumerate(row):
            draw_box(node["c"][i], x + gap + k * (bw + gap), yy, bw, rh, PAL[key])
        yy += rh + gap
    return y + H

def arrow(x1, y1, x2, y2, label="", color="#374151", lx=None, ly=None, anchor="start"):
    svg.append(f'<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{color}" stroke-width="2" marker-end="url(#ah)" marker-start="url(#as)"/>')
    if label:
        text(lx if lx is not None else (x1 + x2) / 2 + 10, ly if ly is not None else (y1 + y2) / 2 + 5, label, 13, color, "bold", anchor)

W, LX, LW, RX, RW = 1920, 40, 1440, 1520, 360
text(LX, 48, "DataPilot 软件架构", 30, "#111827", "bold")
text(LX, 76, "本地数据分析 Agent：界面 → Rust 核心（Agent 循环 + 工具）→ 沙箱中的 Python 数据内核；模型、OCR、数据库等外部服务按需连接", 15, "#4B5563")
y = 100
yA = layer(UI, "ui", LX, y, LW, [[0, 1, 2, 3]])
yB0 = yA + 56
yB = layer(CORE, "core", LX, yB0, LW, [[0, 1, 2, 3], [4, 5, 6]])
yC0 = yB + 56
yC = layer(KERNEL, "kernel", LX, yC0, LW, [[0, 1, 2]])
arrow(LX + LW / 2, yA + 4, LX + LW / 2, yB0 - 4, "Tauri IPC：core_request / core-event（stdio JSON-RPC 到核心子进程）")
arrow(LX + LW / 2, yB + 4, LX + LW / 2, yC0 - 4, "kernel/call：JSON-lines（stdin / stdout，沙箱子进程，退出时整棵进程树结束）")

# right column: external services
ey = 100
cf, head, *_ = PAL["ext"]
inner = [box_h(c, RW - 32) for c in EXT["c"]]
EH = 44 + sum(inner) + 12 * len(inner) + 4
rect(RX, ey, RW, EH, cf, head, 14, 1.6)
text(RX + 18, ey + 28, EXT["t"], 18, head, "bold")
yy = ey + 44; ext_y = []
for c, h in zip(EXT["c"], inner):
    draw_box(c, RX + 16, yy, RW - 32, h, PAL["ext"]); ext_y.append(yy + h / 2); yy += h + 12
ext_bottom = ey + EH

# connections core/kernel -> external (dashed)
def link(x1, y1, x2, y2, label):
    svg.append(f'<path d="M{x1},{y1} C{x1 + 30},{y1} {x2 - 30},{y2} {x2},{y2}" fill="none" stroke="#6B4BB0" stroke-width="1.6" stroke-dasharray="6 4" marker-end="url(#ah2)"/>')
core_mid = yB0 + 140
link(LX + LW, core_mid - 40, RX + 16, ext_y[0], "HTTPS / SSE")
link(LX + LW, core_mid, RX + 16, ext_y[1], "HTTP 上传")
link(LX + LW, core_mid + 40, RX + 16, ext_y[3], "CDP")
link(LX + LW, core_mid + 80, RX + 16, ext_y[4], "stdio / HTTP")
link(LX + LW, core_mid + 120, RX + 16, ext_y[5], "读写密钥")
link(LX + LW, yC0 + 120, RX + 16, ext_y[2], "数据库驱动（只读）")

# bottom: storage
sy = max(yC, ext_bottom) + 50
cf, head, *_ = PAL["store"]
bw = (W - 2 * LX - 16 * 3) / 2
hh = max(box_h(c, bw) for c in STORE["c"])
SH = 44 + hh + 16
rect(LX, sy, W - 2 * LX, SH, cf, head, 14, 1.6)
text(LX + 18, sy + 28, STORE["t"], 18, head, "bold")
for k, c in enumerate(STORE["c"]):
    draw_box(c, LX + 16 + k * (bw + 16), sy + 44, bw, hh, PAL["store"])
arrow(LX + LW / 2, yC + 4, LX + LW / 2, sy - 4, "会话、配置、索引、备份写入本机；密钥只在系统凭据中", lx=LX + LW / 2 + 10)

fy = sy + SH + 34
text(LX, fy, "构建与发布：Mac DMG（scripts/build_dmg.sh）· Windows NSIS 安装包（apps/desktop/scripts/build_win.sh，Mac 上交叉编译）· 对外发布版 DP_PUBLIC=1 · 代码发布 scripts/publish.sh", 13, "#6B7280")
text(LX, fy + 22, "协议：protocol/rpc.schema.json · agent-event.schema.json · tools.snapshot.json（前端类型由 gen-protocol.mjs 生成）", 13, "#6B7280")
H = fy + 50

defs = ('<defs><marker id="ah" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto"><path d="M0,0 L10,5 L0,10 z" fill="#374151"/></marker>'
        '<marker id="as" viewBox="0 0 10 10" refX="1" refY="5" markerWidth="7" markerHeight="7" orient="auto"><path d="M10,0 L0,5 L10,10 z" fill="#374151"/></marker>'
        '<marker id="ah2" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto"><path d="M0,0 L10,5 L0,10 z" fill="#6B4BB0"/></marker></defs>')
doc = f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H:.0f}" viewBox="0 0 {W} {H:.0f}"><rect width="100%" height="100%" fill="#FFFFFF"/>{defs}' + "".join(svg) + "</svg>"
open(os.path.join(OUT, "architecture.svg"), "w", encoding="utf-8").write(doc)
open(os.path.join(OUT, "architecture.html"), "w", encoding="utf-8").write(
    f'<!doctype html><meta charset="utf-8"><title>DataPilot 软件架构</title><style>html,body{{margin:0;background:#fff}}</style>{doc}')

# ---------------- English tree (XMind, separate file) ----------------
UI_EN = T("UI layer · apps/desktop (Tauri 2 + React, shared by Mac / Windows)",
  T("Tauri shell (src-tauri)", "core.rs: start / restart the core after a crash", "newapi_login.rs: gateway login window", "folder_picker.rs: Windows folder picker", "Plugins: dialog · notification · opener"),
  T("Chat UI", "Sidebar: sessions · projects · search · gateway account", "Message stream · tool cards", "Approval / plan / question cards", "Composer: slash commands · @table · interjections", "Onboarding · log in & choose key"),
  T("Inspector and settings", "Inspector: data · ER diagram · database connections", "Dashboards · memory · tasks · files", "Settings: providers · roles · general · permissions", "Extensions · backup · about", "Original-page view (OCR)"),
  T("State and protocol", "store.ts (zustand)", "transport.ts: requests / events", "protocol/*.ts: generated from the schemas", "iframes: dashboards · charts · ER diagram", "dev-bridge: WebSocket (end-to-end tests)"),
)
CORE_EN = T("Core layer · datapilot-core (Rust, stdio JSON-RPC)",
  T("RPC server", "server.rs / server_ui.rs", f"{N_RPC} methods + agent/event stream", "config · secret · session · project", "kernel/call forwarded to the data kernel"),
  T("Agent loop", "agent.rs: multi-step tool loop · auto-continue long answers", "llm.rs: OpenAI-compatible SSE · proxy / PAC · rate-limit retry", "prompt.rs: system prompt + skills + conditional rules", "Append-only turn context (keeps the server's prefix cache)", "compact.rs compaction · notes.rs session notes", "subagent.rs sub-agents", "permissions.rs: approval modes / rules"),
  T(f"Tools tools/ ({N_TOOLS})", "Data: sql_query · data_import · python", "Databases: db_query · db_schema · db_extract", "Dashboards: chart_create · dashboard_*", "Web: web_search · web_fetch · browser", "Files · tasks · memory · ask_user · skill · save_copy", "office: page renders for layout checks · convert · recalculate", "English descriptions for local models · long results saved to tool-results/", "computer (macOS only): DSH helper · per-app consent · Excel scripting read / write / format"),
  T("Memory", "memory.rs: topic files (an over-long MEMORY.md keeps the core block and most-used entries)", "recall.rs: search over all memories + rank by use and recency", "extract.rs: extraction after a turn · failed parts kept and retried", "dream.rs: offline consolidation", "worklog.rs: cross-chat (work log · chat summaries · recent chats)", "history_search → history_get (this project by default)"),
  T("Sessions and data", "session.rs: transcripts", "snapshots.rs: per-turn snapshots / rewind", "ui.rs: app.sqlite (sessions / projects)", "index.rs: index.sqlite (messages · memory · work log · chat summaries)", "backup.rs backup · source_sync.rs"),
  T("External service clients", "docparse.rs: MinerU document parsing", "chrome.rs: Chrome DevTools", "office.rs: LibreOffice (downloaded on demand · sandboxed)", "mcp.rs: MCP client · tool_search on-demand loading", "ssh_tunnel.rs: SSH tunnels", "newapi.rs (keys · account name) · model_sync.rs · model_table.rs", "defaults.rs: built-in defaults"),
  T("Platform and security", "kernel.rs: kernel process management", "sandbox/: Seatbelt (macOS)", "AppContainer + Job Object (Windows)", "secrets.rs: Keychain / Credential Manager", "platform/: macOS · Windows adapters", "log.rs: logs and diagnostics"),
)
KERNEL_EN = T("Data kernel layer · Resources/kernel (Python, sandboxed)",
  T("Python data kernel", "kernel.py: JSON-lines protocol", "engine.py: DuckDB queries · derived tables · export", "importer.py: CSV / Excel / Parquet / JSON", "connectors.py + dbops.py: 7 database types", "relations.py table relations · sqlguard.py read-only check", "profile.py profiling · compare.py comparison", "ocr.py OCR merge · office.py document reading"),
  T("Resources", "prompts/: prompts", f"skills/: {N_SKILLS} built-in skills", "web/: dashboard.js · er.js · host.js · ECharts", "sandbox/: Seatbelt profiles", "defaults.json (+ local defaults.local.json)", "about/: changelog · licenses"),
  T("Bundled Python runtime", "python-build-standalone 3.12", "pandas · duckdb · pyarrow", "openpyxl · calamine · sqlglot", "pg8000 · pymysql and other database drivers"),
)
EXT_EN = T("External services",
  T("Model services (OpenAI-compatible)", "New API · vLLM · Ollama", "Called by the core over HTTPS / SSE"),
  T("MinerU document parsing server", "OCR of scanned PDFs / images", "The core uploads scanned pages over HTTP"),
  T("Databases", "PostgreSQL · MySQL · SQL Server", "Oracle · ClickHouse", "SQLite · DuckDB files", "Read-only access from the kernel's drivers, optionally through SSH tunnels"),
  T("Chrome", "Web search · browser automation", "The core uses the DevTools Protocol (CDP)"),
  T("MCP servers", "Called by the core over stdio / HTTP"),
  T("Local apps (macOS)", "DataPilot Computer Use helper (DSH; Accessibility / Screen Recording)", "Microsoft Excel: Apple Events scripting", "LibreOffice: render / convert / recalculate documents"),
  T("System credentials", "macOS Keychain · Windows Credential Manager", "Read and written by the core; the UI never sees plaintext"),
)
STORE_EN = T("Local storage",
  T("App data (AppSupport/DataPilot)", "config.json · app.sqlite · index.sqlite", "sessions/ · memory/ · memory-pending/ · ocr-cache/", "backups/ · logs/"),
  T("Project folder /.datapilot", "DuckDB data · dashboards · project memory"),
)
ROOT_EN = T(f"DataPilot {VERSION}", UI_EN, CORE_EN, KERNEL_EN, EXT_EN, STORE_EN)

# ---------------- XMind (Chinese and English, one file each) ----------------
def topic(n):
    if isinstance(n, str):
        return {"id": uuid.uuid4().hex, "class": "topic", "title": n}
    t = {"id": uuid.uuid4().hex, "class": "topic", "title": n["t"]}
    if n["c"]:
        t["children"] = {"attached": [topic(c) for c in n["c"]]}
    return t

def shape(n):
    return 0 if isinstance(n, str) else [len(n["c"])] + [shape(c) for c in n["c"]]
assert shape(ROOT) == shape(ROOT_EN), "English tree must mirror the Chinese one"

def write_xmind(tree, sheet_title, name):
    root = topic(tree)
    root["structureClass"] = "org.xmind.ui.map.unbalanced"
    content = [{"id": uuid.uuid4().hex, "class": "sheet", "title": sheet_title, "rootTopic": root, "topicPositioning": "fixed"}]
    with zipfile.ZipFile(os.path.join(OUT, name), "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("content.json", json.dumps(content, ensure_ascii=False))
        z.writestr("metadata.json", json.dumps({"creator": {"name": "DataPilot", "version": VERSION}}))
        z.writestr("manifest.json", json.dumps({"file-entries": {"content.json": {}, "metadata.json": {}}}))

def md_lines(n, d=0):
    """root #, layer ##, group ###, items as bullets"""
    title, kids = (n, []) if isinstance(n, str) else (n["t"], n["c"])
    out = ["", "#" * (d + 1) + " " + title, ""] if d < 3 else ["  " * (d - 3) + "- " + title]
    for c in kids: out += md_lines(c, d + 1)
    return out

def write_md(tree, name, note):
    text = note + "\n" + "\n".join(md_lines(tree))
    while "\n\n\n" in text: text = text.replace("\n\n\n", "\n\n")
    open(os.path.join(OUT, name), "w", encoding="utf-8").write(text.strip() + "\n")

write_md(ROOT, "DataPilot-架构.md", "<!-- 由 scripts/gen_arch_diagram.py 生成，与 DataPilot-架构.xmind 同一棵树；不要手改 -->")
write_md(ROOT_EN, "DataPilot-Architecture-EN.md", "<!-- Generated by scripts/gen_arch_diagram.py from the same tree as DataPilot-Architecture-EN.xmind; do not edit by hand -->")
write_xmind(ROOT, "DataPilot 软件架构", "DataPilot-架构.xmind")
write_xmind(ROOT_EN, "DataPilot Architecture", "DataPilot-Architecture-EN.xmind")
print("ok", W, round(H))
