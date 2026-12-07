# DataPilot Computer Use helper (vendored from DeepSeek Harness)

macOS helper application used by DataPilot's `computer` tool: accessibility tree with element ids and diffs,
window-directed (background) pointer and keyboard input, per-window ScreenCaptureKit screenshots, clipboard-restoring
paste, session-lock checks, held-input cleanup. It runs as its own signed `.app` so macOS attributes the
Accessibility and Screen Recording permissions to "DataPilot Computer Use".

## Origin

- Source: [deepseek-ai/deepseek-harness](https://github.com/deepseek-ai/deepseek-harness)
  `packages/experimental/cua-macos/native`, commit `841f76d3` (2026-11-28), MIT (`LICENSE`, Copyright (c) 2026 DeepSeek).
- Parts of it adapt trycua/cua `cua-driver` (MIT, `LICENSE.cua-driver`, see `upstream.json`); icon adapted from
  Lucide (ISC, `LICENSE.computer-use-icon`).
- Copied: `Sources/`, `tests/swift/`, `Package.swift`, `Info.plist`, `protocol.schema.json`, `upstream.json`, licenses, icon.
  Not copied: TypeScript host packages, Node build scripts, Python e2e harness, READMEs.

## DataPilot changes

Identity only (no behaviour change yet):
- bundle id `io.github.datapilot.computer-use`, executable `datapilot-cua`, display name "DataPilot Computer Use",
  icon file `ComputerUse.icns`, SwiftPM package `DataPilotCUA`;
- standalone copy under `~/Library/Application Support/DataPilot/Computer Use/`, runtime directory
  `/tmp/datapilot-cua-<uid>`, clipboard owner type and dispatch-queue labels renamed.

Further changes are listed here as they are made.

## Build and test

```bash
xcrun swift build --package-path third_party/dsh-cua-macos --scratch-path build/cua-scratch -c release --product datapilot-cua
xcrun swift test  --package-path third_party/dsh-cua-macos --scratch-path build/cua-scratch --disable-xctest --enable-swift-testing
```
