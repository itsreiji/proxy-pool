import test from "node:test";
import assert from "node:assert/strict";
import net from "node:net";
import { once } from "node:events";

import {
  installRuntime,
  makeEnv,
  makeRequest,
  messageQueue,
  waitUntil,
} from "./harness.mjs";
import worker, { isPublicTarget } from "../src/index.js";

installRuntime();

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function text(data) {
  return typeof data === "string" ? data : decoder.decode(data);
}

async function startEcho() {
  const sockets = new Set();
  const server = net.createServer((socket) => {
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
    socket.pipe(socket);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    port: server.address().port,
    sockets,
    async close() {
      for (const socket of sockets) socket.destroy();
      server.close();
      await once(server, "close");
    },
  };
}

function upgrade(env, headers = {}) {
  return worker.fetch(
    makeRequest({ headers: { Upgrade: "websocket", ...headers } }),
    env,
  );
}

async function openTunnel(env, headers = {}) {
  const response = await upgrade(env, headers);
  assert.equal(response.status, 101);
  assert.ok(response.webSocket);
  // The real client consumes binary frames directly.
  response.webSocket.binaryType = "arraybuffer";
  return { client: response.webSocket, queue: messageQueue(response.webSocket) };
}

function sendHandshake(client, message) {
  client.send(encoder.encode(JSON.stringify(message)));
}

async function openToEcho(echo) {
  const { client, queue } = await openTunnel(makeEnv({ token: "test-token" }), {
    "x-relay-auth": "test-token",
  });
  sendHandshake(client, { version: 1, host: "echo.test", port: echo.port, nonce: "abcd" });
  assert.deepEqual(JSON.parse(text(await queue.next())), { ok: true });
  return { client, queue };
}

test("no credentials configured refuses the upgrade", async () => {
  const response = await upgrade(makeEnv({}));
  assert.equal(response.status, 403);
  assert.equal(response.webSocket, null);
});

test("missing auth header is rejected", async () => {
  const response = await upgrade(makeEnv({ token: "test-token" }));
  assert.equal(response.status, 401);
  assert.equal(response.headers.get("x-relay-auth"), "required");
  assert.equal(response.webSocket, null);
});

test("token auth: wrong token 401, correct token upgrades", async () => {
  const env = makeEnv({ token: "test-token" });

  const denied = await upgrade(env, { "x-relay-auth": "wrong-token" });
  assert.equal(denied.status, 401);
  assert.equal(denied.webSocket, null);

  const { client } = await openTunnel(env, { "x-relay-auth": "test-token" });
  client.close();
});

test("basic auth: wrong password 407, correct password upgrades", async () => {
  const env = makeEnv({ user: "relay", password: "secret" });

  const denied = await upgrade(env, {
    "Proxy-Authorization": `Basic ${btoa("relay:wrong")}`,
  });
  assert.equal(denied.status, 407);
  assert.equal(denied.headers.get("Proxy-Authenticate"), 'Basic realm="proxy-pool"');
  assert.equal(denied.webSocket, null);

  const { client } = await openTunnel(env, {
    "Proxy-Authorization": `Basic ${btoa("relay:secret")}`,
  });
  client.close();
});

function health(env, headers = {}, method = "HEAD") {
  return worker.fetch(makeRequest({ method, path: "/health", headers }), env);
}

test("HEAD /health: token auth is 204 with an empty body", async () => {
  const response = await health(makeEnv({ token: "test-token" }), {
    "x-relay-auth": "test-token",
  });
  assert.equal(response.status, 204);
  assert.equal(response.body, null);
});

test("HEAD /health: basic auth is 204", async () => {
  const response = await health(makeEnv({ user: "relay", password: "secret" }), {
    "Proxy-Authorization": `Basic ${btoa("relay:secret")}`,
  });
  assert.equal(response.status, 204);
});

test("HEAD /health: wrong token is 401", async () => {
  const response = await health(makeEnv({ token: "test-token" }), {
    "x-relay-auth": "wrong-token",
  });
  assert.equal(response.status, 401);
  assert.equal(response.headers.get("x-relay-auth"), "required");
});

test("HEAD /health: wrong basic password is 407", async () => {
  const response = await health(makeEnv({ user: "relay", password: "secret" }), {
    "Proxy-Authorization": `Basic ${btoa("relay:wrong")}`,
  });
  assert.equal(response.status, 407);
  assert.equal(response.headers.get("Proxy-Authenticate"), 'Basic realm="proxy-pool"');
});

test("HEAD /health: no configured credential is 403", async () => {
  const response = await health(makeEnv({}));
  assert.equal(response.status, 403);
});

test("POST /health is 405", async () => {
  const response = await health(
    makeEnv({ token: "test-token" }),
    { "x-relay-auth": "test-token" },
    "POST",
  );
  assert.equal(response.status, 405);
});

test("HEAD /tunnel keeps its method check", async () => {
  const response = await worker.fetch(
    makeRequest({
      method: "HEAD",
      headers: { Upgrade: "websocket", "x-relay-auth": "test-token" },
    }),
    makeEnv({ token: "test-token" }),
  );
  assert.equal(response.status, 405);
});

test("handshake version mismatch is reported and connects nothing", async () => {
  const echo = await startEcho();
  try {
    const { client, queue } = await openTunnel(makeEnv({ token: "test-token" }), {
      "x-relay-auth": "test-token",
    });
    sendHandshake(client, { version: 2, host: "echo.test", port: echo.port, nonce: "abcd" });
    const reply = JSON.parse(text(await queue.next()));
    assert.equal(reply.ok, false);
    assert.equal(reply.error, "version");
    assert.match(reply.detail, /client 2, worker 1/);
    assert.equal(echo.sockets.size, 0);
  } finally {
    await echo.close();
  }
});

test("oversized handshake is rejected", async () => {
  const echo = await startEcho();
  try {
    const { client, queue } = await openTunnel(makeEnv({ token: "test-token" }), {
      "x-relay-auth": "test-token",
    });
    const oversized = encoder.encode(
      JSON.stringify({
        version: 1,
        host: "echo.test",
        port: echo.port,
        nonce: "x".repeat(4096),
      }),
    );
    assert.ok(oversized.byteLength > 4096);
    client.send(oversized);
    const reply = JSON.parse(text(await queue.next()));
    assert.equal(reply.ok, false);
    assert.equal(reply.error, "handshake");
    assert.equal(echo.sockets.size, 0);
  } finally {
    await echo.close();
  }
});

test("private and metadata targets are rejected without connecting", async () => {
  const echo = await startEcho();
  try {
    const hosts = [
      "127.0.0.1",
      "localhost",
      "10.0.0.1",
      "169.254.169.254",
      "[::1]",
      "[fc00::1]",
      "metadata.google.internal",
    ];
    for (const host of hosts) {
      const { client, queue } = await openTunnel(makeEnv({ token: "test-token" }), {
        "x-relay-auth": "test-token",
      });
      sendHandshake(client, { version: 1, host, port: echo.port, nonce: "abcd" });
      const reply = JSON.parse(text(await queue.next()));
      assert.equal(reply.ok, false, host);
      assert.equal(reply.error, "target", host);
    }
    assert.equal(echo.sockets.size, 0);
  } finally {
    await echo.close();
  }
});

test("isPublicTarget rejects local, private, link-local, CGNAT, ULA and mapped addresses", () => {
  const allowed = ["example.com", "1.1.1.1", "8.8.8.8", "172.32.0.1", "[2606:4700::1111]"];
  const rejected = [
    "localhost",
    "relay.localhost",
    "metadata.google.internal",
    "127.0.0.1",
    "0.0.0.0",
    "10.1.2.3",
    "172.16.0.1",
    "172.31.255.255",
    "192.168.1.1",
    "169.254.169.254",
    "100.64.0.1",
    "224.0.0.1",
    "255.255.255.255",
    "[::]",
    "[::1]",
    "[fc00::1]",
    "[fd12::1]",
    "[fe80::1]",
    "[::ffff:127.0.0.1]",
    "[::ffff:10.0.0.1]",
  ];
  for (const host of allowed) assert.equal(isPublicTarget(host), true, host);
  for (const host of rejected) assert.equal(isPublicTarget(host), false, host);
});

test("non-canonical numeric IPv4 forms are rejected", () => {
  for (const host of ["127.1", "0177.0.0.1", "0x7f.0.0.1", "2130706433"]) {
    assert.equal(isPublicTarget(host), false, host);
  }
  assert.equal(isPublicTarget("example.com"), true);
  assert.equal(isPublicTarget("8.8.8.8"), true);
});

test("NAT64 and IPv4-translated targets unwrap to the IPv4 checks", () => {
  for (const host of ["[64:ff9b::127.0.0.1]", "[::ffff:0:127.0.0.1]"]) {
    assert.equal(isPublicTarget(host), false, host);
  }
  for (const host of ["[64:ff9b::8.8.8.8]", "[::ffff:0:8.8.8.8]"]) {
    assert.equal(isPublicTarget(host), true, host);
  }
});

test("happy path echoes bytes through the tunnel", async () => {
  const echo = await startEcho();
  try {
    const { client, queue } = await openToEcho(echo);
    client.send(encoder.encode("ping"));
    const reply = await queue.next();
    assert.ok(reply instanceof ArrayBuffer);
    assert.deepEqual(Buffer.from(reply), Buffer.from("ping"));
    client.close();
    await waitUntil(() => echo.sockets.size === 0, 5000, "echo socket closed");
  } finally {
    await echo.close();
  }
});

test("1 MiB streams through in order without buffering", async () => {
  const echo = await startEcho();
  try {
    const { client, queue } = await openToEcho(echo);
    const chunk = new Uint8Array(64 * 1024);
    for (let i = 0; i < chunk.length; i++) chunk[i] = i % 251;

    client.send(chunk);
    const first = await queue.next();
    assert.ok(first instanceof ArrayBuffer);
    assert.ok(first.byteLength > 0);
    const parts = [Buffer.from(first)];
    let received = first.byteLength;

    for (let i = 1; i < 16; i++) client.send(chunk);
    while (received < 16 * chunk.byteLength) {
      const message = await queue.next();
      assert.ok(message instanceof ArrayBuffer);
      parts.push(Buffer.from(message));
      received += message.byteLength;
    }

    const all = Buffer.concat(parts);
    assert.equal(all.length, 16 * chunk.byteLength);
    const expected = Buffer.from(chunk);
    for (let i = 0; i < 16; i++) {
      assert.deepEqual(all.subarray(i * chunk.length, (i + 1) * chunk.length), expected);
    }
    client.close();
  } finally {
    await echo.close();
  }
});
