import test from "node:test";
import assert from "node:assert/strict";
import dns from "node:dns";
import fs from "node:fs";
import net from "node:net";
import tls from "node:tls";
import { open } from "../src/egress.js";

const fixtures = new URL("./fixtures/tls/", import.meta.url);
const CA = fs.readFileSync(new URL("ca.pem", fixtures));
const CERT = fs.readFileSync(new URL("api.example.pem", fixtures));
const KEY = fs.readFileSync(new URL("api.example-key.pem", fixtures));
const OTHER_CERT = fs.readFileSync(new URL("other.example.pem", fixtures));
const OTHER_KEY = fs.readFileSync(new URL("other.example-key.pem", fixtures));

const HOST = "api.example";
const MESSAGE = "egress connection failed";

// The production connector uses the platform trust store. Tests add the
// synthetic CA at the TLS boundary and record the exact options it received.
function trust(t) {
  const original = tls.connect;
  const calls = [];
  const sockets = [];
  t.mock.method(tls, "connect", (options, ...rest) => {
    calls.push(options);
    const socket = original({ ...options, ca: CA }, ...rest);
    sockets.push(socket);
    return socket;
  });
  return { calls, sockets };
}

function reply(socket, text = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok") {
  socket.write(text);
}

async function serve(t, { cert = CERT, key = KEY, onRequest = (socket) => reply(socket) } = {}) {
  const state = { connections: 0, requests: [], bytes: 0, closed: 0, sockets: new Set() };
  const server = tls.createServer({ cert, key }, (socket) => {
    state.connections++;
    state.sockets.add(socket);
    let buffer = "";
    socket.on("error", () => {});
    socket.on("close", () => {
      state.closed++;
      state.sockets.delete(socket);
    });
    socket.on("data", (chunk) => {
      state.bytes += chunk.length;
      buffer += chunk.toString("latin1");
      // Count every request head, including a second pipelined request that a
      // single-use regression would send on the same connection.
      for (;;) {
        const end = buffer.indexOf("\r\n\r\n");
        if (end === -1) break;
        const head = buffer.slice(0, end);
        buffer = buffer.slice(end + 4);
        state.requests.push(head);
        onRequest(socket, head);
      }
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => {
    for (const socket of state.sockets) socket.destroy();
    return new Promise((resolve) => server.close(resolve));
  });
  return { port: server.address().port, state };
}

// Settles either way and returns the channel when a fail-open mutation lets
// open resolve, so the test can close it and fail on an assertion instead of
// leaking a live socket that would hang the runner.
async function settle(promise) {
  try {
    return { channel: await promise, error: null };
  } catch (error) {
    return { channel: null, error };
  }
}

async function waitFor(predicate, ms = 5000) {
  const start = Date.now();
  while (!predicate()) {
    if (Date.now() - start > ms) throw new Error("test deadline");
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

function request(port, overrides = {}) {
  return {
    url: `https://${HOST}:${port}/v1?q=1`,
    method: "GET",
    headers: new Headers({ "x-end-to-end": "kept" }),
    body: null,
    redirect: "manual",
    ...overrides,
  };
}

test("pins the lookup, sets SNI explicitly and closes after one exchange", async (t) => {
  const { calls: tlsOptions } = trust(t);
  const server = await serve(t);
  const resolver = t.mock.method(dns.promises, "lookup", () => {
    throw new Error("dns lookup must not run");
  });
  const original = net.connect;
  let lookups = 0;
  t.mock.method(net, "connect", (options, ...rest) => {
    const lookup = options.lookup;
    return original({ ...options, lookup: (...args) => {
      lookups++;
      return lookup(...args);
    } }, ...rest);
  });

  const channel = await open({ hostname: HOST, port: server.port, addresses: ["127.0.0.1"] });
  const response = await channel.send(request(server.port));
  assert.equal(response.status, 200);
  assert.equal(await new Response(response.body).text(), "ok");
  channel.close();

  assert.equal(lookups, 1);
  assert.equal(resolver.mock.callCount(), 0);
  assert.equal(server.state.requests.length, 1);
  assert.equal(tlsOptions.length, 1);
  assert.equal(tlsOptions[0].servername, HOST);
  assert.equal(tlsOptions[0].rejectUnauthorized, true);
  assert.ok(tlsOptions[0].socket instanceof net.Socket);
  await waitFor(() => server.state.closed === 1);
});

test("rejects a certificate issued for another host", async (t) => {
  const { sockets } = trust(t);
  const server = await serve(t, { cert: OTHER_CERT, key: OTHER_KEY });
  const { channel, error } = await settle(open({ hostname: HOST, port: server.port, addresses: ["127.0.0.1"] }));
  channel?.close();
  assert.equal(error?.message, MESSAGE);
  assert.equal(error?.code, "ERR_TLS_CERT_ALTNAME_INVALID");
  assert.equal(sockets[0].destroyed, true);
  assert.equal(server.state.bytes, 0);
  assert.equal(server.state.requests.length, 0);
});

test("destroys a connection whose peer is not the pinned address before any request bytes", async (t) => {
  const { sockets } = trust(t);
  const server = await serve(t);
  const original = net.connect;
  t.mock.method(net, "connect", (options, ...rest) => original({ ...options, host: "127.0.0.1" }, ...rest));

  const { channel, error } = await settle(open({ hostname: HOST, port: server.port, addresses: ["8.8.8.8"] }));
  channel?.close();
  assert.equal(error?.message, MESSAGE);
  assert.equal(sockets[0].destroyed, true);
  assert.equal(server.state.bytes, 0);
  assert.equal(server.state.requests.length, 0);
});

test("fails closed when the peer address is unavailable", async (t) => {
  const original = tls.connect;
  let secure;
  t.mock.method(tls, "connect", (options, ...rest) => {
    secure = original({ ...options, ca: CA }, ...rest);
    Object.defineProperty(secure, "remoteAddress", { configurable: true, get: () => undefined });
    return secure;
  });
  const server = await serve(t);

  const { channel, error } = await settle(open({ hostname: HOST, port: server.port, addresses: ["127.0.0.1"] }));
  channel?.close();
  assert.equal(error?.message, MESSAGE);
  assert.equal(secure.destroyed, true);
  assert.equal(server.state.bytes, 0);
  assert.equal(server.state.requests.length, 0);
});

test("matches IPv4-mapped peers and pinned addresses by set membership", async (t) => {
  trust(t);
  const server = await serve(t);
  const original = net.connect;
  let dial = "127.0.0.1";
  const channels = [];
  t.after(() => channels.forEach((channel) => channel.close()));
  t.mock.method(net, "connect", (options, ...rest) => original({ ...options, host: dial }, ...rest));
  // The peer is never the first pinned entry, so equality with addresses[0]
  // cannot pass: only real set membership (after mapped-IPv6 normalization) can.
  let closed = 0;
  for (const [pinned, target] of [
    [["8.8.8.8", "127.0.0.1"], "127.0.0.1"],
    [["8.8.8.8", "::ffff:127.0.0.1"], "127.0.0.1"],
    [["8.8.8.8", "127.0.0.1"], "::ffff:127.0.0.1"],
  ]) {
    dial = target;
    const channel = await open({ hostname: HOST, port: server.port, addresses: pinned });
    channels.push(channel);
    const response = await channel.send(request(server.port));
    assert.equal(response.status, 200);
    await response.body.cancel();
    channel.close();
    closed++;
    await waitFor(() => server.state.closed === closed);
  }
});

test("passes an origin redirect through unchanged without a second request", async (t) => {
  trust(t);
  const server = await serve(t, {
    onRequest: (socket) => reply(socket, "HTTP/1.1 302 Found\r\nLocation: https://other.example/\r\nContent-Type: text/plain\r\nContent-Length: 3\r\n\r\nred"),
  });
  const channel = await open({ hostname: HOST, port: server.port, addresses: ["127.0.0.1"] });
  const response = await channel.send(request(server.port, {
    headers: new Headers({ "x-relay-auth": "synthetic", "proxy-authorization": "Basic synthetic", "x-end-to-end": "kept" }),
  }));

  assert.equal(response.status, 302);
  assert.equal(response.headers.get("location"), "https://other.example/");
  assert.equal(response.headers.get("content-type"), "text/plain");
  assert.equal(await new Response(response.body).text(), "red");
  assert.equal(server.state.requests.length, 1);
  assert.match(server.state.requests[0], /x-end-to-end: kept/i);
  assert.doesNotMatch(server.state.requests[0], /x-relay-auth|proxy-authorization/i);
  channel.close();
});

test("permits exactly one request per connection", async (t) => {
  trust(t);
  let release;
  const released = new Promise((resolve) => { release = resolve; });
  const server = await serve(t, {
    onRequest: (socket) => {
      if (socket.responded) return;
      socket.responded = true;
      socket.write("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\none-\r\n");
      released.then(() => socket.write("3\r\ntwo\r\n0\r\n\r\n"));
    },
  });
  const channel = await open({ hostname: HOST, port: server.port, addresses: ["127.0.0.1"] });
  t.after(() => channel.close());
  const response = await channel.send(request(server.port));
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  const first = await reader.read();
  assert.equal(decoder.decode(first.value), "one-");

  // The first exchange is still open, so a rejection here can only come from
  // the single-use guard, not from a dead socket.
  let timer;
  await assert.rejects(
    Promise.race([
      channel.send(request(server.port)),
      new Promise((_, reject) => { timer = setTimeout(() => reject(new Error("second send neither resolved nor rejected")), 1000); }),
    ]),
    (error) => error.message === MESSAGE,
  ).finally(() => clearTimeout(timer));

  release();
  let rest = "";
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    rest += decoder.decode(value);
  }
  assert.equal(rest, "two");
  assert.equal(server.state.requests.length, 1);
  assert.match(server.state.requests[0], /connection: close/i);
});

test("abort stops setup before dialing and closes an exchange in flight", async (t) => {
  trust(t);
  const server = await serve(t, { onRequest: () => {} });
  const original = net.connect;
  let dials = 0;
  t.mock.method(net, "connect", (...args) => {
    dials++;
    return original(...args);
  });

  const preAborted = new AbortController();
  preAborted.abort();
  await assert.rejects(open({ hostname: HOST, port: server.port, addresses: ["127.0.0.1"], signal: preAborted.signal }), (error) => error.message === MESSAGE);
  assert.equal(dials, 0);

  const controller = new AbortController();
  const channel = await open({ hostname: HOST, port: server.port, addresses: ["127.0.0.1"], signal: controller.signal });
  const pending = channel.send(request(server.port, { signal: controller.signal }));
  await waitFor(() => server.state.requests.length === 1);
  controller.abort();
  await assert.rejects(pending, (error) => error.message === MESSAGE);
  await waitFor(() => server.state.closed === 1);
});

test("cancelling the response body closes the connection", async (t) => {
  trust(t);
  const server = await serve(t, {
    onRequest: (socket) => reply(socket, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n"),
  });
  const channel = await open({ hostname: HOST, port: server.port, addresses: ["127.0.0.1"] });
  const response = await channel.send(request(server.port));
  const reader = response.body.getReader();
  const first = await reader.read();
  assert.equal(new TextDecoder().decode(first.value), "hello");
  await reader.cancel();
  await waitFor(() => server.state.closed === 1);
});
