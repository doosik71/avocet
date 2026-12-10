"use strict";

const vscode = require("vscode");
const cp = require("child_process");
const fs = require("fs");
const path = require("path");

/**
 * Zero-dependency LSP 3.17 stdio client speaking `Content-Length` framed JSON-RPC
 * directly to `avocet lsp`.
 */
class AvocetLspClient {
  constructor(binaryPath, workspaceRoot, output, diagnostics) {
    this.binaryPath = binaryPath;
    this.workspaceRoot = workspaceRoot;
    this.output = output;
    this.diagnostics = diagnostics;
    this.proc = null;
    this.buffer = Buffer.alloc(0);
    this.nextId = 1;
    this.pending = new Map();
    this.ready = false;
    this.capabilities = {};
  }

  async start() {
    if (this.proc) {
      return;
    }
    const args = ["lsp"];
    if (this.workspaceRoot) {
      args.push("--workspace", this.workspaceRoot);
    }
    this.output.appendLine(`[avocet-lsp] starting: ${this.binaryPath} ${args.join(" ")}`);
    this.proc = cp.spawn(this.binaryPath, args, {
      cwd: this.workspaceRoot || undefined,
      stdio: ["pipe", "pipe", "pipe"],
    });

    this.proc.stdout.on("data", (chunk) => this._onData(chunk));
    this.proc.stderr.on("data", (chunk) => {
      this.output.append(`[avocet-lsp stderr] ${chunk.toString("utf8")}`);
    });
    this.proc.on("exit", (code, signal) => {
      this.output.appendLine(`[avocet-lsp] exited (code=${code}, signal=${signal})`);
      this.ready = false;
      this.proc = null;
      for (const [, entry] of this.pending) {
        entry.reject(new Error("avocet lsp process exited"));
      }
      this.pending.clear();
    });
    this.proc.on("error", (err) => {
      this.output.appendLine(`[avocet-lsp] failed to start: ${err.message}`);
      vscode.window.showErrorMessage(
        `Failed to start Avocet LSP ('${this.binaryPath}'): ${err.message}. Configure 'avocet.binaryPath' in settings.`
      );
    });

    const rootUri = this.workspaceRoot
      ? vscode.Uri.file(this.workspaceRoot).toString()
      : null;

    const result = await this.sendRequest("initialize", {
      processId: process.pid,
      rootUri,
      workspaceFolders: (vscode.workspace.workspaceFolders || []).map((folder) => ({
        name: folder.name,
        uri: vscode.Uri.file(folder.uri.fsPath).toString(),
      })),
      capabilities: {
        textDocument: {
          hover: { contentFormat: ["markdown", "plaintext"] },
          completion: { completionItem: { snippetSupport: false } },
          codeAction: { codeActionLiteralSupport: { codeActionKind: { valueSet: ["quickfix"] } } },
        },
      },
    });
    this.capabilities = result?.capabilities || {};
    this.sendNotification("initialized", {});
    this.ready = true;
    this.output.appendLine("[avocet-lsp] initialized and ready.");
  }

  async stop() {
    if (!this.proc) {
      return;
    }
    try {
      await this.sendRequest("shutdown", null);
      this.sendNotification("exit", null);
    } catch (_) {
      // Ignore shutdown errors if process already closed.
    }
    if (this.proc) {
      this.proc.kill();
      this.proc = null;
    }
    this.ready = false;
  }

  sendRequest(method, params) {
    if (!this.proc || !this.proc.stdin.writable) {
      return Promise.reject(new Error("avocet lsp is not running"));
    }
    const id = this.nextId++;
    const payload = { jsonrpc: "2.0", id, method, params };
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this._writeMessage(payload);
    });
  }

  sendNotification(method, params) {
    if (!this.proc || !this.proc.stdin.writable) {
      return;
    }
    this._writeMessage({ jsonrpc: "2.0", method, params });
  }

  _writeMessage(msg) {
    const json = JSON.stringify(msg);
    const body = Buffer.from(json, "utf8");
    const header = Buffer.from(`Content-Length: ${body.length}\r\n\r\n`, "ascii");
    this.proc.stdin.write(Buffer.concat([header, body]));
  }

  _onData(chunk) {
    this.buffer = Buffer.concat([this.buffer, chunk]);
    while (true) {
      const sep = this.buffer.indexOf("\r\n\r\n");
      if (sep === -1) {
        return;
      }
      const headerText = this.buffer.slice(0, sep).toString("ascii");
      const match = /Content-Length:\s*(\d+)/i.exec(headerText);
      if (!match) {
        this.buffer = this.buffer.slice(sep + 4);
        continue;
      }
      const length = parseInt(match[1], 10);
      const totalNeeded = sep + 4 + length;
      if (this.buffer.length < totalNeeded) {
        return;
      }
      const bodyBytes = this.buffer.slice(sep + 4, totalNeeded);
      this.buffer = this.buffer.slice(totalNeeded);
      try {
        const msg = JSON.parse(bodyBytes.toString("utf8"));
        this._handleIncoming(msg);
      } catch (err) {
        this.output.appendLine(`[avocet-lsp] JSON parse error: ${err.message}`);
      }
    }
  }

  _handleIncoming(msg) {
    if (Object.prototype.hasOwnProperty.call(msg, "id") && !msg.method) {
      const entry = this.pending.get(msg.id);
      if (entry) {
        this.pending.delete(msg.id);
        if (msg.error) {
          entry.reject(new Error(msg.error.message || "LSP error"));
        } else {
          entry.resolve(msg.result);
        }
      }
      return;
    }

    if (msg.method === "textDocument/publishDiagnostics" && msg.params) {
      const uri = vscode.Uri.parse(msg.params.uri);
      const converted = (msg.params.diagnostics || []).map(toVsDiagnostic);
      this.diagnostics.set(uri, converted);
    } else if (msg.method === "window/showMessage" && msg.params) {
      const text = msg.params.message || "";
      this.output.appendLine(`[avocet] ${text}`);
      if (msg.params.type === 1) {
        vscode.window.showErrorMessage(text);
      } else if (msg.params.type === 2) {
        vscode.window.showWarningMessage(text);
      } else {
        vscode.window.showInformationMessage(text);
      }
    }
  }
}

function toVsRange(r) {
  return new vscode.Range(
    new vscode.Position(r.start.line, r.start.character),
    new vscode.Position(r.end.line, r.end.character)
  );
}

function toLspRange(r) {
  return {
    start: { line: r.start.line, character: r.start.character },
    end: { line: r.end.line, character: r.end.character },
  };
}

function toVsDiagnostic(d) {
  const sev =
    d.severity === 1
      ? vscode.DiagnosticSeverity.Error
      : d.severity === 2
        ? vscode.DiagnosticSeverity.Warning
        : vscode.DiagnosticSeverity.Information;
  const diag = new vscode.Diagnostic(toVsRange(d.range), d.message, sev);
  diag.code = d.code;
  diag.source = d.source || "avocet";
  if (Array.isArray(d.relatedInformation)) {
    diag.relatedInformation = d.relatedInformation.map(
      (ri) =>
        new vscode.DiagnosticRelatedInformation(
          new vscode.Location(vscode.Uri.parse(ri.location.uri), toVsRange(ri.location.range)),
          ri.message
        )
    );
  }
  return diag;
}

function mapCompletionKind(k) {
  const map = {
    2: vscode.CompletionItemKind.Method,
    3: vscode.CompletionItemKind.Function,
    5: vscode.CompletionItemKind.Field,
    6: vscode.CompletionItemKind.Variable,
    8: vscode.CompletionItemKind.Interface,
    9: vscode.CompletionItemKind.Module,
    13: vscode.CompletionItemKind.Enum,
    14: vscode.CompletionItemKind.Keyword,
    20: vscode.CompletionItemKind.EnumMember,
    21: vscode.CompletionItemKind.Constant,
    22: vscode.CompletionItemKind.Struct,
    25: vscode.CompletionItemKind.TypeParameter,
  };
  return map[k] || vscode.CompletionItemKind.Text;
}

function mapSymbolKind(k) {
  const map = {
    6: vscode.SymbolKind.Method,
    10: vscode.SymbolKind.Enum,
    11: vscode.SymbolKind.Interface,
    12: vscode.SymbolKind.Function,
    14: vscode.SymbolKind.Constant,
    23: vscode.SymbolKind.Struct,
  };
  return map[k] || vscode.SymbolKind.Object;
}

function getWorkspaceRoot() {
  const folders = vscode.workspace.workspaceFolders;
  return folders && folders.length > 0 ? folders[0].uri.fsPath : null;
}

function getConfig() {
  const cfg = vscode.workspace.getConfiguration("avocet");
  return {
    binaryPath: cfg.get("binaryPath", "avocet"),
    lspEnabled: cfg.get("lsp.enabled", true),
    mcpAutoRegister: cfg.get("mcp.autoRegister", true),
    mcpTransport: cfg.get("mcp.transport", "stdio"),
    mcpHttpBind: cfg.get("mcp.httpBind", "127.0.0.1:8765"),
    formatOnSave: cfg.get("formatOnSave", false),
  };
}

function buildMcpArgs(cfg, workspaceRoot) {
  const args = ["mcp", "--transport", cfg.mcpTransport];
  if (cfg.mcpTransport === "http") {
    args.push("--bind", cfg.mcpHttpBind);
  }
  if (workspaceRoot) {
    args.push("--workspace", workspaceRoot);
  }
  return args;
}

async function writeIdeMcpConfigs(cfg, workspaceRoot, output) {
  if (!workspaceRoot) {
    vscode.window.showWarningMessage("Open a workspace folder before configuring Avocet MCP.");
    return;
  }
  const args = buildMcpArgs(cfg, workspaceRoot);
  const targets = [
    { dir: ".vscode", file: "mcp.json", rootKey: "servers" },
    { dir: ".cursor", file: "mcp.json", rootKey: "mcpServers" },
  ];

  const written = [];
  for (const t of targets) {
    const dirPath = path.join(workspaceRoot, t.dir);
    const filePath = path.join(dirPath, t.file);
    fs.mkdirSync(dirPath, { recursive: true });
    let doc = {};
    if (fs.existsSync(filePath)) {
      try {
        doc = JSON.parse(fs.readFileSync(filePath, "utf8"));
      } catch (_) {
        doc = {};
      }
    }
    if (!doc[t.rootKey] || typeof doc[t.rootKey] !== "object") {
      doc[t.rootKey] = {};
    }
    doc[t.rootKey].avocet = {
      command: cfg.binaryPath,
      args,
    };
    fs.writeFileSync(filePath, JSON.stringify(doc, null, 2) + "\n", "utf8");
    written.push(path.join(t.dir, t.file));
  }
  const msg = `Configured Avocet MCP in ${written.join(" and ")}.`;
  output.appendLine(`[avocet-mcp] ${msg}`);
  vscode.window.showInformationMessage(msg);
}

let activeClient = null;

async function activate(context) {
  const output = vscode.window.createOutputChannel("Avocet");
  const diagnostics = vscode.languages.createDiagnosticCollection("avocet");
  context.subscriptions.push(output, diagnostics);

  const cfg = getConfig();
  const workspaceRoot = getWorkspaceRoot();
  const selector = { language: "avocet", scheme: "file" };

  if (cfg.lspEnabled) {
    activeClient = new AvocetLspClient(cfg.binaryPath, workspaceRoot, output, diagnostics);
    try {
      await activeClient.start();
    } catch (err) {
      output.appendLine(`[avocet-lsp] startup error: ${err.message}`);
    }
  }

  const syncOpenDoc = (doc) => {
    if (!activeClient || !activeClient.ready || doc.languageId !== "avocet") {
      return;
    }
    activeClient.sendNotification("textDocument/didOpen", {
      textDocument: {
        uri: doc.uri.toString(),
        languageId: "avocet",
        version: doc.version,
        text: doc.getText(),
      },
    });
  };

  for (const doc of vscode.workspace.textDocuments) {
    syncOpenDoc(doc);
  }

  context.subscriptions.push(
    vscode.workspace.onDidOpenTextDocument(syncOpenDoc),
    vscode.workspace.onDidChangeTextDocument((e) => {
      if (!activeClient || !activeClient.ready || e.document.languageId !== "avocet") {
        return;
      }
      activeClient.sendNotification("textDocument/didChange", {
        textDocument: { uri: e.document.uri.toString(), version: e.document.version },
        contentChanges: [{ text: e.document.getText() }],
      });
    }),
    vscode.workspace.onDidSaveTextDocument(async (doc) => {
      if (!activeClient || !activeClient.ready || doc.languageId !== "avocet") {
        return;
      }
      activeClient.sendNotification("textDocument/didSave", {
        textDocument: { uri: doc.uri.toString() },
        text: doc.getText(),
      });
      if (getConfig().formatOnSave) {
        await vscode.commands.executeCommand("avocet.formatDocument");
      }
    }),
    vscode.workspace.onDidCloseTextDocument((doc) => {
      if (!activeClient || !activeClient.ready || doc.languageId !== "avocet") {
        return;
      }
      activeClient.sendNotification("textDocument/didClose", {
        textDocument: { uri: doc.uri.toString() },
      });
    })
  );

  // Language Feature Providers forwarded to `avocet lsp`
  context.subscriptions.push(
    vscode.languages.registerHoverProvider(selector, {
      async provideHover(doc, pos) {
        if (!activeClient || !activeClient.ready) return null;
        const res = await activeClient.sendRequest("textDocument/hover", {
          textDocument: { uri: doc.uri.toString() },
          position: { line: pos.line, character: pos.character },
        });
        if (!res || !res.contents) return null;
        const md = new vscode.MarkdownString(res.contents.value || String(res.contents));
        return new vscode.Hover(md, res.range ? toVsRange(res.range) : undefined);
      },
    }),
    vscode.languages.registerDefinitionProvider(selector, {
      async provideDefinition(doc, pos) {
        if (!activeClient || !activeClient.ready) return null;
        const res = await activeClient.sendRequest("textDocument/definition", {
          textDocument: { uri: doc.uri.toString() },
          position: { line: pos.line, character: pos.character },
        });
        if (!res || !res.uri) return null;
        return new vscode.Location(vscode.Uri.parse(res.uri), toVsRange(res.range));
      },
    }),
    vscode.languages.registerCompletionItemProvider(
      selector,
      {
        async provideCompletionItems(doc, pos) {
          if (!activeClient || !activeClient.ready) return [];
          const res = await activeClient.sendRequest("textDocument/completion", {
            textDocument: { uri: doc.uri.toString() },
            position: { line: pos.line, character: pos.character },
          });
          const raw = Array.isArray(res) ? res : (res && res.items) || [];
          return raw.map((it) => {
            const ci = new vscode.CompletionItem(it.label, mapCompletionKind(it.kind));
            ci.detail = it.detail;
            if (it.documentation && it.documentation.value) {
              ci.documentation = new vscode.MarkdownString(it.documentation.value);
            }
            return ci;
          });
        },
      },
      ".",
      ":"
    ),
    vscode.languages.registerCodeActionsProvider(
      selector,
      {
        async provideCodeActions(doc, range) {
          if (!activeClient || !activeClient.ready) return [];
          const res = await activeClient.sendRequest("textDocument/codeAction", {
            textDocument: { uri: doc.uri.toString() },
            range: toLspRange(range),
            context: { diagnostics: [] },
          });
          return (res || []).map((a) => {
            const action = new vscode.CodeAction(a.title, vscode.CodeActionKind.QuickFix);
            action.isPreferred = Boolean(a.isPreferred);
            if (a.edit && a.edit.changes) {
              const wsEdit = new vscode.WorkspaceEdit();
              for (const [targetUri, edits] of Object.entries(a.edit.changes)) {
                const u = vscode.Uri.parse(targetUri);
                for (const ed of edits) {
                  wsEdit.replace(u, toVsRange(ed.range), ed.newText);
                }
              }
              action.edit = wsEdit;
            }
            return action;
          });
        },
      },
      { providedCodeActionKinds: [vscode.CodeActionKind.QuickFix] }
    ),
    vscode.languages.registerCodeLensProvider(selector, {
      async provideCodeLenses(doc) {
        if (!activeClient || !activeClient.ready) return [];
        const res = await activeClient.sendRequest("textDocument/codeLens", {
          textDocument: { uri: doc.uri.toString() },
        });
        return (res || []).map((l) => new vscode.CodeLens(toVsRange(l.range), l.command));
      },
    }),
    vscode.languages.registerDocumentSymbolProvider(selector, {
      async provideDocumentSymbols(doc) {
        if (!activeClient || !activeClient.ready) return [];
        const res = await activeClient.sendRequest("textDocument/documentSymbol", {
          textDocument: { uri: doc.uri.toString() },
        });
        return (res || []).map(
          (s) =>
            new vscode.DocumentSymbol(
              s.name,
              s.detail || "",
              mapSymbolKind(s.kind),
              toVsRange(s.range),
              toVsRange(s.selectionRange || s.range)
            )
        );
      },
    }),
    vscode.languages.registerWorkspaceSymbolProvider({
      async provideWorkspaceSymbols(query, token) {
        if (
          !activeClient?.ready ||
          !activeClient.capabilities.workspaceSymbolProvider ||
          token.isCancellationRequested
        ) {
          return [];
        }
        const res = await activeClient.sendRequest("workspace/symbol", { query });
        if (token.isCancellationRequested) return [];
        return (res || []).map(
          (symbol) => new vscode.SymbolInformation(
            symbol.name,
            mapSymbolKind(symbol.kind),
            symbol.containerName || "",
            new vscode.Location(vscode.Uri.parse(symbol.location.uri), toVsRange(symbol.location.range))
          )
        );
      },
    }),
    vscode.languages.registerDocumentFormattingEditProvider(selector, {
      async provideDocumentFormattingEdits(doc) {
        if (!activeClient || !activeClient.ready) return [];
        const res = await activeClient.sendRequest("textDocument/formatting", {
          textDocument: { uri: doc.uri.toString() },
          options: { tabSize: 4, insertSpaces: true },
        });
        return (res || []).map((ed) => vscode.TextEdit.replace(toVsRange(ed.range), ed.newText));
      },
    })
  );

  // Native VS Code MCP Server Definition Provider (VS Code 1.99+ / compatible Cursor builds)
  if (
    cfg.mcpAutoRegister &&
    vscode.lm &&
    typeof vscode.lm.registerMcpServerDefinitionProvider === "function"
  ) {
    context.subscriptions.push(
      vscode.lm.registerMcpServerDefinitionProvider("avocet.mcp", {
        provideMcpServerDefinitions() {
          const cur = getConfig();
          const args = buildMcpArgs(cur, getWorkspaceRoot());
          if (typeof vscode.McpStdioServerDefinition === "function") {
            return [
              new vscode.McpStdioServerDefinition(
                "Avocet Compiler MCP",
                cur.binaryPath,
                args
              ),
            ];
          }
          return [
            {
              label: "Avocet Compiler MCP",
              command: cur.binaryPath,
              args,
            },
          ];
        },
      })
    );
    output.appendLine("[avocet-mcp] registered native MCP server definition provider.");
  }

  // Commands
  context.subscriptions.push(
    vscode.commands.registerCommand("avocet.runTest", async (uriStr, testName) => {
      if (!activeClient || !activeClient.ready) {
        vscode.window.showWarningMessage("Avocet LSP is not running.");
        return;
      }
      const targetUri =
        uriStr ||
        (vscode.window.activeTextEditor && vscode.window.activeTextEditor.document.uri.toString());
      if (!targetUri) return;
      const args = testName ? [targetUri, testName] : [targetUri];
      const result = await activeClient.sendRequest("workspace/executeCommand", {
        command: "avocet.runTest",
        arguments: args,
      });
      output.appendLine(`[avocet.runTest] ${JSON.stringify(result)}`);
      output.show(true);
    }),
    vscode.commands.registerCommand("avocet.runFileTests", async () => {
      const ed = vscode.window.activeTextEditor;
      if (!ed || ed.document.languageId !== "avocet") return;
      await vscode.commands.executeCommand("avocet.runTest", ed.document.uri.toString());
    }),
    vscode.commands.registerCommand("avocet.checkWorkspace", async () => {
      const cur = getConfig();
      const ed = vscode.window.activeTextEditor;
      const target = ed ? ed.document.uri.fsPath : workspaceRoot;
      if (!target) return;
      const res = cp.spawnSync(cur.binaryPath, ["check", target], { encoding: "utf8" });
      output.appendLine(`[avocet check] ${res.stdout || res.stderr}`);
      output.show(true);
    }),
    vscode.commands.registerCommand("avocet.formatDocument", async () => {
      await vscode.commands.executeCommand("editor.action.formatDocument");
    }),
    vscode.commands.registerCommand("avocet.configureMcp", async () => {
      await writeIdeMcpConfigs(getConfig(), getWorkspaceRoot(), output);
    }),
    vscode.commands.registerCommand("avocet.restartLsp", async () => {
      if (activeClient) {
        await activeClient.stop();
      }
      const cur = getConfig();
      activeClient = new AvocetLspClient(cur.binaryPath, getWorkspaceRoot(), output, diagnostics);
      await activeClient.start();
      for (const doc of vscode.workspace.textDocuments) {
        syncOpenDoc(doc);
      }
      vscode.window.showInformationMessage("Avocet LSP restarted.");
    })
  );
}

async function deactivate() {
  if (activeClient) {
    await activeClient.stop();
    activeClient = null;
  }
}

module.exports = { activate, deactivate };
