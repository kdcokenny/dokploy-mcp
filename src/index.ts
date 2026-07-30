#!/usr/bin/env node

import { accessSync, constants } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { createLogger } from "./utils/logger.js";

const logger = createLogger("MCP-Entry");

async function main() {
  // Check if running in HTTP mode
  const args = process.argv.slice(2);
  const configuredTransport = process.env.MCP_TRANSPORT?.toLowerCase();
  const httpMode =
    args.includes("--http") ||
    args.includes("--sse") ||
    configuredTransport === "http" ||
    configuredTransport === "sse";

  if (httpMode) {
    // Dynamic import to avoid loading Express dependencies when not needed
    const httpModule = await import("./http-server.js");
    if (typeof httpModule.main === "function") {
      return httpModule.main();
    } else {
      throw new Error("HTTP server module does not export main function");
    }
  }

  if (process.env.DOKPLOY_STDIO_MODE?.toLowerCase() !== "sdk") {
    const extension = process.platform === "win32" ? ".exe" : "";
    const executable = join(
      dirname(fileURLToPath(import.meta.url)),
      "native",
      `dokploy-mcp-${process.platform}-${process.arch}${extension}`,
    );
    try {
      accessSync(executable, constants.X_OK);
      const execve = process.execve as
        | ((path: string, args: string[], env: Record<string, string>) => never)
        | undefined;
      if (execve) {
        const env = Object.fromEntries(
          Object.entries(process.env).filter(
            (entry): entry is [string, string] => entry[1] !== undefined,
          ),
        );
        execve(executable, [executable, ...args], env);
      }
    } catch (error) {
      logger.debug("Native stdio server is unavailable; using the SDK implementation", {
        error: error instanceof Error ? error.message : String(error),
      });
    }
  }

  // Compatibility fallback for platforms without a bundled native binary,
  // Node versions without process.execve(), and DOKPLOY_STDIO_MODE=sdk.
  const [{ StdioServerTransport }, { createServer }] = await Promise.all([
    import("@modelcontextprotocol/sdk/server/stdio.js"),
    import("./server.js"),
  ]);
  const server = createServer();
  const transport = new StdioServerTransport();
  await server.connect(transport);
  logger.info("MCP Dokploy SDK server running via stdio");
}

main().catch((error) => {
  logger.error("Fatal error occurred", {
    error: error.message,
    stack: error.stack,
  });
  process.exit(1);
});
