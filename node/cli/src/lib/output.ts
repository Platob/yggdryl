// eslint-disable-next-line no-control-regex
const ANSI_REGEX = /\x1B\[[0-9;]*m/g;

export function stripAnsi(text: string): string {
  return text.replace(ANSI_REGEX, "");
}

export function visibleWidth(text: string): string["length"] {
  return Array.from(stripAnsi(text)).length;
}

export interface Colorizer {
  readonly enabled: boolean;
  bold(s: string): string;
  dim(s: string): string;
  cyan(s: string): string;
  green(s: string): string;
  yellow(s: string): string;
  red(s: string): string;
  magenta(s: string): string;
  blue(s: string): string;
  gray(s: string): string;
  boldCyan(s: string): string;
  boldGreen(s: string): string;
}

export function createColorizer(enabled: boolean): Colorizer {
  const wrap = (open: string, close: string) => (s: string) =>
    enabled && s.length > 0 ? `\x1b[${open}m${s}\x1b[${close}m` : s;

  const bold = wrap("1", "22");
  const dim = wrap("2", "22");
  const cyan = wrap("36", "39");
  const green = wrap("32", "39");
  const yellow = wrap("33", "39");
  const red = wrap("31", "39");
  const magenta = wrap("35", "39");
  const blue = wrap("34", "39");
  const gray = wrap("90", "39");

  return {
    enabled,
    bold,
    dim,
    cyan,
    green,
    yellow,
    red,
    magenta,
    blue,
    gray,
    boldCyan: (s: string) => bold(cyan(s)),
    boldGreen: (s: string) => bold(green(s)),
  };
}

export interface TextWriter {
  write(chunk: string): boolean | void;
}

export class CliOut {
  public readonly c: Colorizer;

  constructor(
    public readonly stdout: TextWriter,
    public readonly stderr: TextWriter,
    colorEnabled: boolean,
  ) {
    this.c = createColorizer(colorEnabled);
  }

  write(text: string): void {
    this.stdout.write(text);
  }

  println(line = ""): void {
    this.stdout.write(`${line}\n`);
  }

  errorln(line: string): void {
    this.stderr.write(`${this.c.red(line)}\n`);
  }

  json(value: unknown): void {
    this.stdout.write(`${JSON.stringify(value, null, 2)}\n`);
  }

  section(title: string): void {
    this.println(this.c.boldCyan(title));
  }

  kv(label: string, value: string, labelWidth = 20): void {
    const padded = `${label}:`.padEnd(labelWidth);
    this.println(`  ${this.c.dim(padded)} ${value}`);
  }
}
