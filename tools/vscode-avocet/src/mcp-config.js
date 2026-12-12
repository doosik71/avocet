"use strict";

const fs = require("node:fs");
const path = require("node:path");

function isJsonObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

// Return false when an Avocet entry already exists, including custom entries.
function addAvocetServer(filePath, rootKey, server) {
  let original;
  let mode;
  try {
    const stat = fs.lstatSync(filePath);
    if (!stat.isFile()) {
      throw new Error("Expected a regular MCP configuration file.");
    }
    mode = stat.mode & 0o777;
    original = fs.readFileSync(filePath, "utf8");
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
  }

  let doc = {};
  if (original !== undefined) {
    try {
      doc = JSON.parse(original.replace(/^\uFEFF/, ""));
    } catch {
      throw new Error("Expected valid JSON in the existing MCP configuration.");
    }
  }
  if (!isJsonObject(doc) || (Object.hasOwn(doc, rootKey) && !isJsonObject(doc[rootKey]))) {
    throw new Error(`Expected a JSON object at the root and in "${rootKey}".`);
  }
  doc[rootKey] ??= {};
  if (Object.hasOwn(doc[rootKey], "avocet")) return false;
  doc[rootKey].avocet = server;

  const dir = path.dirname(filePath);
  fs.mkdirSync(dir, { recursive: true });
  const scratch = fs.mkdtempSync(path.join(dir, ".avocet-mcp-"));
  try {
    const staged = path.join(scratch, "mcp.json");
    fs.writeFileSync(staged, JSON.stringify(doc, null, 2) + "\n");
    if (original === undefined) {
      fs.copyFileSync(staged, filePath, fs.constants.COPYFILE_EXCL);
    } else {
      fs.chmodSync(staged, mode);
      fs.accessSync(filePath, fs.constants.W_OK);
      if (fs.readFileSync(filePath, "utf8") !== original) {
        throw new Error("The configuration changed. Run the command again to merge the latest file.");
      }
      fs.renameSync(staged, filePath);
    }
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
  return true;
}

module.exports = { addAvocetServer };
