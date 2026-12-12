# Avocet (`.avo`) Extension for VS Code & Cursor

Official zero-dependency IDE extension connecting **VS Code** and **Cursor** directly to the single-binary `avocet` toolchain (`avocet lsp`, `avocet mcp`, `avocet fmt`, and Cranelift JIT inline tests).

## Features

- **TextMate Syntax Highlighting (`syntaxes/avocet.tmLanguage.json`)**:
  - Distinct highlighting for contracts (`requires`, `ensures`, `invariant`, `old`, `result`), inline `test` blocks, string interpolation (`"val={x:.2}"`), nested `/* /* ... */ */` comments, and visual warnings for forbidden syntax (`;`, `::`, `&&`, `||`).
- **Built-in `avocet lsp` Integration (Zero External npm Dependencies)**:
  - Real-time diagnostics with conflict spans (`E2041`, `E2042`, `E4001`, `E4012`, `W9001`, ...)
  - Hover displaying inferred local types, function signatures, `requires`/`ensures` contracts, and struct `invariant`s
  - Go to Definition across local bindings and imported modules
  - Workspace-wide symbol search with `Ctrl+T` (`Cmd+T` on macOS)
  - Context-aware dot completion (struct fields/methods, enum variants, imported modules)
  - AI-JSON deterministic Quick Fix (`CodeAction`) patches
  - Executable inline `test` CodeLens (`▶ Run test "..."`) powered by Cranelift JIT
  - Canonical `avocet fmt` document formatting & outline symbols
- **Automatic `avocet mcp` Integration (VS Code & Cursor)**:
  - Native `vscode.lm.registerMcpServerDefinitionProvider("avocet.mcp")` registration on VS Code 1.99+
  - `Avocet: Configure MCP Server for VS Code / Cursor` adds a stdio Avocet entry to `.vscode/mcp.json` and `.cursor/mcp.json`. It preserves existing entries and reports files it cannot parse as JSON.

## Installing / Testing Locally

1. Ensure the `avocet` binary is on `PATH` (or set `"avocet.binaryPath"` in Settings).
2. Side-load in VS Code or Cursor:
   ```bash
   code --extensionDevelopmentPath=./tools/vscode-avocet
   # or for Cursor:
   cursor --extensionDevelopmentPath=./tools/vscode-avocet
   ```
3. To package a `.vsix` archive for Marketplace / OpenVSX publishing:
   ```bash
   cd tools/vscode-avocet
   npx @vscode/vsce package
   ```

Run `npm --prefix tools/vscode-avocet test` from the repository root to check MCP configuration merges.
