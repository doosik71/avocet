"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const { addAvocetServer } = require("../src/mcp-config");

const server = { command: "avocet", args: ["mcp", "--transport", "stdio"] };

function configPath(t, relativePath) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "avocet-mcp-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  return path.join(dir, relativePath);
}

test("creates a VS Code configuration and preserves other Cursor settings", (t) => {
  const vscode = configPath(t, ".vscode/mcp.json");
  assert.equal(addAvocetServer(vscode, "servers", server), true);
  assert.deepEqual(JSON.parse(fs.readFileSync(vscode, "utf8")), { servers: { avocet: server } });

  const cursor = configPath(t, "mcp.json");
  const other = { command: "other", args: [] };
  fs.writeFileSync(cursor, JSON.stringify({ custom: true, mcpServers: { other } }));
  assert.equal(addAvocetServer(cursor, "mcpServers", server), true);
  assert.deepEqual(JSON.parse(fs.readFileSync(cursor, "utf8")), {
    custom: true,
    mcpServers: { other, avocet: server },
  });
});

test("keeps an existing Avocet server byte for byte", (t) => {
  const file = configPath(t, "mcp.json");
  const existing = '{ "mcpServers": { "avocet": { "command": "custom-avocet" } } }\r\n';
  fs.writeFileSync(file, existing);
  assert.equal(addAvocetServer(file, "mcpServers", server), false);
  assert.equal(fs.readFileSync(file, "utf8"), existing);
});

test("rejects invalid JSON and incompatible shapes without editing the file", (t) => {
  const file = configPath(t, "mcp.json");
  for (const input of ['{"unfinished":', 'null', '{"servers":[]}', '{"servers":null}']) {
    fs.writeFileSync(file, input);
    assert.throws(() => addAvocetServer(file, "servers", server), /JSON|object/);
    assert.equal(fs.readFileSync(file, "utf8"), input);
  }
});
