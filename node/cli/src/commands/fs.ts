import { Option, type Command } from "@commander-js/extra-typings";
import type { CliContext } from "../lib/context.js";

export function registerFsCommand(program: Command, getCtx: () => CliContext): void {
  const fs = program
    .command("fs")
    .summary(
      "Universal BaseURI filesystem, <65 KB headers, UTF-8/CP-1252 cat/put, streaming XXH3 hash, codecs & ZIP archives",
    );

  fs.command("ls")
    .summary("Stream-list entries under any local, S3, HF, HTTP, or virtual mem:// URI")
    .argument("<uri>", "Directory or file URI")
    .option("-r, --recursive", "List recursively")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runFsLs } = await import("./fs-runtime.js");
      await runFsLs(getCtx(), uri, opts);
    });

  fs.command("glob")
    .summary("Match objects/files across local or remote storage using glob patterns")
    .argument("<pattern>", "URI glob pattern (e.g. `s3://bucket/events/**/*.parquet`)")
    .option("--json", "Output machine-readable JSON")
    .action(async (pattern, opts) => {
      const { runFsGlob } = await import("./fs-runtime.js");
      await runFsGlob(getCtx(), pattern, opts);
    });

  fs.command("cat")
    .alias("read")
    .summary("Stream & print UTF-8 / Windows-1252 (CP-1252) sanitized text from any URI")
    .argument("<uri>", "Target file or object URI")
    .option("--max-bytes <n>", "Maximum bytes to read", (v) => Number.parseInt(v, 10))
    .option("--encoding <enc>", "Explicit text encoding (`auto`, `utf8`, `cp1252`, `latin1`)", "auto")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runFsCat } = await import("./fs-runtime.js");
      await runFsCat(getCtx(), uri, opts);
    });

  fs.command("put")
    .alias("write")
    .summary("Write inline text, stdin, or source URI bytes directly to any target URI")
    .argument("<uri>", "Destination URI or path")
    .option("-c, --content <text>", "Inline UTF-8 text payload to write")
    .option("-i, --input <source-uri>", "Source URI or local file path (or `-` for stdin)")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runFsPut } = await import("./fs-runtime.js");
      await runFsPut(getCtx(), uri, opts);
    });

  fs.command("cp")
    .summary("Stream-copy a file or directory prefix between any two BaseURI schemes")
    .argument("<source>", "Source URI or path")
    .argument("<target>", "Target URI or path")
    .option("-r, --recursive", "Copy directories / prefixes recursively")
    .option("--json", "Output machine-readable JSON")
    .action(async (source, target, opts) => {
      const { runFsCp } = await import("./fs-runtime.js");
      await runFsCp(getCtx(), source, target, opts);
    });

  fs.command("mv")
    .summary("Atomically move or rename an object/file between BaseURI locators")
    .argument("<source>", "Source URI or path")
    .argument("<target>", "Target URI or path")
    .option("--json", "Output machine-readable JSON")
    .action(async (source, target, opts) => {
      const { runFsMv } = await import("./fs-runtime.js");
      await runFsMv(getCtx(), source, target, opts);
    });

  fs.command("rm")
    .summary("Remove a file, object, or prefix across local, mem://, or S3 storage")
    .argument("<uri>", "Target URI or path to delete")
    .option("-r, --recursive", "Delete prefix/directory recursively")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runFsRm } = await import("./fs-runtime.js");
      await runFsRm(getCtx(), uri, opts);
    });

  fs.command("stat")
    .alias("headers")
    .summary("Inspect generalized <65 KB Headers, MediaType, byte length & xxh3_64 digest")
    .argument("<uri>", "Target URI or path")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runFsStat } = await import("./fs-runtime.js");
      await runFsStat(getCtx(), uri, opts);
    });

  fs.command("hash")
    .summary("Compute fast streaming 64-bit & 128-bit XXH3 digests (`xxh3_64` & `xxh3_128`) over any URI")
    .argument("<uri>", "Target URI or path")
    .option("--seed <u64>", "Optional 64-bit unsigned integer hash seed")
    .option("--json", "Output machine-readable JSON")
    .action(async (uri, opts) => {
      const { runFsHash } = await import("./fs-runtime.js");
      await runFsHash(getCtx(), uri, opts);
    });

  fs.command("compress")
    .summary("Stream-compress a source URI to target URI (`gzip`, `zstd`, `lz4`, `auto`)")
    .argument("<source>", "Source URI")
    .argument("<target>", "Target compressed URI")
    .addOption(
      new Option("--codec <codec>", "Compression codec")
        .choices(["gzip", "zstd", "lz4", "auto"])
        .default("auto"),
    )
    .addOption(
      new Option("--level <level>", "Compression level preset")
        .choices(["fast", "balanced", "best"])
        .default("balanced"),
    )
    .option("--json", "Output machine-readable JSON")
    .action(async (source, target, opts) => {
      const { runFsCompress } = await import("./fs-runtime.js");
      await runFsCompress(getCtx(), source, target, opts);
    });

  fs.command("decompress")
    .summary("Stream-decompress an archive/stream URI to target URI")
    .argument("<source>", "Compressed source URI")
    .argument("<target>", "Decompressed target URI")
    .option("--json", "Output machine-readable JSON")
    .action(async (source, target, opts) => {
      const { runFsDecompress } = await import("./fs-runtime.js");
      await runFsDecompress(getCtx(), source, target, opts);
    });

  const zip = fs
    .command("zip")
    .summary("Inspect, pack, or unpack multi-entry ZIP archives via BaseURI streams");

  zip
    .command("list")
    .summary("List entries inside a ZIP archive")
    .argument("<archive>", "Archive URI or path")
    .option("--json", "Output machine-readable JSON")
    .action(async (archive, opts) => {
      const { runFsZip } = await import("./fs-runtime.js");
      await runFsZip(getCtx(), "list", archive, [], undefined, opts);
    });

  zip
    .command("pack")
    .summary("Pack one or more source URIs/paths into a ZIP archive")
    .argument("<archive>", "Target archive URI or path")
    .argument("<sources...>", "Source files or folders")
    .option("--json", "Output machine-readable JSON")
    .action(async (archive, sources, opts) => {
      const { runFsZip } = await import("./fs-runtime.js");
      await runFsZip(getCtx(), "pack", archive, sources, undefined, opts);
    });

  zip
    .command("unpack")
    .summary("Unpack a ZIP archive into a target directory URI/path")
    .argument("<archive>", "Source archive URI or path")
    .argument("<target-dir>", "Target extraction directory")
    .option("--json", "Output machine-readable JSON")
    .action(async (archive, targetDir, opts) => {
      const { runFsZip } = await import("./fs-runtime.js");
      await runFsZip(getCtx(), "unpack", archive, [], targetDir, opts);
    });
}
