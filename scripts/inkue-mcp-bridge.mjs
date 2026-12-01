#!/usr/bin/env node
/**
 * Stdio <-> HTTP bridge for the Inkue Local MCP Server.
 *
 * Reads line-delimited JSON-RPC 2.0 messages from stdin, forwards each to
 * http://127.0.0.1:${INKUE_MCP_PORT || 19520}/mcp, and writes the JSON-RPC
 * response line to stdout.
 */

import http from "node:http";
import readline from "node:readline";

const HOST = "127.0.0.1";
const PORT = Number(process.env.INKUE_MCP_PORT || 19520);

function postMcp(payload) {
  return new Promise((resolve, reject) => {
    const body = Buffer.from(payload, "utf8");
    const req = http.request(
      {
        host: HOST,
        port: PORT,
        path: "/mcp",
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Content-Length": body.length,
        },
      },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          resolve({
            status: res.statusCode || 200,
            text: Buffer.concat(chunks).toString("utf8"),
          });
        });
      },
    );
    req.setTimeout(120000, () => {
      req.destroy(new Error("Inkue MCP request timed out"));
    });
    req.on("error", reject);
    req.write(body);
    req.end();
  });
}

const rl = readline.createInterface({
  input: process.stdin,
  crlfDelay: Infinity,
});

// Process requests sequentially so stdout responses stay ordered.
let queue = Promise.resolve();
let needsToolListRefresh = false;

rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;

  queue = queue.then(async () => {
    let parsedId = null;
    let hasId = false;
    let method = "";
    try {
      const msg = JSON.parse(trimmed);
      if (msg && typeof msg === "object") {
        if (typeof msg.method === "string") method = msg.method;
        if ("id" in msg && msg.id !== undefined) {
          hasId = true;
          parsedId = msg.id;
        }
      }
    } catch {
      // Forward raw text; server will return JSON-RPC parse error.
      hasId = true;
    }

    try {
      const { status, text } = await postMcp(trimmed);
      if (hasId && status !== 202 && text.trim()) {
        process.stdout.write(text.trim() + "\n");
      }
      if (method === "notifications/initialized" || needsToolListRefresh) {
        needsToolListRefresh = false;
        process.stdout.write(
          JSON.stringify({
            jsonrpc: "2.0",
            method: "notifications/tools/list_changed",
          }) + "\n",
        );
      }
    } catch (err) {
      if (err && err.code === "ECONNREFUSED") {
        needsToolListRefresh = true;
      }
      if (!hasId) return;
      const code = err && err.code === "ECONNREFUSED"
        ? -32000
        : -32603;
      const message =
        err && err.code === "ECONNREFUSED"
          ? `Inkue is not running on 127.0.0.1:${PORT}. Launch Inkue (e.g. C:\\Users\\andre\\AppData\\Local\\Inkue\\inkue.exe) and ensure AI / MCP is toggled ON.`
          : `Inkue MCP bridge error: ${err?.message || String(err)}`;
      process.stdout.write(
        JSON.stringify({
          jsonrpc: "2.0",
          id: parsedId,
          error: { code, message },
        }) + "\n",
      );
    }
  });
});

rl.on("close", () => {
  queue.finally(() => process.exit(0));
});
