import { type ChildProcessWithoutNullStreams, spawn } from "node:child_process";
import { constants } from "node:fs";
import { access, readFile } from "node:fs/promises";
import { createServer, type IncomingMessage, type Server, type ServerResponse } from "node:http";
import type { Socket } from "node:net";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_SAMPLE_COUNT = 5;
const CALLS_PER_SAMPLE = 100;
const RESPONSE_TIMEOUT_MS = 30_000;
const MAX_STDOUT_MESSAGE_BYTES = 16 * 1024 * 1024;
const STDERR_TAIL_BYTES = 64 * 1024;

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const LEGACY_ENTRY = resolve(ROOT, "build/index.js");
const NATIVE_BINARY =
  process.env.DOKPLOY_NATIVE_BINARY ??
  resolve(ROOT, "build/native", `dokploy-mcp-${process.platform}-${process.arch}`);

type ImplementationName = "native" | "sdk";

interface MemoryReading {
  rssKiB: number;
  pssKiB: number;
}

interface SampleReading {
  initialized: MemoryReading;
  afterCalls: MemoryReading;
}

interface PendingResponse {
  reject: (error: Error) => void;
  resolve: (result: unknown) => void;
  timer: NodeJS.Timeout;
}

interface Implementation {
  command: string;
  args: string[];
  label: string;
  name: ImplementationName;
}

const implementations: Record<ImplementationName, Implementation> = {
  native: {
    name: "native",
    label: "native",
    command: NATIVE_BINARY,
    args: [],
  },
  sdk: {
    name: "sdk",
    label: "legacy SDK",
    command: process.execPath,
    args: [LEGACY_ENTRY],
  },
};

const activeChildren = new Set<ChildProcessWithoutNullStreams>();
const closedChildren = new WeakSet<ChildProcessWithoutNullStreams>();
let activeFakeServer: FakeDokployServer | undefined;
let cleanupPromise: Promise<void> | undefined;
let receivedSignal: NodeJS.Signals | undefined;

function isObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function describeUnknown(value: unknown): string {
  try {
    return JSON.stringify(value);
  } catch {
    return String(value);
  }
}

class StdioJsonRpcClient {
  private failure: Error | undefined;
  private nextId = 1;
  private readonly pending = new Map<string, PendingResponse>();
  private readonly spawned: Promise<void>;
  private stderrTail = "";
  private stdoutBuffer = "";

  constructor(
    private readonly child: ChildProcessWithoutNullStreams,
    private readonly label: string,
  ) {
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");

    child.stdout.on("data", (chunk: string) => this.consumeStdout(chunk));
    child.stderr.on("data", (chunk: string) => {
      this.stderrTail = (this.stderrTail + chunk).slice(-STDERR_TAIL_BYTES);
    });

    this.spawned = new Promise<void>((resolvePromise, reject) => {
      const onSpawn = () => {
        child.off("error", onInitialError);
        resolvePromise();
      };
      const onInitialError = (error: Error) => {
        child.off("spawn", onSpawn);
        reject(error);
      };
      child.once("spawn", onSpawn);
      child.once("error", onInitialError);
    });

    child.on("error", (error) => {
      this.fail(new Error(`${label} process error: ${error.message}`, { cause: error }));
    });
    child.on("close", (code, signal) => {
      const trailingLine = this.stdoutBuffer.trim();
      this.stdoutBuffer = "";
      if (trailingLine.length > 0) {
        this.consumeLine(trailingLine);
      }
      this.fail(
        new Error(
          `${label} exited before the benchmark finished (code ${code ?? "null"}, signal ${
            signal ?? "none"
          })${this.stderrDiagnostic()}`,
        ),
      );
    });
  }

  async waitUntilSpawned(): Promise<number> {
    try {
      await this.spawned;
    } catch (error) {
      throw new Error(
        `Could not start ${this.label}: ${error instanceof Error ? error.message : String(error)}`,
        { cause: error },
      );
    }
    if (this.child.pid === undefined) {
      throw new Error(`${this.label} started without a process ID`);
    }
    return this.child.pid;
  }

  async notify(method: string, params?: Record<string, unknown>): Promise<void> {
    this.throwIfFailed();
    const message: Record<string, unknown> = {
      jsonrpc: "2.0",
      method,
    };
    if (params !== undefined) {
      message.params = params;
    }
    await this.writeMessage(message);
  }

  request(method: string, params?: Record<string, unknown>): Promise<unknown> {
    try {
      this.throwIfFailed();
    } catch (error) {
      return Promise.reject(error);
    }

    const id = this.nextId++;
    const key = String(id);
    const message: Record<string, unknown> = {
      jsonrpc: "2.0",
      id,
      method,
    };
    if (params !== undefined) {
      message.params = params;
    }

    return new Promise<unknown>((resolvePromise, reject) => {
      const timer = setTimeout(() => {
        const pending = this.pending.get(key);
        if (pending === undefined) {
          return;
        }
        this.pending.delete(key);
        pending.reject(
          new Error(
            `${this.label} did not answer ${method} request ${id} within ${RESPONSE_TIMEOUT_MS}ms${this.stderrDiagnostic()}`,
          ),
        );
      }, RESPONSE_TIMEOUT_MS);

      this.pending.set(key, { reject, resolve: resolvePromise, timer });
      void this.writeMessage(message).catch((error) => {
        const pending = this.pending.get(key);
        if (pending === undefined) {
          return;
        }
        this.pending.delete(key);
        clearTimeout(pending.timer);
        pending.reject(error instanceof Error ? error : new Error(String(error)));
      });
    });
  }

  private consumeStdout(chunk: string): void {
    this.stdoutBuffer += chunk;
    if (Buffer.byteLength(this.stdoutBuffer) > MAX_STDOUT_MESSAGE_BYTES) {
      this.fail(
        new Error(
          `${this.label} emitted more than ${MAX_STDOUT_MESSAGE_BYTES} bytes without a newline`,
        ),
      );
      return;
    }

    let newlineIndex = this.stdoutBuffer.indexOf("\n");
    while (newlineIndex !== -1) {
      const line = this.stdoutBuffer.slice(0, newlineIndex).replace(/\r$/, "");
      this.stdoutBuffer = this.stdoutBuffer.slice(newlineIndex + 1);
      if (line.length > 0) {
        this.consumeLine(line);
      }
      newlineIndex = this.stdoutBuffer.indexOf("\n");
    }
  }

  private consumeLine(line: string): void {
    let message: unknown;
    try {
      message = JSON.parse(line);
    } catch (error) {
      this.fail(
        new Error(`${this.label} emitted invalid JSON on stdout: ${line.slice(0, 200)}`, {
          cause: error,
        }),
      );
      return;
    }

    if (!isObject(message)) {
      this.fail(new Error(`${this.label} emitted a non-object JSON-RPC message`));
      return;
    }

    // Server notifications have no id. They are intentionally consumed here so
    // stdout is always drained, even though this benchmark does not expect any.
    if (!Object.hasOwn(message, "id")) {
      return;
    }

    const key = String(message.id);
    const pending = this.pending.get(key);
    if (pending === undefined) {
      this.fail(new Error(`${this.label} emitted an unexpected response with id ${key}`));
      return;
    }

    this.pending.delete(key);
    clearTimeout(pending.timer);

    if (Object.hasOwn(message, "error")) {
      pending.reject(
        new Error(
          `${this.label} returned a JSON-RPC error for request ${key}: ${describeUnknown(
            message.error,
          )}${this.stderrDiagnostic()}`,
        ),
      );
      return;
    }
    if (!Object.hasOwn(message, "result")) {
      pending.reject(new Error(`${this.label} response ${key} has neither result nor error`));
      return;
    }
    pending.resolve(message.result);
  }

  private async writeMessage(message: Record<string, unknown>): Promise<void> {
    this.throwIfFailed();
    const serialized = `${JSON.stringify(message)}\n`;
    await new Promise<void>((resolvePromise, reject) => {
      this.child.stdin.write(serialized, (error) => {
        if (error) {
          reject(
            new Error(
              `${this.label} stdin write failed: ${error.message}${this.stderrDiagnostic()}`,
              {
                cause: error,
              },
            ),
          );
        } else {
          resolvePromise();
        }
      });
    });
  }

  private fail(error: Error): void {
    this.failure ??= error;
    for (const pending of this.pending.values()) {
      clearTimeout(pending.timer);
      pending.reject(this.failure);
    }
    this.pending.clear();
  }

  private throwIfFailed(): void {
    if (this.failure !== undefined) {
      throw this.failure;
    }
  }

  private stderrDiagnostic(): string {
    const stderr = this.stderrTail.trim();
    return stderr.length === 0 ? "" : `\nLast ${this.label} stderr output:\n${stderr}`;
  }
}

class FakeDokployServer {
  private closePromise: Promise<void> | undefined;
  private readonly server: Server;
  private readonly sockets = new Set<Socket>();
  successfulRequests = 0;

  constructor() {
    this.server = createServer((request, response) => {
      void this.handleRequest(request, response).catch((error) => {
        if (!response.headersSent) {
          this.sendJson(response, 500, { error: "Fake server request handler failed" });
        } else {
          response.destroy(error instanceof Error ? error : new Error(String(error)));
        }
      });
    });
    this.server.on("connection", (socket) => {
      this.sockets.add(socket);
      socket.once("close", () => this.sockets.delete(socket));
    });
    this.server.on("clientError", (_error, socket) => socket.destroy());
  }

  async listen(): Promise<string> {
    await new Promise<void>((resolvePromise, reject) => {
      const onError = (error: Error) => {
        this.server.off("listening", onListening);
        reject(error);
      };
      const onListening = () => {
        this.server.off("error", onError);
        resolvePromise();
      };
      this.server.once("error", onError);
      this.server.once("listening", onListening);
      this.server.listen(0, "127.0.0.1");
    });

    const address = this.server.address();
    if (address === null || typeof address === "string") {
      throw new Error("Fake Dokploy server did not receive a TCP port");
    }
    return `http://127.0.0.1:${address.port}`;
  }

  close(): Promise<void> {
    if (this.closePromise !== undefined) {
      return this.closePromise;
    }

    this.closePromise = new Promise<void>((resolvePromise, reject) => {
      if (!this.server.listening) {
        for (const socket of this.sockets) {
          socket.destroy();
        }
        resolvePromise();
        return;
      }

      this.server.close((error) => {
        if (error) {
          reject(error);
        } else {
          resolvePromise();
        }
      });
      for (const socket of this.sockets) {
        socket.destroy();
      }
    });
    return this.closePromise;
  }

  private async handleRequest(request: IncomingMessage, response: ServerResponse): Promise<void> {
    const chunks: Buffer[] = [];
    for await (const chunk of request) {
      chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
    }

    if (request.method !== "POST" || request.url !== "/api/destination.create") {
      this.sendJson(response, 404, { error: "Unexpected benchmark request" });
      return;
    }

    let body: unknown;
    try {
      body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    } catch {
      this.sendJson(response, 400, { error: "Request body is not valid JSON" });
      return;
    }

    if (
      !isObject(body) ||
      typeof body.name !== "string" ||
      typeof body.accessKey !== "string" ||
      typeof body.bucket !== "string" ||
      typeof body.region !== "string" ||
      typeof body.endpoint !== "string" ||
      typeof body.secretAccessKey !== "string"
    ) {
      this.sendJson(response, 422, { error: "Invalid destination-create payload" });
      return;
    }

    this.successfulRequests++;
    this.sendJson(response, 200, {
      destinationId: "memory-benchmark-destination",
      ok: true,
    });
  }

  private sendJson(response: ServerResponse, status: number, body: unknown): void {
    const payload = Buffer.from(JSON.stringify(body));
    response.writeHead(status, {
      "content-length": payload.byteLength,
      "content-type": "application/json",
    });
    response.end(payload);
  }
}

function parseSampleCount(args: string[]): number | undefined {
  let sampleCount = DEFAULT_SAMPLE_COUNT;

  for (let index = 0; index < args.length; index++) {
    const argument = args[index];
    if (argument === "--help" || argument === "-h") {
      printUsage();
      return undefined;
    }

    let rawCount: string | undefined;
    if (argument === "--samples" || argument === "-n") {
      rawCount = args[++index];
      if (rawCount === undefined) {
        throw new Error(`${argument} requires a positive integer`);
      }
    } else if (argument?.startsWith("--samples=")) {
      rawCount = argument.slice("--samples=".length);
    } else {
      throw new Error(`Unknown argument: ${argument ?? ""}`);
    }

    const parsedCount = Number(rawCount);
    if (!Number.isSafeInteger(parsedCount) || parsedCount <= 0) {
      throw new Error(`Sample count must be a positive integer, received ${rawCount}`);
    }
    sampleCount = parsedCount;
  }

  return sampleCount;
}

function printUsage(): void {
  console.log(`Usage: pnpm exec tsx scripts/benchmark-memory.ts [--samples <count>]

Benchmarks the bundled native stdio server against the legacy SDK server on Linux.

Options:
  -n, --samples <count>  Fresh-process samples per implementation (default: 5)
  -h, --help             Show this help

Environment:
  DOKPLOY_NATIVE_BINARY  Override the native executable path`);
}

async function preflight(): Promise<void> {
  if (process.platform !== "linux") {
    throw new Error("Memory benchmarking requires Linux and /proc/<pid>/smaps_rollup");
  }

  try {
    await access("/proc/self/smaps_rollup", constants.R_OK);
  } catch (error) {
    throw new Error("This Linux environment does not expose a readable /proc/self/smaps_rollup", {
      cause: error,
    });
  }

  try {
    await access(NATIVE_BINARY, constants.R_OK | constants.X_OK);
  } catch (error) {
    throw new Error(
      `Native binary is missing or not executable: ${NATIVE_BINARY}\nRun pnpm build first.`,
      {
        cause: error,
      },
    );
  }

  try {
    await access(LEGACY_ENTRY, constants.R_OK);
  } catch (error) {
    throw new Error(`Legacy SDK entry point is missing: ${LEGACY_ENTRY}\nRun pnpm build first.`, {
      cause: error,
    });
  }
}

function buildEnvironment(baseUrl: string, implementation: ImplementationName): NodeJS.ProcessEnv {
  const environment: NodeJS.ProcessEnv = {
    ...process.env,
    DOKPLOY_API_KEY: "memory-benchmark-key",
    DOKPLOY_REDACT_ENV: "false",
    DOKPLOY_TIMEOUT: "10000",
    DOKPLOY_URL: baseUrl,
  };

  delete environment.DOKPLOY_CUSTOM_HEADERS;
  delete environment.DOKPLOY_ENABLED_TAGS;
  delete environment.DOKPLOY_REDACT_FIELDS;
  delete environment.MCP_TRANSPORT;

  if (implementation === "sdk") {
    environment.DOKPLOY_STDIO_MODE = "sdk";
  } else {
    delete environment.DOKPLOY_STDIO_MODE;
  }

  const localNoProxy = ["127.0.0.1", "localhost"];
  environment.NO_PROXY = [...new Set([...(environment.NO_PROXY ?? "").split(","), ...localNoProxy])]
    .filter(Boolean)
    .join(",");
  environment.no_proxy = [...new Set([...(environment.no_proxy ?? "").split(","), ...localNoProxy])]
    .filter(Boolean)
    .join(",");

  return environment;
}

async function runSample(
  implementation: Implementation,
  sampleNumber: number,
  baseUrl: string,
  fakeServer: FakeDokployServer,
): Promise<SampleReading> {
  const child = spawn(implementation.command, implementation.args, {
    cwd: ROOT,
    env: buildEnvironment(baseUrl, implementation.name),
    stdio: ["pipe", "pipe", "pipe"],
  });
  activeChildren.add(child);
  child.once("close", () => {
    closedChildren.add(child);
    activeChildren.delete(child);
  });

  const rpc = new StdioJsonRpcClient(child, implementation.label);

  try {
    const pid = await rpc.waitUntilSpawned();
    await rpc.request("initialize", {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: {
        name: "dokploy-memory-benchmark",
        version: "1.0.0",
      },
    });
    await rpc.notify("notifications/initialized");

    const listResult = await rpc.request("tools/list", {});
    assertDestinationToolListed(listResult, implementation.label);
    const initialized = await readMemory(pid);

    const requestCountBeforeCalls = fakeServer.successfulRequests;
    for (let callNumber = 1; callNumber <= CALLS_PER_SAMPLE; callNumber++) {
      const result = await rpc.request("tools/call", {
        name: "destination-create",
        arguments: {
          name: `memory-benchmark-${implementation.name}-${sampleNumber}-${callNumber}`,
          provider: null,
          accessKey: "benchmark-access-key",
          bucket: "benchmark-bucket",
          region: "benchmark-region",
          endpoint: "http://storage.invalid",
          secretAccessKey: "benchmark-secret-access-key",
          additionalFlags: [],
        },
      });
      assertSuccessfulToolCall(result, implementation.label, callNumber);
    }

    const successfulCallCount = fakeServer.successfulRequests - requestCountBeforeCalls;
    if (successfulCallCount !== CALLS_PER_SAMPLE) {
      throw new Error(
        `${implementation.label} completed ${successfulCallCount} successful fake HTTP requests; expected ${CALLS_PER_SAMPLE}`,
      );
    }

    const afterCalls = await readMemory(pid);
    return { initialized, afterCalls };
  } finally {
    await stopChild(child);
  }
}

function assertDestinationToolListed(result: unknown, label: string): void {
  if (!isObject(result) || !Array.isArray(result.tools)) {
    throw new Error(`${label} returned an invalid tools/list result`);
  }
  const hasDestinationCreate = result.tools.some(
    (tool) => isObject(tool) && tool.name === "destination-create",
  );
  if (!hasDestinationCreate) {
    throw new Error(`${label} tools/list did not include destination-create`);
  }
}

function assertSuccessfulToolCall(result: unknown, label: string, callNumber: number): void {
  if (!isObject(result) || !Array.isArray(result.content)) {
    throw new Error(`${label} destination-create call ${callNumber} returned an invalid result`);
  }
  if (result.isError === true) {
    throw new Error(
      `${label} destination-create call ${callNumber} failed: ${describeUnknown(result.content)}`,
    );
  }
}

async function readMemory(pid: number): Promise<MemoryReading> {
  const path = `/proc/${pid}/smaps_rollup`;
  let contents: string;
  try {
    contents = await readFile(path, "utf8");
  } catch (error) {
    throw new Error(`Could not read memory statistics from ${path}`, { cause: error });
  }

  const rssMatch = contents.match(/^Rss:\s+(\d+)\s+kB$/m);
  const pssMatch = contents.match(/^Pss:\s+(\d+)\s+kB$/m);
  if (rssMatch?.[1] === undefined || pssMatch?.[1] === undefined) {
    throw new Error(`${path} did not contain both Rss and Pss totals`);
  }

  return {
    rssKiB: Number(rssMatch[1]),
    pssKiB: Number(pssMatch[1]),
  };
}

async function stopChild(child: ChildProcessWithoutNullStreams): Promise<void> {
  if (closedChildren.has(child)) {
    return;
  }

  if (!child.stdin.destroyed) {
    child.stdin.end();
  }
  if (await waitForClose(child, 750)) {
    return;
  }

  child.kill("SIGTERM");
  if (await waitForClose(child, 750)) {
    return;
  }

  child.kill("SIGKILL");
  await waitForClose(child, 2_000);
}

function waitForClose(
  child: ChildProcessWithoutNullStreams,
  timeoutMilliseconds: number,
): Promise<boolean> {
  if (closedChildren.has(child)) {
    return Promise.resolve(true);
  }

  return new Promise<boolean>((resolvePromise) => {
    const onClose = () => {
      clearTimeout(timer);
      resolvePromise(true);
    };
    const timer = setTimeout(() => {
      child.off("close", onClose);
      resolvePromise(false);
    }, timeoutMilliseconds);
    child.once("close", onClose);
  });
}

function median(values: number[]): number {
  if (values.length === 0) {
    throw new Error("Cannot compute a median without samples");
  }
  const sorted = [...values].sort((left, right) => left - right);
  const middle = Math.floor(sorted.length / 2);
  const upper = sorted[middle];
  if (upper === undefined) {
    throw new Error("Median calculation failed");
  }
  if (sorted.length % 2 === 1) {
    return upper;
  }
  const lower = sorted[middle - 1];
  if (lower === undefined) {
    throw new Error("Median calculation failed");
  }
  return (lower + upper) / 2;
}

function formatKiB(value: number): string {
  return new Intl.NumberFormat("en-US", {
    maximumFractionDigits: 1,
    minimumFractionDigits: Number.isInteger(value) ? 0 : 1,
  }).format(value);
}

function formatRatio(native: number, sdk: number): string {
  return `${(sdk / native).toFixed(2)}x`;
}

function formatReduction(native: number, sdk: number): string {
  return `${((1 - native / sdk) * 100).toFixed(1)}%`;
}

function printSample(
  sampleNumber: number,
  sampleCount: number,
  implementation: Implementation,
  reading: SampleReading,
): void {
  console.log(
    `  ${sampleNumber}/${sampleCount} ${implementation.label.padEnd(10)} ` +
      `initialized RSS ${formatKiB(reading.initialized.rssKiB)} KiB, ` +
      `PSS ${formatKiB(reading.initialized.pssKiB)} KiB; ` +
      `after ${CALLS_PER_SAMPLE} calls RSS ${formatKiB(reading.afterCalls.rssKiB)} KiB, ` +
      `PSS ${formatKiB(reading.afterCalls.pssKiB)} KiB`,
  );
}

function printSummary(
  sampleCount: number,
  readings: Record<ImplementationName, SampleReading[]>,
): void {
  const rows = [
    {
      checkpoint: "Initialized + tools/list",
      metric: "RSS",
      native: median(readings.native.map((sample) => sample.initialized.rssKiB)),
      sdk: median(readings.sdk.map((sample) => sample.initialized.rssKiB)),
    },
    {
      checkpoint: "Initialized + tools/list",
      metric: "PSS",
      native: median(readings.native.map((sample) => sample.initialized.pssKiB)),
      sdk: median(readings.sdk.map((sample) => sample.initialized.pssKiB)),
    },
    {
      checkpoint: `After ${CALLS_PER_SAMPLE} calls`,
      metric: "RSS",
      native: median(readings.native.map((sample) => sample.afterCalls.rssKiB)),
      sdk: median(readings.sdk.map((sample) => sample.afterCalls.rssKiB)),
    },
    {
      checkpoint: `After ${CALLS_PER_SAMPLE} calls`,
      metric: "PSS",
      native: median(readings.native.map((sample) => sample.afterCalls.pssKiB)),
      sdk: median(readings.sdk.map((sample) => sample.afterCalls.pssKiB)),
    },
  ];

  console.log(`\nMedian memory across ${sampleCount} fresh-process samples (KiB):`);
  console.log(
    `${"Checkpoint".padEnd(26)} ${"Metric".padEnd(6)} ${"Native".padStart(12)} ${"Legacy SDK".padStart(
      12,
    )} ${"SDK/native".padStart(12)} ${"Reduction".padStart(11)}`,
  );
  console.log("-".repeat(83));
  for (const row of rows) {
    console.log(
      `${row.checkpoint.padEnd(26)} ${row.metric.padEnd(6)} ${formatKiB(row.native).padStart(
        12,
      )} ${formatKiB(row.sdk).padStart(12)} ${formatRatio(row.native, row.sdk).padStart(
        12,
      )} ${formatReduction(row.native, row.sdk).padStart(11)}`,
    );
  }
  console.log("\nSDK/native is the improvement ratio; Reduction is native memory saved vs. SDK.");
}

async function cleanup(): Promise<void> {
  if (cleanupPromise !== undefined) {
    return cleanupPromise;
  }

  cleanupPromise = (async () => {
    await Promise.all([...activeChildren].map((child) => stopChild(child)));
    if (activeFakeServer !== undefined) {
      await activeFakeServer.close();
    }
  })();
  return cleanupPromise;
}

function handleSignal(signal: NodeJS.Signals): void {
  if (receivedSignal !== undefined) {
    return;
  }
  receivedSignal = signal;
  console.error(`\nReceived ${signal}; cleaning up benchmark processes...`);
  void cleanup();
}

async function main(): Promise<void> {
  const sampleCount = parseSampleCount(process.argv.slice(2));
  if (sampleCount === undefined) {
    return;
  }

  await preflight();
  activeFakeServer = new FakeDokployServer();
  const baseUrl = await activeFakeServer.listen();

  console.log("Dokploy MCP Linux memory benchmark");
  console.log(`  Native:     ${NATIVE_BINARY}`);
  console.log(`  Legacy SDK: ${process.execPath} ${LEGACY_ENTRY} (DOKPLOY_STDIO_MODE=sdk)`);
  console.log(
    `  Workload:   initialize + tools/list, then ${CALLS_PER_SAMPLE} destination-create calls`,
  );
  console.log(`  Samples:    ${sampleCount} per implementation\n`);

  const readings: Record<ImplementationName, SampleReading[]> = {
    native: [],
    sdk: [],
  };

  for (let sampleNumber = 1; sampleNumber <= sampleCount; sampleNumber++) {
    const order: ImplementationName[] =
      sampleNumber % 2 === 1 ? ["native", "sdk"] : ["sdk", "native"];
    for (const implementationName of order) {
      if (receivedSignal !== undefined) {
        throw new Error(`Benchmark interrupted by ${receivedSignal}`);
      }
      const implementation = implementations[implementationName];
      const reading = await runSample(implementation, sampleNumber, baseUrl, activeFakeServer);
      readings[implementationName].push(reading);
      printSample(sampleNumber, sampleCount, implementation, reading);
    }
  }

  printSummary(sampleCount, readings);
}

process.once("SIGINT", handleSignal);
process.once("SIGTERM", handleSignal);

try {
  await main();
} catch (error) {
  if (receivedSignal === undefined) {
    console.error(error instanceof Error ? error.stack : String(error));
  }
  process.exitCode = receivedSignal === "SIGINT" ? 130 : receivedSignal === "SIGTERM" ? 143 : 1;
} finally {
  await cleanup();
  process.off("SIGINT", handleSignal);
  process.off("SIGTERM", handleSignal);
}
