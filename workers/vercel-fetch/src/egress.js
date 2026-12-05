// Vercel (Node.js runtime) fetch egress connector.
//
// This module is not wired into the shipped adapter: `workers/fetch-relay/src/
// egress.js` remains the `supported: false` stub, so production fetch still
// refuses with `safety-unavailable`. The connector is exercised by tests only
// until a deployed Vercel canary proves that `socket.remoteAddress` equals the
// pinned address set and that non-pinned lookups are refused.
//
// The connection is single-use and bound to one validated address set:
// - `resolve` asks the platform resolver once and rejects any non-public or
//   mixed answer (the shared policy classifier is the single source of truth).
// - `open` dials only through a pinned `lookup` that never resolves again,
//   wraps the socket with TLS for the approved hostname, and checks the peer
//   address by set membership on `secureConnect`.
// - `send` performs exactly one HTTP exchange, never follows a redirect and
//   never retries.

import dns from "node:dns";
import http from "node:http";
import net from "node:net";
import tls from "node:tls";
import { publicAddress } from "../../fetch-relay/src/policy.js";

const MESSAGE = "egress connection failed";
const HOP_BY_HOP = new Set([
  "connection", "content-length", "host", "keep-alive", "proxy-connection",
  "te", "trailer", "transfer-encoding", "upgrade",
]);

function failure(cause) {
  const error = new Error(MESSAGE);
  if (cause && typeof cause.code === "string") error.code = cause.code;
  return error;
}

function hostnameKey(value) {
  return typeof value === "string" ? value.toLowerCase().replace(/\.$/, "") : "";
}

function pinnedError() {
  const error = new Error("pinned lookup refused");
  error.code = "ENOTFOUND";
  return error;
}

// A lookup bound to one hostname and one frozen address set. It never consults
// dns.lookup: a second call (Happy Eyeballs, a runtime retry) is served from the
// same frozen set instead of re-resolving a possibly rebound name.
export function createPinnedLookup(hostname, addresses) {
  const host = hostnameKey(hostname);
  if (host === "") throw new TypeError("invalid pinned hostname");
  if (!Array.isArray(addresses) || addresses.length === 0) throw new TypeError("invalid pinned address set");
  const pinned = Object.freeze(addresses.map((address) => {
    const family = typeof address === "string" ? net.isIP(address) : 0;
    if (family === 0) throw new TypeError("invalid pinned address");
    return Object.freeze({ address, family });
  }));

  return Object.freeze(function lookup(requested, options, callback) {
    if (typeof options === "function") {
      callback = options;
      options = {};
    }
    if (hostnameKey(requested) !== host) {
      callback(pinnedError());
      return;
    }
    const family = typeof options === "number" ? options : options?.family ?? 0;
    const candidates = family === 0 ? pinned : pinned.filter((entry) => entry.family === family);
    if (candidates.length === 0) {
      callback(pinnedError());
      return;
    }
    if (options?.all) {
      callback(null, candidates.map(({ address, family }) => ({ address, family })));
      return;
    }
    callback(null, candidates[0].address, candidates[0].family);
  });
}

// Canonical form used for set membership. IPv4-mapped IPv6 (`::ffff:a.b.c.d`
// and its hex form) is normalized to the IPv4 address the peer really is.
export function normalizeAddress(address) {
  if (typeof address !== "string") return null;
  let value = address.trim().toLowerCase();
  if (value.startsWith("[") && value.endsWith("]")) value = value.slice(1, -1);
  const zone = value.indexOf("%");
  if (zone !== -1) value = value.slice(0, zone);
  if (net.isIP(value) === 4) return value;
  if (net.isIP(value) !== 6) return null;
  try {
    const canonical = new URL(`https://[${value}]/`).hostname.slice(1, -1);
    const mapped = /^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(canonical);
    if (!mapped) return canonical;
    const high = parseInt(mapped[1], 16);
    const low = parseInt(mapped[2], 16);
    return [high >> 8, high & 0xff, low >> 8, low & 0xff].join(".");
  } catch {
    return null;
  }
}

export function peerAllowed(remoteAddress, addresses) {
  const remote = normalizeAddress(remoteAddress);
  if (remote === null) return false;
  return addresses.some((address) => normalizeAddress(address) === remote);
}

// One resolution, one frozen public-only set. The handler validates this again
// before open, but a private or uncertain answer must never become a pin.
export async function resolve(hostname, signal) {
  if (signal?.aborted) throw failure();
  let answers;
  try {
    answers = await dns.promises.lookup(hostname, { all: true, verbatim: true });
  } catch (error) {
    throw failure(error);
  }
  if (signal?.aborted) throw failure();
  if (!Array.isArray(answers) || answers.length === 0) throw failure();
  const addresses = answers.map((entry) => entry?.address);
  if (!addresses.every((address) => typeof address === "string" && publicAddress(address))) throw failure();
  return Object.freeze(addresses);
}

function connected(socket, signal) {
  return new Promise((resolveConnected, reject) => {
    if (signal?.aborted) {
      reject(failure());
      return;
    }
    const cleanup = () => {
      socket.off("connect", onConnect);
      socket.off("error", onError);
      signal?.removeEventListener("abort", onAbort);
    };
    const onConnect = () => {
      cleanup();
      resolveConnected();
    };
    const onError = (error) => {
      cleanup();
      reject(error);
    };
    const onAbort = () => {
      cleanup();
      socket.destroy();
      reject(failure());
    };
    socket.once("connect", onConnect);
    socket.once("error", onError);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

function secured(socket, signal) {
  return new Promise((resolveSecured, reject) => {
    if (signal?.aborted) {
      reject(failure());
      return;
    }
    const cleanup = () => {
      socket.off("secureConnect", onSecure);
      socket.off("error", onError);
      signal?.removeEventListener("abort", onAbort);
    };
    const onSecure = () => {
      cleanup();
      resolveSecured();
    };
    const onError = (error) => {
      cleanup();
      reject(error);
    };
    const onAbort = () => {
      cleanup();
      socket.destroy();
      reject(failure());
    };
    socket.once("secureConnect", onSecure);
    socket.once("error", onError);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

// Pinned dial, explicit SNI, default hostname verification, then a peer check
// before the channel exists.
//
// `addresses` is trusted to be public-only, deliberately, and there is exactly
// one policy source for that: `handleFetch` rejects the request with
// `addresses.every(publicAddress)` before it calls `open`
// (workers/fetch-relay/src/index.js), and `resolve` above applies the same
// `publicAddress` check so a private answer never becomes a pin. `open` only
// refuses non-IP entries and peers outside the pinned set. Repeating the
// classification here would duplicate the policy and could diverge from it;
// loopback TLS fixtures cannot satisfy the public gate, so a second copy would
// also be untestable without a test-only bypass of the security check.
export async function open({ hostname, port, addresses, signal } = {}) {
  if (signal?.aborted) throw failure();
  let raw;
  let pinned;
  try {
    if (!Number.isInteger(port) || port < 1 || port > 65535) throw new TypeError("invalid port");
    pinned = Object.freeze([...addresses]);
    const lookup = createPinnedLookup(hostname, pinned);
    raw = net.connect({ host: hostname, port, lookup, autoSelectFamily: true });
    await connected(raw, signal);
  } catch (error) {
    raw?.destroy();
    throw failure(error);
  }

  let secure;
  try {
    // servername is explicit: tls.connect does not send SNI by default, and
    // with the socket option it is also the name checked against the cert.
    secure = tls.connect({ socket: raw, servername: hostname, rejectUnauthorized: true });
    await secured(secure, signal);
  } catch (error) {
    secure?.destroy();
    raw.destroy();
    throw failure(error);
  }

  if (!peerAllowed(secure.remoteAddress, pinned) || signal?.aborted) {
    secure.destroy();
    throw failure();
  }
  return channel(secure, hostname, port, signal);
}

function requestHeaders(headers, authority) {
  const output = {};
  if (headers && typeof headers[Symbol.iterator] === "function") {
    for (const [name, value] of headers) {
      const lower = name.toLowerCase();
      // Relay credentials and relay metadata never reach an origin, even if a
      // caller passes them: only the shared handler's cleaned fields remain.
      if (HOP_BY_HOP.has(lower) || lower.startsWith("x-relay-") || lower === "proxy-authorization" || lower === "proxy-authenticate") continue;
      output[name] = value;
    }
  }
  output.host = authority;
  output.connection = "close";
  return output;
}

function drain(req) {
  return new Promise((resolveDrain) => {
    const done = () => {
      req.off("drain", done);
      req.off("error", done);
      req.off("close", done);
      resolveDrain();
    };
    req.once("drain", done);
    req.once("error", done);
    req.once("close", done);
  });
}

function writeBody(req, body, signal) {
  if (body === null || body === undefined) {
    req.end();
    return;
  }
  const reader = body.getReader();
  let cancelled = false;
  const cancel = () => {
    cancelled = true;
    reader.cancel().catch(() => {});
  };
  signal?.addEventListener("abort", cancel, { once: true });
  (async () => {
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (cancelled) return;
        if (done) break;
        if (!req.write(value)) await drain(req);
      }
      req.end();
    } catch {
      req.destroy();
    } finally {
      signal?.removeEventListener("abort", cancel);
    }
  })();
}

function responseBody(res, close) {
  return new ReadableStream({
    start(controller) {
      res.on("data", (chunk) => {
        try {
          controller.enqueue(new Uint8Array(chunk));
        } catch {
          res.destroy();
          return;
        }
        if (controller.desiredSize <= 0) res.pause();
      });
      res.on("end", () => {
        try {
          controller.close();
        } catch {}
      });
      res.on("error", () => {
        try {
          controller.error(failure());
        } catch {}
      });
      res.on("aborted", () => {
        try {
          controller.error(failure());
        } catch {}
      });
    },
    pull() {
      res.resume();
    },
    cancel() {
      res.destroy();
      close();
    },
  }, { highWaterMark: 0 });
}

function exchange(socket, hostname, port, close, { url, method, headers, body, redirect, signal } = {}) {
  return new Promise((resolveExchange, reject) => {
    let target;
    try {
      target = new URL(url);
    } catch (error) {
      reject(error);
      return;
    }
    // One bound connection, one approved authority, no redirect handling.
    if (target.protocol !== "https:" || target.hostname !== hostname || Number(target.port || 443) !== port || redirect !== "manual") {
      reject(new Error("relay target mismatch"));
      return;
    }

    const agent = new http.Agent({ keepAlive: false, maxSockets: 1 });
    agent.createConnection = () => socket;
    let req;
    try {
      req = http.request({
        host: hostname,
        port,
        method,
        path: target.pathname + target.search,
        headers: requestHeaders(headers, target.host),
        agent,
        signal,
      });
    } catch (error) {
      reject(error);
      return;
    }

    let settled = false;
    req.once("error", (error) => {
      if (settled) return;
      settled = true;
      reject(error);
    });
    req.once("response", (res) => {
      if (settled) {
        res.destroy();
        return;
      }
      settled = true;
      const responseHeaders = new Headers();
      for (let index = 0; index < res.rawHeaders.length; index += 2) {
        try {
          responseHeaders.append(res.rawHeaders[index], res.rawHeaders[index + 1]);
        } catch {}
      }
      res.once("end", close);
      res.once("error", close);
      const status = res.statusCode ?? 0;
      if (method === "HEAD" || [204, 205, 304].includes(status)) {
        res.resume();
        resolveExchange({ status, headers: responseHeaders, body: null });
        return;
      }
      resolveExchange({ status, headers: responseHeaders, body: responseBody(res, close) });
    });
    writeBody(req, body, signal);
  });
}

function channel(socket, hostname, port, signal) {
  let closed = false;
  let sent = false;

  const close = () => {
    if (closed) return;
    closed = true;
    signal?.removeEventListener("abort", close);
    try {
      socket.destroy();
    } catch {}
  };

  socket.on("error", close);
  socket.once("close", () => {
    closed = true;
  });
  signal?.addEventListener("abort", close, { once: true });
  if (signal?.aborted) close();

  return Object.freeze({
    async send(options) {
      if (sent || closed) throw failure();
      sent = true;
      try {
        return await exchange(socket, hostname, port, close, options);
      } catch (error) {
        close();
        throw failure(error);
      }
    },
    close,
  });
}

// `supported` stays false: wiring this connector into the handler requires the
// deployed canary, and nothing here can flip it from configuration.
export default Object.freeze({ supported: false, resolve, open });
