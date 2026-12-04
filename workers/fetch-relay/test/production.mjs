import test from "node:test";
import assert from "node:assert/strict";
import cloudflare from "../../cloudflare-tunnel/src/index.js";
import vercel from "../../vercel-fetch/api/relay.js";

for (const [label, adapter] of [["Cloudflare", cloudflare], ["Vercel", vercel]]) {
  test(`${label}: shipped adapter cannot enable fetch with headers or environment`, async () => {
    const credential = "synthetic";
    const config = {
      MAGPIE_RELAY_TOKEN: credential,
      MAGPIE_RELAY_ALLOWED_ORIGINS: '["https://api.example"]',
      MAGPIE_RELAY_FETCH_ENABLED: "true",
      MAGPIE_RELAY_CONNECTOR: "https://other.example",
    };
    const saved = { ...process.env };
    const originalFetch = globalThis.fetch;
    let fetches = 0, reads = 0;
    globalThis.fetch = () => { fetches++; throw new Error("no network permitted"); };
    try {
      delete process.env.MAGPIE_RELAY_USER;
      delete process.env.MAGPIE_RELAY_PASSWORD;
      delete process.env.MAGPIE_RELAY_BASE_PATH;
      Object.assign(process.env, config);
      const result = await adapter.fetch({
        url: "https://relay.example/fetch", method: "POST",
        headers: new Headers({ "x-relay-auth": credential, "x-relay-target": "https://api.example", "x-relay-path": "/", "x-relay-connector": "https://other.example" }),
        get body() { reads++; throw new Error("body must not be accessed"); },
      }, config);
      assert.equal(result.status, 502);
      assert.equal(result.headers.get("x-relay-error"), "safety-unavailable");
      assert.equal(reads, 0); assert.equal(fetches, 0);
    } finally {
      globalThis.fetch = originalFetch;
      for (const key of Object.keys(process.env)) if (!(key in saved)) delete process.env[key];
      Object.assign(process.env, saved);
    }
  });
}
