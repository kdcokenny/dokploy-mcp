import assert from "node:assert/strict";
import { accessSync, constants } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { resolve } from "node:path";

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";

const ROOT = resolve(import.meta.dirname, "..");
const NATIVE_BINARY = resolve(
  ROOT,
  "build/native",
  `dokploy-mcp-${process.platform}-${process.arch}${process.platform === "win32" ? ".exe" : ""}`,
);

async function sdkToolList() {
  process.env.DOKPLOY_URL = "http://127.0.0.1:9";
  process.env.DOKPLOY_API_KEY = "verification-key";
  const { createServer } = await import("../src/server.js");
  const server = createServer();
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  await server.connect(serverTransport);
  const client = new Client({ name: "native-verifier", version: "1.0.0" });
  await client.connect(clientTransport);
  try {
    return {
      capabilities: client.getServerCapabilities(),
      serverVersion: client.getServerVersion(),
      tools: (await client.listTools()).tools,
    };
  } finally {
    await client.close();
  }
}

async function nativeClient(env: Record<string, string>) {
  accessSync(NATIVE_BINARY, constants.X_OK);
  const stderrChunks: Buffer[] = [];
  const transport = new StdioClientTransport({
    command: NATIVE_BINARY,
    env,
    stderr: "pipe",
  });
  transport.stderr?.on("data", (chunk: Buffer | string) => {
    stderrChunks.push(Buffer.from(chunk));
  });
  const client = new Client({ name: "native-verifier", version: "1.0.0" });
  await client.connect(transport);
  return {
    client,
    stderrText: () => Buffer.concat(stderrChunks).toString("utf8"),
  };
}

async function verifyToolCatalog() {
  const expected = await sdkToolList();
  const native = await nativeClient({
    DOKPLOY_URL: "http://127.0.0.1:9",
    DOKPLOY_API_KEY: "verification-key",
  });
  try {
    assert.deepStrictEqual(native.client.getServerCapabilities(), expected.capabilities);
    assert.deepStrictEqual(native.client.getServerVersion(), expected.serverVersion);
    const actual = (await native.client.listTools()).tools;
    assert.deepStrictEqual(actual, expected.tools);
    assert.equal(actual.length, 524);
    console.log(
      `Native initialization and tools/list exactly match all ${actual.length} SDK tool definitions`,
    );
  } finally {
    await native.client.close();
  }

  const filteredNative = await nativeClient({
    DOKPLOY_URL: "http://127.0.0.1:9",
    DOKPLOY_API_KEY: "verification-key",
    DOKPLOY_ENABLED_TAGS: "project",
  });
  try {
    const filtered = (await filteredNative.client.listTools()).tools;
    assert(filtered.length > 0);
    assert(filtered.every((tool) => tool.name.startsWith("project-")));
    console.log(`Native tag filtering exposes only the requested ${filtered.length} tools`);
  } finally {
    await filteredNative.client.close();
  }
}

async function verifyToolCall() {
  const requests: Array<{
    body: unknown;
    headers: NodeJS.Dict<string | string[]>;
    method: string | undefined;
    url: string | undefined;
  }> = [];
  const httpServer = createHttpServer((request, response) => {
    const chunks: Buffer[] = [];
    request.on("data", (chunk: Buffer) => chunks.push(chunk));
    request.on("end", () => {
      const rawBody = Buffer.concat(chunks).toString("utf8");
      requests.push({
        body: rawBody ? (JSON.parse(rawBody) as unknown) : undefined,
        headers: request.headers,
        method: request.method,
        url: request.url,
      });

      if (request.url?.startsWith("/api/ai.getModels?")) {
        request.socket.destroy();
        return;
      }

      const sendResponse = () => {
        response.writeHead(200, { "content-type": "application/json" });
        response.end(JSON.stringify({ ok: true, token: "server-secret" }));
      };
      if (request.url === "/api/project.all") {
        setTimeout(sendResponse, 75);
      } else {
        sendResponse();
      }
    });
  });
  await new Promise<void>((resolvePromise) => httpServer.listen(0, "127.0.0.1", resolvePromise));
  const address = httpServer.address();
  assert(address && typeof address === "object");

  const native = await nativeClient({
    DOKPLOY_URL: `http://127.0.0.1:${address.port}`,
    DOKPLOY_API_KEY: "verification-key",
    DOKPLOY_CUSTOM_HEADERS: JSON.stringify({ "X-Tenant": "native-test" }),
    DOKPLOY_REDACT_ENV: "true",
    DOKPLOY_TIMEOUT: "0",
  });

  try {
    const result = await native.client.callTool({
      name: "destination-create",
      arguments: {
        name: "backup",
        provider: null,
        accessKey: "access",
        bucket: "bucket",
        region: "region",
        endpoint: "https://storage.example.com",
        secretAccessKey: "secret",
      },
    });
    assert.equal(result.isError, undefined);
    const request = requests.at(-1);
    assert(request);
    assert.equal(request.headers["x-api-key"], "verification-key");
    assert.equal(request.headers["x-tenant"], "native-test");
    assert.deepStrictEqual(request.body, {
      name: "backup",
      provider: null,
      accessKey: "access",
      bucket: "bucket",
      region: "region",
      endpoint: "https://storage.example.com",
      secretAccessKey: "secret",
      additionalFlags: [],
    });

    const text = result.content[0];
    assert(text && text.type === "text");
    const responseBody = JSON.parse(text.text) as {
      success: boolean;
      data: { ok: boolean; token: string };
    };
    assert.equal(responseBody.success, true);
    assert.equal(responseBody.data.ok, true);
    assert.equal(responseBody.data.token, "[REDACTED]");

    const delayedGet = await native.client.callTool({
      name: "project-all",
      arguments: {},
    });
    assert.equal(delayedGet.isError, undefined);
    assert.equal(requests.at(-1)?.url, "/api/project.all");

    const mongoUpdate = await native.client.callTool({
      name: "mongo-update",
      arguments: { mongoId: "mongo-1" },
    });
    assert.equal(mongoUpdate.isError, undefined);
    assert.deepStrictEqual(requests.at(-1)?.body, { mongoId: "mongo-1" });

    const databasePassword = "Ab9@#%^&*()_+-=[]{}|;:,.<>?~`";
    const passwordChange = await native.client.callTool({
      name: "mongo-changePassword",
      arguments: {
        mongoId: "mongo-1",
        password: databasePassword,
      },
    });
    assert.equal(passwordChange.isError, undefined);
    assert.deepStrictEqual(requests.at(-1)?.body, {
      mongoId: "mongo-1",
      password: databasePassword,
    });

    const sensitiveApiKey = "never-print-this-secret-42";
    const requestCountBeforeFailure = requests.length;
    const connectionFailure = await native.client.callTool({
      name: "ai-getModels",
      arguments: {
        apiUrl: "https://models.example.com",
        apiKey: sensitiveApiKey,
      },
    });
    assert.equal(connectionFailure.isError, true);
    assert.equal(requests.length, requestCountBeforeFailure + 1);
    const sensitiveRequestUrl = new URL(requests.at(-1)?.url ?? "", "http://native.test");
    assert.equal(sensitiveRequestUrl.pathname, "/api/ai.getModels");
    assert.equal(sensitiveRequestUrl.searchParams.get("apiKey"), sensitiveApiKey);
    await new Promise<void>((resolvePromise) => setTimeout(resolvePromise, 10));
    assert.equal(JSON.stringify(connectionFailure).includes(sensitiveApiKey), false);
    assert.equal(native.stderrText().includes(sensitiveApiKey), false);

    console.log(
      "Native tools/call preserves routing, omission, patterns, timeout=0, and secret-safe errors",
    );
  } finally {
    await native.client.close();
    await new Promise<void>((resolvePromise, reject) => {
      httpServer.close((error) => (error ? reject(error) : resolvePromise()));
    });
  }
}

await verifyToolCatalog();
await verifyToolCall();
