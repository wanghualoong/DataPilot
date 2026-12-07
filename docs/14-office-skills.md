# 14 · Word / Excel / PPT / PDF

## 内置 skills
`Resources/skills/{docx,xlsx,pptx,pdf}` 来自 anthropics/skills（commit `2c5958e`，Apache-2.0，各目录保留 `LICENSE.txt`）。仅在 SKILL.md 开头加了一段“DataPilot environment”说明（按 Apache §4 标注已修改）：
- 优先用内置 Python 库：python-docx、python-pptx、openpyxl、XlsxWriter、pypdf、pdfplumber、pypdfium2、reportlab、lxml、defusedxml。
- node（docx-js / pptxgenjs）、pandoc、Poppler、markitdown **不打包**（GPL/MPL 或体积大）；本机装了才用，否则跳过并说明。
- LibreOffice 不打包，由 `office` 工具按需使用（见下）；技能里原来调用 `soffice` / `recalc.py` / `thumbnail.py` 的步骤都改成调用 `office` 工具（沙箱里不能启动 soffice）。
- 同名时内置 skill 优先于 `~/.claude/skills`、`~/.codex/skills` 中的外部 skill。

## 读取与导入
- `read_file` 直接读 .docx / .pptx / .pdf / .xlsx：内核 `extract_text` 操作（`Resources/kernel/dataagent/office.py`）转成 Markdown（标题、列表、表格；PPT 按页 `<!-- Slide N -->`；PDF 可用 `pages: "1-5"`）。
- `data_import` 可导入 .docx / .pdf / .pptx 中的表格（每个表格一张 DuckDB 表，`<文件名>_t<序号>`）。

## 体积
内置 Python 从 305MB 增至约 396MB（主要是 lxml、Pillow、cryptography、pypdfium2）。markitdown 因依赖 onnxruntime（约 60MB）未内置。

## 图表导出 PNG（chart_create save_png）
`chart_create` 的可选参数 `save_png: "文件名.png"`：用内置的 ECharts 渲染页（`Resources/web/index.html`）在 headless Chrome 里画同一张图，按 2 倍分辨率导出 PNG，保存到 `exports/`（项目模式下为 `outputs/`）。导出的图片可以直接插入 Word / PPT（docx / pptx skill）。测试：`DP_LIVE_CHROME=1 swift test --filter liveChartPNG`。

## 生成后的检查：`office` 工具（0.3.0）
参考 Claude 的 docx / pptx 技能和 DSH 的 office skill：先用 python-docx / python-pptx / openpyxl 生成文件，再用 LibreOffice 渲染出来逐页检查。
- `render`：docx / pptx / xlsx 先转成 PDF，再由内核 `office_render` 用 pypdfium2 渲染成 JPEG（每页约 1100 px 宽，默认最多 6 页、最多 12 页，用 `pages` 指定页码），同时附上每页文字。视觉模型能直接看到图片；非视觉模型只拿到文字和页数。工具卡片里显示页面图片。
- `convert`：doc→docx、ppt→pptx、xls→xlsx，或转成 pdf。结果存到 outputs/（无项目时存到工作区），同名文件不覆盖，自动改名。
- `recalc`：用 `xlsx:Calc Office Open XML` 重新保存一份（配置里设为加载时总是重算），内核 `office_formulas` 列出错误单元格（`#REF!`、`#DIV/0!`、`#NAME?` …）和重算后仍为空的公式单元格。`save=true` 时保存带计算结果的文件：工作区 / outputs 里的文件原地替换，项目原始文件不动，另存一份到 outputs/。
- **LibreOffice 从哪来**（`datapilot-core/src/office.rs`）：
  - 先找本机已装的：`/Applications`、`~/Applications`、Windows 的 Program Files。
  - 都没有时弹出 `office_install` 卡片，用户同意后从 download.documentfoundation.org 下载官方安装包，装到数据目录的 `libreoffice/`。
    - 下载时按官方公布的 SHA-256 校验；macOS 再检查签名，必须是 The Document Foundation 的团队 ID `7P5S3ZLCN7`；Windows 用 MSI 管理员安装（`msiexec /a`），不写注册表。
    - 下载前检查剩余空间（约 2 GB）。
  - 设置 → 通用 → LibreOffice 也可以手动安装（RPC `office/status`、`office/install`）。本地模式下不下载。
- **运行方式**：
  - 同一时间只运行一个 soffice，使用独立的配置目录（`libreoffice-profile/`）。
  - macOS 上在 Seatbelt 里运行：禁止 TCP / UDP 外连；只能执行 LibreOffice 自己的程序；/Users 下只能读工作区、项目和字体；只能写工作区和临时目录。
  - 停止回合时会结束 soffice 进程；超时 240 秒。
- 测试：`office::tests`（下载地址、校验值解析、沙箱规则）；需要真实 LibreOffice 的 `real_soffice`、`real_unpack`、`tests/office.rs`（`DP_SOFFICE=…/soffice cargo test --release -- --ignored`）。
