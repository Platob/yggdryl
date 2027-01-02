export interface DaemonStateFile {
  pid: number;
  version?: string;
  address: string;
  endpoint: string;
  openaiEndpoint?: string;
  mcpEndpoint?: string;
  startedAtNs?: number | string;
}

export interface HealthStatus {
  status: string;
  ok?: boolean;
  pid?: number;
  version?: string;
  address?: string;
  endpoint?: string;
  openaiEndpoint?: string;
  mcpEndpoint?: string;
  startedAtNs?: number | string;
  activeModel?: string | null;
  activeAgent?: string | null;
  uptimeMs?: number;
  [key: string]: unknown;
}

export interface ChatStreamParams {
  prompt: string;
  agent?: string;
  model?: string;
  maxTokens?: number;
  temperature?: number;
  system?: string;
}

export interface ChatStreamEvent {
  type: "start" | "delta" | "token" | "thinking" | "tool" | "done" | "error";
  content?: string;
  text?: string;
  delta?: string;
  model?: string;
  agentId?: string;
  stats?: Record<string, unknown>;
  error?: string;
  [key: string]: unknown;
}

export interface RpcCallOptions {
  autoServe?: boolean;
  timeoutMs?: number;
}

export class DaemonRpcError extends Error {
  public readonly code: number;
  public readonly data?: unknown;
  public readonly method: string;

  constructor(method: string, code: number, message: string, data?: unknown) {
    super(`RPC ${method} failed (${code}): ${message}`);
    this.name = "DaemonRpcError";
    this.method = method;
    this.code = code;
    this.data = data;
  }
}

export interface RpcTransport {
  call<T = unknown>(
    method: string,
    params?: Record<string, unknown>,
    options?: RpcCallOptions,
  ): Promise<T>;
  streamChat(
    params: ChatStreamParams,
    onEvent: (event: ChatStreamEvent) => void,
    options?: RpcCallOptions,
  ): Promise<Record<string, unknown> | void>;
  health(): Promise<HealthStatus | null>;
}

export interface StartDaemonOptions {
  addr?: string;
  foreground?: boolean;
  stateFile?: string;
  timeoutMs?: number;
  onStdout?: (line: string) => void;
  onStderr?: (line: string) => void;
}

export interface StartDaemonResult {
  pid: number;
  address: string;
  endpoint: string;
  openaiEndpoint: string;
  mcpEndpoint: string;
  version?: string;
  alreadyRunning?: boolean;
}

export interface StopDaemonResult {
  stopped: boolean;
  pid?: number;
  endpoint?: string;
  reason?: string;
}

export interface DaemonLifecycle {
  resolveBinary(): string;
  resolveStateFile(): string;
  readState(): Promise<DaemonStateFile | null>;
  probeHealth(endpoint?: string, timeoutMs?: number): Promise<HealthStatus | null>;
  startDaemon(options?: StartDaemonOptions): Promise<StartDaemonResult>;
  stopDaemon(): Promise<StopDaemonResult>;
}
