import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { reset, state } from "./egress.mjs";

const fixture = JSON.parse(await readFile(new URL("../../../tests/fixtures/fetch-contract.json", import.meta.url)));
const credential = "synthetic";
export const env = () => ({ MAGPIE_RELAY_TOKEN: credential, MAGPIE_RELAY_ALLOWED_ORIGINS: JSON.stringify(fixture.allowed_origins) });
export function request({ path = "/fetch", method = "POST", headers = {}, body = null, signal = new AbortController().signal } = {}) {
  let reads = 0;
  return {
    url: `https://relay.example${path}`, method, signal,
    headers: new Headers({ "x-relay-auth": credential, "x-relay-target": "https://api.example", "x-relay-path": "/", ...headers }),
    get body() { reads++; return body; },
    get bodyReads() { return reads; },
  };
}
function noEgress(req) {
  assert.equal(req.bodyReads, 0);
  assert.equal(state.resolves, 0);
  assert.equal(state.opens.length, 0);
  assert.equal(state.sends.length, 0);
}

export function contract(label, handle) {
  test(`${label}: auth rejects before body, DNS or egress`, async () => {
    const basicEnv = { MAGPIE_RELAY_USER: "fixture", MAGPIE_RELAY_PASSWORD: credential };
    for (const [config, token, basic, status] of [
      [{}, credential, null, 403],
      [env(), null, null, 401], [env(), "invalid", null, 401],
      [env(), credential, "Basic invalid", 401],
      [basicEnv, null, "Basic invalid", 407],
      [basicEnv, null, `Basic ${btoa("fixture:invalid")}`, 407],
      [basicEnv, credential, null, 401],
      [{ ...env(), ...basicEnv }, credential, null, 403],
      [{ MAGPIE_RELAY_USER: "fixture" }, null, null, 403],
    ]) {
      reset();
      const req = request();
      req.headers.delete("x-relay-auth");
      if (token !== null) req.headers.set("x-relay-auth", token);
      if (basic !== null) req.headers.set("proxy-authorization", basic);
      const result = await handle(req, config);
      assert.equal(result.status, status);
      assert.ok(!(await result.text()).includes(credential));
      noEgress(req);
    }
  });

  test(`${label}: authenticated health is empty and does not test egress safety`, async () => {
    for (const basic of [false, true]) {
      reset(); state.supported = false;
      const req = request({ path: "/health", method: "HEAD" });
      let config = env();
      if (basic) {
        config = { MAGPIE_RELAY_USER: "fixture", MAGPIE_RELAY_PASSWORD: credential };
        req.headers.delete("x-relay-auth");
        req.headers.set("proxy-authorization", `Basic ${btoa(`fixture:${credential}`)}`);
      }
      const result = await handle(req, config);
      assert.equal(result.status, 204);
      assert.equal(result.body, null);
      noEgress(req);
    }
  });

  test(`${label}: shared destination fixtures pin syntax and approval independently`, async () => {
    for (const row of fixture.cases) {
      reset();
      const req = request();
      // Preserve raw occurrences here, before a platform's Headers merges them.
      const headers = req.headers;
      req.headers = {
        get(name) {
          if (name.toLowerCase() === "x-relay-target") return row.targets.length ? row.targets.join(", ") : null;
          if (name.toLowerCase() === "x-relay-path") return row.paths.length ? row.paths.join(", ") : null;
          return headers.get(name);
        },
        [Symbol.iterator]: () => headers[Symbol.iterator](),
      };
      const result = await handle(req, env());
      assert.equal(result.status, row.url ? 200 : row.parses ? 403 : 400, row.id);
      assert.equal(state.sends.length, row.url ? 1 : 0, row.id);
      if (row.url) {
        assert.ok(state.sends[0].url === row.url, row.id);
        await result.text();
      } else noEgress(req);
    }
  });

  test(`${label}: wire limits, deny-empty and invalid operator approvals`, async () => {
    for (const [origin, path, status] of [
      ["https://api.example", "/" + "a".repeat(fixture.path_max_bytes - 1), 200],
      ["https://api.example", "/" + "a".repeat(fixture.path_max_bytes), 400],
      ["https://" + "a.".repeat(1016) + "examplea", "/", 403],
      ["https://" + "a.".repeat(1016) + "exampleaa", "/", 400],
    ]) {
      reset();
      const result = await handle(request({ headers: { "x-relay-target": origin, "x-relay-path": path } }), env());
      assert.equal(result.status, status);
      await result.text();
    }
    for (const approvals of [undefined, "[]", '["https://api.example","*"]', "null", "invalid"]) {
      reset();
      const req = request();
      const result = await handle(req, { ...env(), MAGPIE_RELAY_ALLOWED_ORIGINS: approvals });
      assert.equal(result.status, 403);
      noEgress(req);
    }
  });

  test(`${label}: route and method policy never confuses HEAD with health`, async () => {
    for (const row of fixture.methods) {
      reset();
      const req = request({ method: row.method, headers: row.upgrade ? { Connection: "keep-alive, Upgrade" } : {} });
      const result = await handle(req, env());
      assert.equal(result.status, row.allowed ? 200 : 405);
      assert.equal(state.sends.length, row.allowed ? 1 : 0);
      if (!row.allowed) noEgress(req);
      else await result.text();
    }
    for (const [path, method, status] of [["/other", "POST", 404], ["/health", "POST", 405], ["/fetch?q=1", "POST", 404]]) {
      reset(); const req = request({ path, method });
      assert.equal((await handle(req, env())).status, status);
      noEgress(req);
    }
    reset();
    const result = await handle(request({ path: "/base/fetch" }), { ...env(), MAGPIE_RELAY_BASE_PATH: "/base" });
    assert.equal(result.status, 200);
    await result.text();
  });

  test(`${label}: public-only resolution, pinned dial and TLS gate precede body`, async () => {
    for (const addresses of [[], ["localhost"], ["127.0.0.1"], ["10.1.2.3"], ["100.64.0.1"], ["169.254.169.254"], ["172.16.0.1"], ["192.168.1.1"], ["192.0.2.1"], ["198.18.0.1"], ["198.51.100.1"], ["203.0.113.1"], ["224.0.0.1"], ["240.0.0.1"], ["::1"], ["fc00::1"], ["fe80::1"], ["::ffff:8.8.8.8"], ["64:ff9b::808:808"], ["2001:db8::1"], ["2002:0808:0808::1"], ["3fff::1"], ["8.8.8.8", "10.0.0.1"]]) {
      reset(); state.addresses = addresses;
      const req = request();
      const result = await handle(req, env());
      assert.equal(result.status, 502);
      assert.equal(req.bodyReads, 0);
      assert.equal(state.opens.length, 0);
      assert.equal(state.sends.length, 0);
    }
    reset(); state.tlsFailure = true;
    const req = request();
    assert.equal((await handle(req, env())).status, 502);
    assert.equal(req.bodyReads, 0); assert.equal(state.sends.length, 0);
    reset(); state.supported = false;
    const unsupported = request();
    const result = await handle(unsupported, env());
    assert.equal(result.status, 502);
    assert.equal(result.headers.get("x-relay-error"), "safety-unavailable");
    noEgress(unsupported);
    reset(); state.addresses = ["8.8.8.8", "2606:4700::1111"];
    const ok = await handle(request(), env());
    assert.equal(ok.status, 200);
    assert.deepEqual(state.opens[0].addresses, ["8.8.8.8", "2606:4700::1111"]);
    assert.equal(state.opens[0].hostname, "api.example");
    assert.equal(state.opens[0].port, 443);
    await ok.text();
  });

  test(`${label}: even approved local names and literals cannot egress`, async () => {
    for (const host of ["localhost", "a.localhost", "a.local", "metadata.google.internal", "metadata.google", "127.0.0.1", "[::ffff:808:808]", "[2001:db8::1]"]) {
      reset(); const origin = `https://${host}`;
      const req = request({ headers: { "x-relay-target": origin } });
      assert.equal((await handle(req, { ...env(), MAGPIE_RELAY_ALLOWED_ORIGINS: JSON.stringify([origin]) })).status, 403);
      noEgress(req);
    }
  });

  test(`${label}: strips both directions and preserves origin credentials, status and redirects`, async () => {
    reset();
    const unsafe = {
      Connection: "X-Nominated, Keep-Alive", "X-Nominated": "remove", "Keep-Alive": "timeout=5",
      "Proxy-Connection": "close", "Proxy-Authenticate": "remove", TE: "trailers", Trailer: "x-end",
      "Transfer-Encoding": "chunked", "Content-Length": "999", Host: "other.example",
      Forwarded: "for=fixture", "X-Forwarded-For": "fixture", "X-Real-IP": "fixture",
      "CF-Connecting-IP": "fixture", "True-Client-IP": "fixture", "X-Relay-Error": "spoof",
      "X-Relay-Connector": "spoof",
    };
    state.reply = () => new Response("redirect", { status: 302, headers: { ...unsafe, "Proxy-Authorization": "remove", Location: "https://other.example/", "Content-Type": "text/plain", "X-End-To-End": "kept" } });
    const req = request({ headers: { ...unsafe, Authorization: `Bearer ${credential}`, "Content-Type": "application/json", "X-End-To-End": "kept" } });
    const result = await handle(req, env());
    assert.equal(result.status, 302);
    assert.equal(await result.text(), "redirect");
    assert.equal(state.sends.length, 1);
    const sent = state.sends[0];
    assert.equal(sent.redirect, "manual");
    assert.ok(sent.headers.get("authorization") === `Bearer ${credential}`);
    assert.equal(sent.headers.get("content-type"), "application/json");
    assert.equal(sent.headers.get("x-end-to-end"), "kept");
    for (const name of [...Object.keys(unsafe), "x-relay-auth", "x-relay-target", "x-relay-path", "proxy-authorization"]) {
      assert.equal(sent.headers.has(name), false, name);
      assert.equal(result.headers.has(name), false, name);
    }
    assert.equal(result.headers.get("location"), "https://other.example/");
    assert.equal(result.headers.get("x-end-to-end"), "kept");
  });

  test(`${label}: bodyless requests and responses close without consumption`, async () => {
    for (const method of ["GET", "HEAD"]) {
      reset(); const req = request({ method });
      const result = await handle(req, env());
      assert.equal(req.bodyReads, 0);
      assert.equal(state.sends[0].body, null);
      if (method === "HEAD") assert.equal(result.body, null);
      await result.text();
    }
    for (const status of [204, 205, 304]) {
      reset(); state.reply = () => new Response(null, { status });
      const result = await handle(request(), env());
      assert.equal(result.status, status); assert.equal(result.body, null);
      assert.equal(state.closes, 1);
    }
  });

  test(`${label}: streams phased upload and slow download with cancellation`, async () => {
    reset();
    let uploadController, downloadController, uploadCancelled = false, downloadCancelled = false;
    const upload = new ReadableStream({ start(c) { uploadController = c; }, cancel() { uploadCancelled = true; } }, { highWaterMark: 0 });
    const download = new ReadableStream({ start(c) { downloadController = c; }, cancel() { downloadCancelled = true; } }, { highWaterMark: 0 });
    let firstUpload;
    state.reply = async (sent) => {
      const reader = sent.body.getReader();
      firstUpload = await reader.read();
      reader.releaseLock();
      return new Response(download);
    };
    const pending = handle(request({ body: upload }), env());
    uploadController.enqueue(new Uint8Array([1]));
    const result = await pending;
    assert.deepEqual([...firstUpload.value], [1]);
    assert.equal(firstUpload.done, false);
    const reader = result.body.getReader();
    downloadController.enqueue(new Uint8Array([2]));
    assert.deepEqual([...(await reader.read()).value], [2]);
    assert.equal(downloadCancelled, false);
    await reader.cancel("do not reflect this");
    assert.equal(downloadCancelled, true); assert.equal(uploadCancelled, true);
    assert.equal(state.opens[0].signal.aborted, true); assert.equal(state.closes, 1);
  });

  test(`${label}: backpressure does not drain an origin while downstream is idle`, async () => {
    reset(); let pulls = 0;
    state.reply = () => new Response(new ReadableStream({ pull(c) { pulls++; c.enqueue(new Uint8Array([1])); } }, { highWaterMark: 0 }));
    const result = await handle(request(), env());
    assert.equal(pulls, 0);
    const reader = result.body.getReader();
    await reader.read();
    assert.equal(pulls, 1);
    await reader.cancel();
  });

  test(`${label}: disconnect and origin errors are sanitized and release resources`, async () => {
    reset(); const abort = new AbortController();
    state.reply = () => { throw new Error(credential); };
    const failure = await handle(request(), env());
    assert.equal(failure.status, 502);
    assert.equal(failure.headers.get("x-relay-error"), "upstream");
    assert.ok(!(await failure.text()).includes(credential));
    assert.equal(state.closes, 1);
    reset();
    state.reply = () => new Response(new ReadableStream({}, { highWaterMark: 0 }));
    const result = await handle(request({ signal: abort.signal }), env());
    abort.abort(credential);
    await assert.rejects(result.body.getReader().read(), (error) => error.message === "relay stream failed");
    assert.equal(state.closes, 1);
  });

  test(`${label}: Basic fetch keeps origin Authorization separate`, async () => {
    reset();
    const req = request({ headers: { Authorization: `Bearer ${credential}` } });
    req.headers.delete("x-relay-auth");
    req.headers.set("proxy-authorization", `Basic ${btoa(`fixture:${credential}`)}`);
    const result = await handle(req, { ...env(), MAGPIE_RELAY_TOKEN: undefined, MAGPIE_RELAY_USER: "fixture", MAGPIE_RELAY_PASSWORD: credential });
    assert.equal(result.status, 200);
    assert.ok(state.sends[0].headers.get("authorization") === `Bearer ${credential}`);
    assert.equal(state.sends[0].headers.has("proxy-authorization"), false);
    await result.text();
  });

  test(`${label}: upload backpressure and both EOFs preserve all bytes`, async () => {
    reset(); let produced = 0;
    const body = new ReadableStream({ pull(c) {
      if (produced === 3) c.close();
      else c.enqueue(new Uint8Array([++produced]));
    } }, { highWaterMark: 0 });
    state.reply = (sent) => new Response(sent.body);
    const result = await handle(request({ body }), env());
    assert.equal(produced, 0);
    const reader = result.body.getReader();
    for (const value of [1, 2, 3]) {
      assert.deepEqual([...(await reader.read()).value], [value]);
      assert.equal(produced, value);
    }
    assert.equal((await reader.read()).done, true);
    assert.equal(state.closes, 1);
  });

  test(`${label}: upload and download stream faults redact errors and terminate`, async () => {
    for (const upload of [false, true]) {
      reset();
      const broken = new ReadableStream({ pull(c) { c.error(new Error(credential)); } }, { highWaterMark: 0 });
      state.reply = (sent) => new Response(upload ? sent.body : broken);
      const result = await handle(request({ body: upload ? broken : null }), env());
      assert.equal(result.status, 200);
      await assert.rejects(result.body.getReader().read(), (error) => error.message === "relay stream failed");
      assert.equal(state.closes, 1);
    }
  });

  test(`${label}: malformed resolution and aborted setup never access upload`, async () => {
    for (const addresses of [null, "8.8.8.8", ["8.8.8.8", null], ["0177.0.0.1"], ["2001:20::1"]]) {
      reset(); state.addresses = addresses;
      const req = request();
      assert.equal((await handle(req, env())).status, 502);
      assert.equal(req.bodyReads, 0); assert.equal(state.opens.length, 0);
    }
    reset(); state.resolveFailure = true;
    const req = request();
    assert.equal((await handle(req, env())).status, 502);
    assert.equal(req.bodyReads, 0); assert.equal(state.opens.length, 0);
    reset(); const abort = new AbortController(); abort.abort();
    const aborted = request({ signal: abort.signal });
    assert.equal((await handle(aborted, env())).status, 502);
    noEgress(aborted);
  });

  test(`${label}: abort during resolution prevents a later dial`, async () => {
    reset();
    const abort = new AbortController();
    state.resolving = async () => { abort.abort(); };
    // A resolver may finish successfully concurrently with cancellation.
    const req = request({ signal: abort.signal });
    const result = await handle(req, env());
    assert.equal(result.status, 502);
    assert.equal(state.opens.length, 0);
    assert.equal(req.bodyReads, 0);
  });
}
