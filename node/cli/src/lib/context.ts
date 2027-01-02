import { CliOut, type TextWriter } from "./output.js";
import { DaemonClient } from "../server/daemon-client.js";
import { DaemonManager } from "../server/daemon-manager.js";
import type { DaemonLifecycle, RpcCallOptions, RpcTransport } from "../server/types.js";

export interface CliContextOptions {
  transport?: RpcTransport;
  daemon?: DaemonLifecycle;
  stdout?: TextWriter;
  stderr?: TextWriter;
  stdin?: NodeJS.ReadableStream | string;
  env?: NodeJS.ProcessEnv;
  cwd?: string;
  isTTY?: boolean;
  noColor?: boolean;
  autoServe?: boolean;
}

export class CliContext {
  public readonly transport: RpcTransport;
  public readonly daemon: DaemonLifecycle;
  public readonly stdout: TextWriter;
  public readonly stderr: TextWriter;
  public readonly stdin?: NodeJS.ReadableStream | string;
  public readonly env: NodeJS.ProcessEnv;
  public readonly cwd: string;
  public readonly isTTY: boolean;
  private _noColor: boolean;
  private _autoServe: boolean;
  private _out: CliOut;

  constructor(options: CliContextOptions = {}) {
    this.env = options.env ?? process.env;
    this.cwd = options.cwd ?? process.cwd();
    this.stdout = options.stdout ?? process.stdout;
    this.stderr = options.stderr ?? process.stderr;
    this.stdin = options.stdin ?? process.stdin;
    this.isTTY = options.isTTY ?? Boolean(process.stdout.isTTY && process.stdin.isTTY);

    const manager = new DaemonManager(this.env, this.cwd);
    this.daemon = options.daemon ?? manager;
    this.transport = options.transport ?? new DaemonClient(manager, this.env, this.cwd);

    const envNoColor =
      Boolean(this.env["NO_COLOR"]) || this.env["FORCE_COLOR"] === "0" || this.env["TERM"] === "dumb";
    this._noColor = Boolean(options.noColor) || envNoColor;
    this._autoServe = Boolean(options.autoServe) || this.env["YGGDRYL_AUTO_SERVE"] === "1";
    this._out = new CliOut(this.stdout, this.stderr, !this._noColor);
  }

  get out(): CliOut {
    return this._out;
  }

  get noColor(): boolean {
    return this._noColor;
  }

  get autoServe(): boolean {
    return this._autoServe;
  }

  applyGlobalFlags(flags: { color?: boolean; autoServe?: boolean }): void {
    if (flags.color === false && !this._noColor) {
      this._noColor = true;
      this._out = new CliOut(this.stdout, this.stderr, false);
    }
    if (flags.autoServe) {
      this._autoServe = true;
    }
  }

  rpcOptions(overrides?: RpcCallOptions): RpcCallOptions {
    return {
      autoServe: overrides?.autoServe ?? this._autoServe,
      timeoutMs: overrides?.timeoutMs,
    };
  }
}
