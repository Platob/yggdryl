import { CliContext, type CliContextOptions } from "../src/lib/context.js";
import { runCli } from "../src/program.js";
import type {
  ChatStreamEvent,
  ChatStreamParams,
  DaemonLifecycle,
  DaemonStateFile,
  HealthStatus,
  RpcCallOptions,
  RpcTransport,
  StartDaemonOptions,
  StartDaemonResult,
  StopDaemonResult,
} from "../src/server/types.js";

export interface RecordedRpcCall {
  method: string;
  params: Record<string, unknown>;
  options?: RpcCallOptions;
}

export type RpcHandler = (
  params: Record<string, unknown>,
  options?: RpcCallOptions,
) => unknown | Promise<unknown>;

export class MockRpcTransport implements RpcTransport {
  public readonly calls: RecordedRpcCall[] = [];
  public readonly streamCalls: ChatStreamParams[] = [];
  public healthStatus: HealthStatus | null = {
    status: "ok",
    ok: true,
    pid: 9101,
    version: "0.1.0",
    address: "127.0.0.1:41117",
    endpoint: "http://127.0.0.1:41117",
    openaiEndpoint: "http://127.0.0.1:41117/v1",
    mcpEndpoint: "http://127.0.0.1:41117/mcp",
    activeModel: "qwen3-8b-q4_k_m",
    activeAgent: "root-architect",
  };
  public streamChunks: string[] = ["Hello ", "from ", "Yggdryl 3-Tier Engine!"];
  private readonly handlers = new Map<string, RpcHandler>();

  on(method: string, handler: RpcHandler): this {
    this.handlers.set(method, handler);
    return this;
  }

  async health(): Promise<HealthStatus | null> {
    return this.healthStatus;
  }

  async call<T = unknown>(
    method: string,
    params: Record<string, unknown> = {},
    options?: RpcCallOptions,
  ): Promise<T> {
    this.calls.push({ method, params, options });
    const handler = this.handlers.get(method);
    if (handler) {
      return (await handler(params, options)) as T;
    }
    return { ok: true, method, ...params } as T;
  }

  async streamChat(
    params: ChatStreamParams,
    onEvent: (event: ChatStreamEvent) => void,
  ): Promise<Record<string, unknown> | void> {
    this.streamCalls.push(params);
    onEvent({ type: "start", model: params.model ?? "qwen3-8b-q4_k_m" });
    for (const chunk of this.streamChunks) {
      onEvent({ type: "delta", delta: chunk, content: chunk, text: chunk });
    }
    const stats = { outputTokens: this.streamChunks.length * 2, tokPerSec: 64.2 };
    onEvent({ type: "done", stats });
    return { stats };
  }
}

export class MockDaemonLifecycle implements DaemonLifecycle {
  public startCalls: StartDaemonOptions[] = [];
  public stopCalls = 0;
  public state: DaemonStateFile | null = null;

  resolveBinary(): string {
    return "yggdryl-daemon";
  }

  resolveStateFile(): string {
    return "/tmp/yggdryl-test/daemon.json";
  }

  async readState(): Promise<DaemonStateFile | null> {
    return this.state;
  }

  async probeHealth(): Promise<HealthStatus | null> {
    return {
      status: "ok",
      ok: true,
      pid: 9101,
      endpoint: "http://127.0.0.1:41117",
    };
  }

  async startDaemon(options: StartDaemonOptions = {}): Promise<StartDaemonResult> {
    this.startCalls.push(options);
    const addr = options.addr ?? "127.0.0.1:41117";
    const local = `http://${addr.replace(/^0\.0\.0\.0:/, "127.0.0.1:")}`;
    return {
      pid: 9242,
      address: addr,
      endpoint: local,
      openaiEndpoint: `${local}/v1`,
      mcpEndpoint: `${local}/mcp`,
      version: "0.1.0",
    };
  }

  async stopDaemon(): Promise<StopDaemonResult> {
    this.stopCalls += 1;
    return {
      stopped: true,
      pid: 9242,
      endpoint: "http://127.0.0.1:41117",
    };
  }
}

export interface CliTestHarness {
  ctx: CliContext;
  transport: MockRpcTransport;
  daemon: MockDaemonLifecycle;
  readonly stdout: string;
  readonly stderr: string;
  clearOutput(): void;
  exec(...args: string[]): Promise<number>;
}

export function createTestHarness(options: Partial<CliContextOptions> = {}): CliTestHarness {
  let outBuf = "";
  let errBuf = "";
  const transport = (options.transport as MockRpcTransport | undefined) ?? new MockRpcTransport();
  const daemon = (options.daemon as MockDaemonLifecycle | undefined) ?? new MockDaemonLifecycle();

  const ctx = new CliContext({
    transport,
    daemon,
    stdout: {
      write(chunk: string) {
        outBuf += chunk;
      },
    },
    stderr: {
      write(chunk: string) {
        errBuf += chunk;
      },
    },
    stdin: options.stdin,
    env: options.env ?? { NO_COLOR: "1" },
    cwd: options.cwd ?? process.cwd(),
    isTTY: options.isTTY ?? false,
    noColor: options.noColor ?? true,
  });

  return {
    ctx,
    transport,
    daemon,
    get stdout() {
      return outBuf;
    },
    get stderr() {
      return errBuf;
    },
    clearOutput() {
      outBuf = "";
      errBuf = "";
    },
    async exec(...args: string[]) {
      return await runCli(["node", "yggdryl", ...args], ctx);
    },
  };
}
