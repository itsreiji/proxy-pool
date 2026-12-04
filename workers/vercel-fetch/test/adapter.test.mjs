import test from "node:test";
import assert from "node:assert/strict";
import { contract, env, request } from "../../fetch-relay/test/contract.mjs";
import adapter from "../api/relay.js";

async function handle(request, config) {
  const keys = ["MAGPIE_RELAY_TOKEN", "MAGPIE_RELAY_USER", "MAGPIE_RELAY_PASSWORD", "MAGPIE_RELAY_ALLOWED_ORIGINS", "MAGPIE_RELAY_BASE_PATH"];
  const saved = keys.map((key) => process.env[key]);
  try {
    for (const key of keys) {
      if (config[key] === undefined) delete process.env[key];
      else process.env[key] = config[key];
    }
    return await adapter.fetch(request);
  } finally {
    keys.forEach((key, index) => {
      if (saved[index] === undefined) delete process.env[key];
      else process.env[key] = saved[index];
    });
  }
}
contract("Vercel adapter", handle);
test("Vercel exposes no tunnel route", async () => {
  assert.equal((await handle(request({ path: "/tunnel", method: "GET", headers: { Upgrade: "websocket" } }), env())).status, 404);
});
