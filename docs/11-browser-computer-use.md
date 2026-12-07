# 11 · 浏览器、MCP 与 Computer Use

原则：**优先结构化（文本）控制，截图+坐标为补充**。DeepSeek / Qwen 文本模型没有视觉能力，因此浏览器与桌面都提供“元素树 + ref”路径；Qwen-VL 等视觉模型可额外使用截图坐标。

## 1. 网页获取 `web_fetch`
- 跟随全局代理设置（设置 → 通用，默认跟随系统/PAC，代理失败自动直连重试）抓取；受「联网」开关控制；需要 JS 渲染的页面可加 `render:true` 用本机 Chrome 渲染（见 15-web-search.md）；HTML → 文本，包裹在 `<untrusted_web_content>` 中（提示注入防护）。
- 页面 `<table>` 自动保存为 `uploads/web_table_*.csv`；链接若是 csv/xlsx/json/parquet 直接下载到 uploads/。之后 `data_import`。
- 风险级别 network：询问模式下需审批，可设“总是允许”或按域名规则允许。

## 2. 内置浏览器 `browser`
- 实现：`datapilot-core/src/tools/browser.rs`，通过 CDP 驱动本机无头 Chrome（独立用户数据目录，与日常浏览器隔离，保留登录态）；每个会话一个标签页；检查器“浏览器”页显示最新截图。
- 交互方式借鉴 playwright-mcp 的 **snapshot + ref**：注入 JS（snapshot 脚本）枚举可见的可交互元素，打上 `data-dp-ref="eN"`，返回“`[e12] button "下一页"`”式列表 + 可见文本。模型用 `click(ref)` / `type(ref,text,submit)` / `select(ref,value)` 操作，无需坐标。
- 动作：`navigate snapshot click type select scroll back extract_tables screenshot`。
- 风险分级：snapshot/scroll/back/extract/screenshot 只读；navigate/click 为 network；type/select 为 external（可能提交表单）→ 默认需审批。
- 域名允许列表：设置 → 扩展。
- `extract_tables` 把页面表格存为 CSV 到 uploads/。

## 3. MCP 客户端
- 实现：`Extensions/MCP.swift`（自研最小 JSON-RPC 客户端：initialize → tools/list → tools/call；stdio 与 Streamable HTTP）。
- 设置 → 扩展 → “添加 Playwright MCP（本机 Chrome）”一键添加 `npx @playwright/mcp@latest`；也可添加任意 stdio/HTTP 服务器。
- 工具注册为 `mcp__<server>__<tool>`，风险 external（MCP 服务器在沙箱外运行）→ 默认逐次审批，可设“总是允许”。输出包裹 `<untrusted_tool_output>`。

## 4. Computer Use `computer`（默认关闭，0.3.0 重写）
- **结构**：
  - 原生层用 DeepSeek Harness 的 macOS Computer Use 组件（MIT，commit 841f76d3，放在 `third_party/dsh-cua-macos`，改名为「DataPilot Computer Use」）。
  - `scripts/build_cua_helper.sh` 编译并签名为独立的 `DataPilot Computer Use.app`，打包时放进 `DataPilot.app/Contents/Helpers/`。
  - 系统权限（辅助功能 / 屏幕录制）授予这个组件，不授予 DataPilot 本身。
- **宿主层**：`datapilot-core/src/tools/computer.rs`。
  - 每个对话启动一个组件的 stdio 代理，用 JSON 行通信（`{id, method, params}` → `{id, result | error}`）。
  - 应用句柄、窗口、快照编号、截图尺寸都由宿主保存，模型看不到。
  - 停止回合时直接结束这个连接，组件随即取消正在进行的操作，并松开按住的键和鼠标键。
  - 对话关闭时也结束连接。
- **模型接口**（参照 Codex 的风格：按应用名操作，后台进行，不抢用户的鼠标）：
  - `list_apps`（带 `query` 时搜索已安装的应用）、`get_app_state`（控件树 + 编号；视觉模型另附窗口截图）。
  - 按控件编号：`click`、`set_value`、`select_text`、`perform_action`。
  - 键盘与鼠标：`type_text`、`paste`、`press_key`、`scroll`、`drag`；另有 `activate`、`wait`。
  - `steps`：一次最多执行 20 步，遇到失败就停止。
  - 会改变界面的操作执行完后，自动返回控件树差异（视觉模型再附一张新截图）。
  - 未运行的应用会自动在后台启动，并等待它的窗口出现。
  - 坐标相对于应用窗口：`relative1000` 取 0–1000，`absolutePixels` 用最近一张截图的像素。
- **授权**：
  - 每个应用在一个对话里第一次使用时弹出卡片，可选「本对话允许 / 总是允许 / 拒绝」。授权按组件给出的 authorization id 识别，即应用的代码身份。
  - 「总是允许」保存在 `computer_apps.json`，可以在 设置 → 扩展 → Computer Use 中撤销。
  - 用户拒绝后，本对话内不会再询问这个应用。
- **安全**：
  - 会改变界面的操作属于 external 风险，按权限模式审批；计划模式禁止，子 agent 不可用。
  - 每轮改变状态的操作有上限（`computerMaxStepsPerTurn`，默认 40）。
  - 拒绝操作：浏览器（网页一律用 browser 工具）、钥匙串、密码管理器、系统设置，以及 DataPilot 自己。
  - 提示词 `prompts/computer_use.md` 只在开启时加入，本地模型用英文版。内容包括：哪些操作要先问用户、哪些交给用户自己做、出现密码框或安全输入、意外弹窗、锁屏、用户正在操作时立即停止；还有各错误码的处理方式。
  - **⌃⌥⎋ 急停**：Tauri 全局快捷键，其他应用在前台时也有效，停止所有正在运行的对话。
- **与 0.2.0 的区别**：
  - 0.2.0 只能读前台应用、用全局 CGEvent 模拟输入。现在可以指定应用和窗口；输入直接投递给目标进程，不移动用户的鼠标。
  - 执行操作后自动返回差异；改为按应用授权；支持批量执行步骤。
- **Excel 脚本接口**（`sheet_read` / `sheet_write` / `sheet_format`，`tools/excel.applescript`）：
  - Codex 用 Excel 插件做结构化读写，在 macOS 上对应的是 Excel 的 AppleScript 接口：直接读写单元格，不需要前台、名称框或粘贴。
  - `sheet_write` 遇到非空的目标区域会拒绝写入（除非 `overwrite`），写完自动读回。
  - `sheet_format` 可设数字格式、加粗、填充、字体颜色、对齐、换行、自动列宽、筛选、排序、冻结表头。
  - 图表不走脚本（Excel 的图表 AppleScript 不稳定），改用 openpyxl 在文件里生成原生图表。
  - 应用需要 Apple Events 权限（`entitlements.plist` + `NSAppleEventsUsageDescription`），第一次使用时系统会询问是否允许控制 Excel。
- **Windows**：暂时隐藏这个工具，计划在 0.3.x 接入 DSH 的 C# 组件。
