#!/usr/bin/env node
/**
 * Zero-dependency VS Code / Cursor `.vsix` preview packager.
 *
 * Packages `tools/vscode-avocet/` into a valid Open Packaging Conventions (OPC) `.vsix`
 * archive (`[Content_Types].xml`, `extension.vsixmanifest`, `extension/...`) ready for
 * `code --install-extension avocet-<version>.vsix` or VS Code Marketplace upload.
 *
 * Usage:
 *   node tools/vscode-avocet/package-vsix.mjs [output.vsix]
 */

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import zlib from "node:zlib";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, "package.json"), "utf8"));

const defaultOut = path.join(__dirname, `${pkg.name}-${pkg.version}.vsix`);
const outPath = path.resolve(process.argv[2] || defaultOut);

const EXTENSION_FILES = [
  "package.json",
  "README.md",
  "language-configuration.json",
  "src/extension.js",
  "src/mcp-config.js",
  "syntaxes/avocet.tmLanguage.json",
  "snippets/avocet.json",
];

// IEEE 802.3 CRC-32 lookup table
const CRC_TABLE = new Uint32Array(256);
for (let i = 0; i < 256; i++) {
  let c = i;
  for (let k = 0; k < 8; k++) {
    c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
  }
  CRC_TABLE[i] = c >>> 0;
}

function crc32(buf) {
  let crc = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    crc = CRC_TABLE[(crc ^ buf[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function xmlEscape(s) {
  return String(s)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function buildContentTypesXml() {
  return `<?xml version="1.0" encoding="utf-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="json" ContentType="application/json"/>
  <Default Extension="js" ContentType="application/javascript"/>
  <Default Extension="md" ContentType="text/markdown"/>
  <Default Extension="vsixmanifest" ContentType="text/xml"/>
</Types>
`;
}

function buildVsixManifestXml(manifest) {
  const categories = (manifest.categories || []).join(",");
  const tags = (manifest.keywords || []).join(",");
  return `<?xml version="1.0" encoding="utf-8"?>
<PackageManifest Version="2.0.0" xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011" xmlns:d="http://schemas.microsoft.com/developer/vsx-schema-design/2011">
  <Metadata>
    <Identity Language="en-US" Id="${xmlEscape(manifest.name)}" Version="${xmlEscape(manifest.version)}" Publisher="${xmlEscape(manifest.publisher)}"/>
    <DisplayName>${xmlEscape(manifest.displayName)}</DisplayName>
    <Description xml:space="preserve">${xmlEscape(manifest.description)}</Description>
    <Tags>${xmlEscape(tags)}</Tags>
    <Categories>${xmlEscape(categories)}</Categories>
    <GalleryFlags>Public</GalleryFlags>
    <Properties>
      <Property Id="Microsoft.VisualStudio.Code.Engine"
                Value="${xmlEscape(manifest.engines?.vscode || "^1.90.0")}"/>

      <Property Id="Microsoft.VisualStudio.Code.ExtensionDependencies"
                Value=""/>

      <Property Id="Microsoft.VisualStudio.Code.ExtensionPack"
                Value=""/>

      <Property Id="Microsoft.VisualStudio.Services.Links.Source"
                Value="${xmlEscape(manifest.repository?.url || "")}"/>

      <Property Id="Microsoft.VisualStudio.Services.Links.GitHub"
                Value="${xmlEscape(manifest.repository?.url || "")}"/>

      <Property Id="Microsoft.VisualStudio.Code.ExecutesCode"
                Value="true"/>
    </Properties>
  </Metadata>
  <Installation>
    <InstallationTarget Id="Microsoft.VisualStudio.Code"/>
  </Installation>
  <Dependencies/>
  <Assets>
    <Asset Type="Microsoft.VisualStudio.Code.Manifest" Path="extension/package.json" Addressable="true"/>
    <Asset Type="Microsoft.VisualStudio.Services.Content.Details" Path="extension/README.md" Addressable="true"/>
  </Assets>
</PackageManifest>
`;
}

function buildZip(entries) {
  const localParts = [];
  const centralParts = [];
  let offset = 0;

  for (const { name, data } of entries) {
    const nameBuf = Buffer.from(name, "utf8");
    const raw = Buffer.isBuffer(data) ? data : Buffer.from(data, "utf8");
    const compressed = zlib.deflateRawSync(raw, { level: 9 });
    const crc = crc32(raw);

    // Local File Header (30 bytes + filename)
    const lfh = Buffer.alloc(30);
    lfh.writeUInt32LE(0x04034b50, 0); // signature
    lfh.writeUInt16LE(20, 4); // version needed
    lfh.writeUInt16LE(0x0800, 6); // UTF-8 flag
    lfh.writeUInt16LE(8, 8); // method: deflate
    lfh.writeUInt16LE(0, 10); // mod time
    lfh.writeUInt16LE(0, 12); // mod date
    lfh.writeUInt32LE(crc, 14);
    lfh.writeUInt32LE(compressed.length, 18);
    lfh.writeUInt32LE(raw.length, 22);
    lfh.writeUInt16LE(nameBuf.length, 26);
    lfh.writeUInt16LE(0, 28); // extra len

    localParts.push(lfh, nameBuf, compressed);

    // Central Directory Header (46 bytes + filename)
    const cdh = Buffer.alloc(46);
    cdh.writeUInt32LE(0x02014b50, 0);
    cdh.writeUInt16LE(20, 4); // version made by
    cdh.writeUInt16LE(20, 6); // version needed
    cdh.writeUInt16LE(0x0800, 8); // UTF-8 flag
    cdh.writeUInt16LE(8, 10); // deflate
    cdh.writeUInt16LE(0, 12);
    cdh.writeUInt16LE(0, 14);
    cdh.writeUInt32LE(crc, 16);
    cdh.writeUInt32LE(compressed.length, 20);
    cdh.writeUInt32LE(raw.length, 24);
    cdh.writeUInt16LE(nameBuf.length, 28);
    cdh.writeUInt16LE(0, 30); // extra
    cdh.writeUInt16LE(0, 32); // comment
    cdh.writeUInt16LE(0, 34); // disk start
    cdh.writeUInt16LE(0, 36); // internal attrs
    cdh.writeUInt32LE(0, 38); // external attrs
    cdh.writeUInt32LE(offset, 42); // local header offset

    centralParts.push(cdh, nameBuf);
    offset += lfh.length + nameBuf.length + compressed.length;
  }

  const centralBuf = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(0, 4);
  eocd.writeUInt16LE(0, 6);
  eocd.writeUInt16LE(entries.length, 8);
  eocd.writeUInt16LE(entries.length, 10);
  eocd.writeUInt32LE(centralBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20);

  return Buffer.concat([...localParts, centralBuf, eocd]);
}

const entries = [
  { name: "[Content_Types].xml", data: buildContentTypesXml() },
  { name: "extension.vsixmanifest", data: buildVsixManifestXml(pkg) },
];

for (const rel of EXTENSION_FILES) {
  const full = path.join(__dirname, rel);
  if (!fs.existsSync(full)) {
    throw new Error(`Missing required extension file: ${rel}`);
  }
  entries.push({
    name: `extension/${rel}`,
    data: fs.readFileSync(full),
  });
}

fs.mkdirSync(path.dirname(outPath), { recursive: true });
const vsixBuf = buildZip(entries);
fs.writeFileSync(outPath, vsixBuf);

const sha256 = crypto.createHash("sha256").update(vsixBuf).digest("hex");
console.log(
  JSON.stringify({
    package: `${pkg.publisher}.${pkg.name}`,
    version: pkg.version,
    output: outPath,
    bytes: vsixBuf.length,
    entries: entries.length,
    sha256,
  })
);
