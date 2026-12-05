import test from "node:test";
import assert from "node:assert/strict";
import dns from "node:dns";
import net from "node:net";
import { createPinnedLookup, normalizeAddress, open, peerAllowed, resolve } from "../src/egress.js";

const HOST = "api.example";
const MESSAGE = "egress connection failed";

function lookup(fn, hostname, options) {
  return new Promise((resolveLookup) => {
    fn(hostname, options, (error, address, family) => resolveLookup({ error, address, family }));
  });
}

test("pinned lookup returns only the frozen set and honours options.all", async () => {
  const fn = createPinnedLookup(HOST, ["8.8.8.8", "2606:4700::1111"]);

  assert.deepEqual(await lookup(fn, HOST, { all: true }), {
    error: null,
    address: [{ address: "8.8.8.8", family: 4 }, { address: "2606:4700::1111", family: 6 }],
    family: undefined,
  });
  assert.deepEqual(await lookup(fn, HOST, { all: true, family: 6 }), {
    error: null,
    address: [{ address: "2606:4700::1111", family: 6 }],
    family: undefined,
  });
  assert.deepEqual(await lookup(fn, HOST, { all: false, family: 4 }), { error: null, address: "8.8.8.8", family: 4 });
  assert.deepEqual(await lookup(fn, HOST, 4), { error: null, address: "8.8.8.8", family: 4 });
});

test("pinned lookup refuses every hostname it was not pinned for", async () => {
  const fn = createPinnedLookup(HOST, ["8.8.8.8"]);
  for (const hostname of ["other.example", "api.example.evil", "evil.api.example", "localhost", ""]) {
    const result = await lookup(fn, hostname, { all: true });
    assert.equal(result.error?.code, "ENOTFOUND", hostname);
    assert.equal(result.address, undefined, hostname);
  }
  assert.equal((await lookup(fn, "API.EXAMPLE.", { all: true })).address[0].address, "8.8.8.8");
});

test("a second lookup never re-resolves a rebound name", async (t) => {
  const resolver = t.mock.method(dns.promises, "lookup", async () => [{ address: "10.0.0.1", family: 4 }]);
  const fn = createPinnedLookup(HOST, ["8.8.8.8"]);

  const first = await lookup(fn, HOST, { all: true });
  const second = await lookup(fn, HOST, { all: true });
  assert.deepEqual(first.address, [{ address: "8.8.8.8", family: 4 }]);
  assert.deepEqual(second.address, [{ address: "8.8.8.8", family: 4 }]);
  assert.equal(resolver.mock.callCount(), 0);
});

test("peer membership is not equality with the first pinned address", () => {
  assert.equal(normalizeAddress("::ffff:8.8.8.8"), "8.8.8.8");
  assert.equal(normalizeAddress("::ffff:7f00:1"), "127.0.0.1");
  assert.equal(peerAllowed("2606:4700::1111", ["8.8.8.8", "2606:4700::1111"]), true);
  assert.equal(peerAllowed("::ffff:127.0.0.1", ["8.8.8.8", "127.0.0.1"]), true);
  assert.equal(peerAllowed("1.1.1.1", ["8.8.8.8", "2606:4700::1111"]), false);
  assert.equal(peerAllowed(undefined, ["8.8.8.8", "2606:4700::1111"]), false);
});

test("pinned-but-private address refused", async (t) => {
  const dial = t.mock.method(net, "connect", () => {
    throw new Error("must not dial");
  });
  let answers = [];
  t.mock.method(dns.promises, "lookup", async () => answers);
  for (const address of ["127.0.0.1", "10.0.0.1", "169.254.169.254", "::1", "fe80::1", "fc00::1", "::ffff:127.0.0.1"]) {
    answers = [{ address, family: net.isIP(address) }];
    await assert.rejects(resolve(HOST), (error) => error.message === MESSAGE, address);
  }
  assert.equal(dial.mock.callCount(), 0);
});

test("resolve refuses empty, uncertain and mixed answers", async (t) => {
  let answers;
  t.mock.method(dns.promises, "lookup", async () => answers);
  for (const value of [undefined, [], [{ address: "8.8.8.8", family: 4 }, { address: "10.0.0.1", family: 4 }], [{ address: "8.8.8.8", family: 4 }, null]]) {
    answers = value;
    await assert.rejects(resolve(HOST), (error) => error.message === MESSAGE, String(value));
  }
});

test("resolve returns one frozen public address set", async (t) => {
  t.mock.method(dns.promises, "lookup", async (hostname, options) => {
    assert.equal(hostname, HOST);
    assert.deepEqual(options, { all: true, verbatim: true });
    return [{ address: "8.8.8.8", family: 4 }, { address: "2606:4700::1111", family: 6 }];
  });
  const addresses = await resolve(HOST);
  assert.deepEqual(addresses, ["8.8.8.8", "2606:4700::1111"]);
  assert.equal(Object.isFrozen(addresses), true);
});

test("refuses empty, malformed or non-IP pinned sets without dialing", async (t) => {
  const dial = t.mock.method(net, "connect", () => {
    throw new Error("must not dial");
  });
  for (const addresses of [undefined, [], ["localhost"], ["8.8.8.8", null], [""], ["0177.0.0.1"], ["8.8.8.8", 4]]) {
    await assert.rejects(open({ hostname: HOST, port: 443, addresses }), (error) => error.message === MESSAGE, String(addresses));
  }
  await assert.rejects(open({ hostname: HOST, port: 0, addresses: ["8.8.8.8"] }), (error) => error.message === MESSAGE);
  assert.equal(dial.mock.callCount(), 0);
});
