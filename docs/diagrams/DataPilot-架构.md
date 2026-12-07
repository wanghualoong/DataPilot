<!-- 由 scripts/gen_arch_diagram.py 生成，与 DataPilot-架构.xmind 同一棵树；不要手改 -->

# DataPilot 0.3.0

## 界面层 · apps/desktop（Tauri 2 + React，Mac / Windows 共用）

### Tauri 壳（src-tauri）

- core.rs：启动 / 崩溃重启核心
- newapi_login.rs：网关登录窗口
- folder_picker.rs：Windows 文件夹选择
- 插件：对话框 · 通知 · 打开文件

### 聊天界面

- 侧栏：会话 · 项目 · 搜索 · 网关账号
- 消息流 · 工具卡片
- 审批 / 计划 / 提问卡
- 输入框：斜杠命令 · @表 · 插话
- 引导页 · 登录并选择 Key

### 检查器与设置

- 检查器：数据 · ER 图 · 数据库连接
- 看板 · 记忆 · 任务 · 文件
- 设置：模型服务 · 角色 · 通用 · 权限
- 扩展 · 备份 · 关于
- 原页对照（OCR）

### 状态与协议

- store.ts（zustand）
- transport.ts：请求 / 事件
- protocol/*.ts：由 schema 生成
- iframe：看板 · 图表 · ER 图
- dev-bridge：WebSocket（端到端测试）

## 核心层 · datapilot-core（Rust，stdio JSON-RPC）

### RPC 服务

- server.rs / server_ui.rs
- 100 个方法 + agent/event 事件流
- config · secret · session · project
- kernel/call 转发到数据内核

### Agent 循环

- agent.rs：多步工具循环 · 长回复自动续写
- llm.rs：OpenAI 兼容 SSE · 代理 / PAC · 限流重试
- prompt.rs：系统提示 + Skills + 条件规则
- 每轮上下文只追加（保留服务端前缀缓存）
- compact.rs 压缩 · notes.rs 笔记
- subagent.rs 子代理
- permissions.rs：审批模式 / 规则

### 工具 tools/（41 个）

- 数据：sql_query · data_import · python
- 数据库：db_query · db_schema · db_extract
- 看板：chart_create · dashboard_*
- 联网：web_search · web_fetch · browser
- 文件 · 任务 · 记忆 · ask_user · skill · save_copy
- office：渲染页面检查排版 · 转换 · 重算公式
- 本地模型用英文说明 · 超长结果存 tool-results/
- computer（仅 macOS）：DSH 辅助程序 · 按应用授权 · Excel 脚本读写 / 格式

### 记忆

- memory.rs：主题文件（MEMORY.md 超长时保留核心口径和常用条目）
- recall.rs：在全部记忆里检索 + 按使用次数和新旧排序
- extract.rs：回合后抽取 · 失败存盘重试
- dream.rs：离线整理
- worklog.rs：跨对话（操作记录 · 对话摘要 · 最近的对话）
- history_search → history_get（默认只看本项目）

### 会话与数据层

- session.rs：对话记录
- snapshots.rs：回合快照 / 回退
- ui.rs：app.sqlite（会话 / 项目）
- index.rs：index.sqlite（消息 · 记忆 · 操作记录 · 对话摘要）
- backup.rs 备份 · source_sync.rs

### 外部服务客户端

- docparse.rs：MinerU 文档识别
- chrome.rs：Chrome DevTools
- office.rs：LibreOffice（按需下载 · 沙箱运行）
- mcp.rs：MCP 客户端 · tool_search 按需加载
- ssh_tunnel.rs：SSH 隧道
- newapi.rs（Key · 账号名）· model_sync.rs · model_table.rs
- defaults.rs：内置默认值

### 平台与安全

- kernel.rs：内核进程管理
- sandbox/：Seatbelt（macOS）
- AppContainer + Job（Windows）
- secrets.rs：钥匙串 / 凭据管理器
- platform/：macOS · Windows 适配
- log.rs：日志与诊断

## 数据内核层 · Resources/kernel（Python，运行在沙箱中）

### Python 数据内核

- kernel.py：JSON-lines 协议
- engine.py：DuckDB 查询 · 派生表 · 导出
- importer.py：CSV / Excel / Parquet / JSON
- connectors.py + dbops.py：7 种数据库
- relations.py 表关系 · sqlguard.py 只读校验
- profile.py 画像 · compare.py 对比
- ocr.py 识别合并 · office.py 文档读取

### Resources 资源

- prompts/：提示词
- skills/：内置 13 个 Skill
- web/：dashboard.js · er.js · host.js · ECharts
- sandbox/：Seatbelt 规则
- defaults.json（+ 本地 defaults.local.json）
- about/：更新日志 · 许可

### 内置 Python 运行时

- python-build-standalone 3.12
- pandas · duckdb · pyarrow
- openpyxl · calamine · sqlglot
- pg8000 · pymysql 等数据库驱动

## 外部服务

### 模型服务（OpenAI 兼容）

- New API · vLLM · Ollama
- 核心经 HTTPS / SSE 调用

### MinerU 文档识别服务器

- 扫描版 PDF / 图片 OCR
- 核心经 HTTP 上传扫描页

### 数据库

- PostgreSQL · MySQL · SQL Server
- Oracle · ClickHouse
- SQLite · DuckDB 文件
- 内核经驱动只读访问，可走 SSH 隧道

### Chrome

- 网页搜索 · 浏览器自动化
- 核心经 DevTools 协议（CDP）

### MCP 服务器

- 核心经 stdio / HTTP 调用

### 本机应用（仅 macOS）

- DataPilot Computer Use 辅助程序（DSH，辅助功能 / 屏幕录制）
- Microsoft Excel：Apple Events 脚本接口
- LibreOffice：文档渲染 / 转换 / 重算

### 系统凭据

- macOS 钥匙串 · Windows 凭据管理器
- 核心读写，界面拿不到明文

## 本机存储

### 应用数据（AppSupport/DataPilot）

- config.json · app.sqlite · index.sqlite
- sessions/ · memory/ · memory-pending/ · ocr-cache/
- backups/ · logs/

### 项目文件夹 /.datapilot

- DuckDB 数据 · 看板 · 项目记忆
