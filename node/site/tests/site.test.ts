import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { startYggdrylSiteServer, type YggdrylSiteServerHandle } from "../src/index.js";

describe("@yggdryl/site Interactive Web Workbench & Hybrid WASM/Daemon HTTP Server", () => {
  let site: YggdrylSiteServerHandle;
  let tmpDir = "";

  beforeAll(async () => {
    tmpDir = await mkdtemp(path.join(os.tmpdir(), "yggdryl-site-test-"));
    site = await startYggdrylSiteServer({
      host: "127.0.0.1",
      port: 0,
      cwd: tmpDir,
      env: {
        ...process.env,
        YGGDRYL_HOME_CACHE: path.join(tmpDir, "cache"),
        // Point to an unallocated port so site exercises in-process @yggdryl/wasm + one-shot daemon RPC cleanly
        YGGDRYL_DAEMON_URL: "http://127.0.0.1:59997",
      },
    });
  });

  afterAll(async () => {
    if (site) await site.close();
    if (tmpDir) await rm(tmpDir, { recursive: true, force: true });
  });

  async function rpc<T = Record<string, unknown>>(
    method: string,
    params: Record<string, unknown> = {},
  ): Promise<T> {
    const resp = await fetch(`${site.url}/api/rpc`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    });
    expect(resp.status).toBe(200);
    const json = (await resp.json()) as { result?: T; error?: { code: number; message: string } };
    if (json.error) {
      throw new Error(`RPC ${method} error (${json.error.code}): ${json.error.message}`);
    }
    return json.result as T;
  }

  it("serves all static workbench UI assets (HTML, CSS, JS, SVG) and site metadata", async () => {
    const htmlResp = await fetch(`${site.url}/`);
    expect(htmlResp.status).toBe(200);
    expect(htmlResp.headers.get("content-type")).toContain("text/html");
    const html = await htmlResp.text();
    expect(html).toContain("Yggdryl Workbench");
    expect(html).toContain("Universal 9-Format Table I/O Lab");
    expect(html).toContain("Apache Iceberg Format Version 3 Explorer");

    const cssResp = await fetch(`${site.url}/styles.css`);
    expect(cssResp.status).toBe(200);
    expect(await cssResp.text()).toContain("--cyan");

    const jsResp = await fetch(`${site.url}/app.js`);
    expect(jsResp.status).toBe(200);
    expect(await jsResp.text()).toContain("callRpc");

    const svgResp = await fetch(`${site.url}/favicon.svg`);
    expect(svgResp.status).toBe(200);

    const infoResp = await fetch(`${site.url}/api/site-info`);
    expect(infoResp.status).toBe(200);
    const info = (await infoResp.json()) as { ok: boolean; wasm: { loaded: boolean } };
    expect(info.ok).toBe(true);
    expect(info.wasm.loaded).toBe(true);

    const healthResp = await fetch(`${site.url}/health`);
    expect(healthResp.status).toBe(200);
  });

  it("drives all 7 workbench tabs live over HTTP (/api/rpc, /v1/models, /mcp)", async () => {
    // Tab 1: Overview & Topology + MemoryLimits
    const status = await rpc("system.status");
    expect(status["status"]).toBe("ok");

    const hw = await rpc("hardware.show");
    expect(hw["topology"]).toBeDefined();

    await rpc("memory.limits.set", { ram_max_bytes: 12 * 1024 ** 3 });
    const lim = await rpc<{ limits: { ram_max_bytes: number } }>("memory.limits.show");
    expect(lim.limits.ram_max_bytes).toBe(12 * 1024 ** 3);
    await rpc("memory.limits.reset");

    // Tab 2: Models & 3-Tier Placement + OpenAI /v1/models
    const recs = await rpc<{ recommendations: unknown[] }>("models.recommend", { limit: 4 });
    expect(recs.recommendations.length).toBeGreaterThan(0);

    const shown = await rpc("models.show", { model: "qwen3-30b-a3b-q4" });
    expect(shown["plan"]).toBeDefined();

    const v1Resp = await fetch(`${site.url}/v1/models`);
    expect(v1Resp.status).toBe(200);
    const v1Body = (await v1Resp.json()) as { object: string; data: unknown[] };
    expect(v1Body.object).toBe("list");
    expect(v1Body.data.length).toBeGreaterThan(3);

    // Tab 3: Engine & MemoryLedger
    const admit = await rpc("engine.admit", {
      model: "qwen3-8b-q4",
      requested_context_tokens: 16384,
    });
    expect(admit).toBeDefined();

    // Tab 5 & 6: Universal Data I/O Lab (overwrite -> append-by -> merge-by -> overwrite-range) + SQL + Iceberg v3
    const labUri = "mem://site_test/events.parquet";
    await rpc("data.write", {
      uri: labUri,
      mode: "overwrite",
      rows: [
        { id: 1, region: "EU", v: 10 },
        { id: 2, region: "US", v: 20 },
      ],
    });
    await rpc("data.write", {
      uri: labUri,
      mode: "merge-by",
      by: "id",
      order_by: "v",
      keep: "last",
      rows: [
        { id: 2, region: "US", v: 220 },
        { id: 3, region: "APAC", v: 30 },
      ],
    });
    const sqlRes = await rpc<{ row_count: number; rows: Array<{ total_v: number }> }>("sql.query", {
      query: "SELECT SUM(v) AS total_v FROM events",
      bindings: { events: labUri },
    });
    expect(sqlRes.row_count).toBe(1);
    expect(Number(sqlRes.rows[0]?.total_v)).toBe(260);

    // Iceberg v3 in-memory warehouse
    const iceUri = "mem://site_test/ice_tbl";
    await rpc("data.write", {
      uri: iceUri,
      format: "iceberg",
      mode: "overwrite",
      rows: [{ id: 1, tier: "gold" }],
    });
    await rpc("iceberg.create_branch", { uri: iceUri, branch: "dev" });
    const branches = await rpc<{ branches: unknown[] }>("iceberg.branches", { uri: iceUri });
    expect(JSON.stringify(branches.branches)).toContain("dev");

    // Tab 7: URI Inspector & MCP HTTP
    const uriInfo = await rpc("uri.inspect", {
      uri: "arn:aws:s3:::yggdryl/events/part.parquet",
    });
    expect(uriInfo["is_arn"]).toBe(true);

    const mcpResp = await fetch(`${site.url}/mcp`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list", params: {} }),
    });
    expect(mcpResp.status).toBe(200);
  });

  it("handles HTTP & JSON-RPC edge cases cleanly (CORS OPTIONS, malformed JSON, missing method, unknown method, 404)", async () => {
    const optResp = await fetch(`${site.url}/api/rpc`, { method: "OPTIONS" });
    expect(optResp.status).toBe(204);

    const badJson = await fetch(`${site.url}/api/rpc`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: "{bad json",
    });
    expect(badJson.status).toBe(400);
    const badJsonBody = (await badJson.json()) as { error: { code: number } };
    expect(badJsonBody.error.code).toBe(-32700);

    const missingMethod = await fetch(`${site.url}/api/rpc`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 2, params: {} }),
    });
    expect(missingMethod.status).toBe(400);
    const missingBody = (await missingMethod.json()) as { error: { code: number } };
    expect(missingBody.error.code).toBe(-32600);

    const unknownMethod = await fetch(`${site.url}/api/rpc`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: 3, method: "nonexistent.domain.op", params: {} }),
    });
    expect(unknownMethod.status).toBe(200);
    const unknownBody = (await unknownMethod.json()) as { error: { code: number } };
    expect(unknownBody.error.code).toBe(-32601);

    const notFound = await fetch(`${site.url}/does-not-exist`);
    expect(notFound.status).toBe(404);
  });
});
