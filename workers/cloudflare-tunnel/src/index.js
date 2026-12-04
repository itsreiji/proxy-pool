import { connect } from "cloudflare:sockets";

const PROTOCOL_VERSION = 1;
const HANDSHAKE_TIMEOUT_MS = 5000;
const MAX_HANDSHAKE_BYTES = 4096;

const encoder = new TextEncoder();
const decoder = new TextDecoder();

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/health") {
      if (request.method !== "HEAD") {
        return new Response("method not allowed", { status: 405 });
      }
      const denied = await authorize(request, env);
      if (denied) return denied;
      return new Response(null, { status: 204 });
    }
    if (url.pathname !== "/tunnel") {
      return new Response("not found", { status: 404 });
    }
    if (request.method !== "GET") {
      return new Response("method not allowed", { status: 405 });
    }
    if ((request.headers.get("Upgrade") ?? "").toLowerCase() !== "websocket") {
      return new Response("expected a websocket upgrade", {
        status: 426,
        headers: { Upgrade: "websocket" },
      });
    }

    const denied = await authorize(request, env);
    if (denied) return denied;

    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);
    server.accept();
    handleSession(server).catch(() => closeQuietly(server));
    return new Response(null, { status: 101, webSocket: client });
  },
};

async function authorize(request, env) {
  const token = typeof env.MAGPIE_RELAY_TOKEN === "string" ? env.MAGPIE_RELAY_TOKEN : "";
  const user = typeof env.MAGPIE_RELAY_USER === "string" ? env.MAGPIE_RELAY_USER : "";
  const password = typeof env.MAGPIE_RELAY_PASSWORD === "string" ? env.MAGPIE_RELAY_PASSWORD : "";
  const basicConfigured = user !== "" || password !== "";

  if (token === "" && !basicConfigured) {
    return new Response("relay credentials are not configured", { status: 403 });
  }

  const tokenHeader = request.headers.get("x-relay-auth");
  if (tokenHeader !== null) {
    if (token !== "" && (await secretEquals(tokenHeader, token))) return null;
    return new Response("unauthorized", {
      status: 401,
      headers: { "x-relay-auth": "required" },
    });
  }

  const proxyAuth = request.headers.get("Proxy-Authorization");
  if (proxyAuth !== null && /^basic\s+/i.test(proxyAuth)) {
    let decoded = "";
    try {
      decoded = atob(proxyAuth.replace(/^basic\s+/i, "").trim());
    } catch {
      decoded = "";
    }
    const colon = decoded.indexOf(":");
    const givenUser = colon === -1 ? decoded : decoded.slice(0, colon);
    const givenPassword = colon === -1 ? "" : decoded.slice(colon + 1);
    const userOk = await secretEquals(givenUser, user);
    const passwordOk = await secretEquals(givenPassword, password);
    if (basicConfigured && userOk && passwordOk) return null;
    return new Response("proxy authentication required", {
      status: 407,
      headers: { "Proxy-Authenticate": 'Basic realm="proxy-pool"' },
    });
  }

  return new Response("unauthorized", {
    status: 401,
    headers: { "x-relay-auth": "required" },
  });
}

async function digest(value) {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", encoder.encode(value)));
}

// Compares fixed-length digests over the full digest, so neither the content
// nor the length of the secret leaks through timing.
async function secretEquals(given, expected) {
  const [a, b] = await Promise.all([digest(given), digest(expected)]);
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a[i] ^ b[i];
  }
  return diff === 0;
}

async function handleSession(server) {
  const result = await readHandshake(server);
  if (!result.target) {
    if (result.error) {
      sendControl(server, result.detail
        ? { ok: false, error: result.error, detail: result.detail }
        : { ok: false, error: result.error });
    }
    closeQuietly(server);
    return;
  }

  const { host, port } = result.target;
  if (!isPublicTarget(host)) {
    sendControl(server, { ok: false, error: "target" });
    closeQuietly(server);
    return;
  }

  await openTarget(server, host, port);
}

function readHandshake(server) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (result) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      server.removeEventListener("message", onMessage);
      server.removeEventListener("close", onClose);
      server.removeEventListener("error", onClose);
      resolve(result);
    };
    const timer = setTimeout(() => finish({ error: "handshake" }), HANDSHAKE_TIMEOUT_MS);
    const onClose = () => finish({});
    const onMessage = (event) => finish(parseHandshake(event.data));
    server.addEventListener("message", onMessage);
    server.addEventListener("close", onClose);
    server.addEventListener("error", onClose);
  });
}

function parseHandshake(data) {
  const bytes = toBytes(data);
  if (!bytes || bytes.byteLength > MAX_HANDSHAKE_BYTES) return { error: "handshake" };

  let message;
  try {
    message = JSON.parse(decoder.decode(bytes));
  } catch {
    return { error: "handshake" };
  }
  if (!message || typeof message !== "object" || Array.isArray(message)) {
    return { error: "handshake" };
  }

  if (message.version !== PROTOCOL_VERSION) {
    const client = Number.isInteger(message.version) ? message.version : "unknown";
    return { error: "version", detail: `client ${client}, worker ${PROTOCOL_VERSION}` };
  }

  const { host, port } = message;
  if (typeof host !== "string" || host === "" || /[\s/]/.test(host)) {
    return { error: "handshake" };
  }
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    return { error: "handshake" };
  }

  return { target: { host, port } };
}

function toBytes(data) {
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) {
    return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  }
  return null;
}

export function isPublicTarget(host) {
  if (typeof host !== "string" || host === "") return false;
  const name = host.toLowerCase().replace(/\.$/, "");
  if (name === "localhost" || name.endsWith(".localhost")) return false;
  if (name.endsWith(".internal")) return false;

  const v4 = parseIpv4(name);
  if (v4) return isPublicIpv4(v4);
  const v6 = parseIpv6(name);
  if (v6) return isPublicIpv6(v6);
  if (looksNumeric(name)) return false;
  return true;
}

// inet_aton-style hosts ("127.1", "0177.0.0.1", "0x7f.0.0.1", "2130706433") are
// not plain dotted-decimal IPv4, but a resolver may still read them as one.
function looksNumeric(name) {
  const labels = name.split(".");
  if (labels.length > 4) return false;
  return labels.every((label) => /^(0x[0-9a-f]+|[0-9]+)$/.test(label));
}

function parseIpv4(text) {
  const parts = text.split(".");
  if (parts.length !== 4) return null;
  const bytes = [];
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part)) return null;
    const value = Number(part);
    if (value > 255) return null;
    bytes.push(value);
  }
  return bytes;
}

function parseIpv6(text) {
  let value = text;
  if (value.startsWith("[") && value.endsWith("]")) value = value.slice(1, -1);
  if (!value.includes(":")) return null;
  const zone = value.indexOf("%");
  if (zone !== -1) value = value.slice(0, zone);

  const halves = value.split("::");
  if (halves.length > 2) return null;
  const hasGap = halves.length === 2;
  const head = halves[0] === "" ? [] : halves[0].split(":");
  const tail = !hasGap || halves[1] === "" ? [] : halves[1].split(":");
  const headBytes = groupsToBytes(head);
  const tailBytes = groupsToBytes(tail);
  if (!headBytes || !tailBytes) return null;

  const missing = 16 - headBytes.length - tailBytes.length;
  if (hasGap ? missing < 1 : missing !== 0) return null;
  return [...headBytes, ...new Array(missing).fill(0), ...tailBytes];
}

function groupsToBytes(groups) {
  const bytes = [];
  for (const group of groups) {
    if (group.includes(".")) {
      const v4 = parseIpv4(group);
      if (!v4) return null;
      bytes.push(...v4);
      continue;
    }
    if (!/^[0-9a-f]{1,4}$/i.test(group)) return null;
    const value = parseInt(group, 16);
    bytes.push(value >> 8, value & 0xff);
  }
  return bytes;
}

function isPublicIpv4(bytes) {
  const [a, b] = bytes;
  if (a === 0 || a === 10 || a === 127) return false;
  if (a === 169 && b === 254) return false;
  if (a === 172 && b >= 16 && b <= 31) return false;
  if (a === 192 && b === 168) return false;
  if (a === 100 && b >= 64 && b <= 127) return false;
  if (a >= 224) return false;
  return true;
}

function isPublicIpv6(bytes) {
  const zeroPrefix = (length) => bytes.slice(0, length).every((byte) => byte === 0);
  const matchesPrefix = (prefix) => prefix.every((byte, index) => bytes[index] === byte);
  if (zeroPrefix(16)) return false;
  if (zeroPrefix(15) && bytes[15] === 1) return false;
  // ::ffff:a.b.c.d
  if (zeroPrefix(10) && bytes[10] === 0xff && bytes[11] === 0xff) {
    return isPublicIpv4(bytes.slice(12));
  }
  // ::ffff:0:a.b.c.d (IPv4-translated)
  if (matchesPrefix([0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0])) {
    return isPublicIpv4(bytes.slice(12));
  }
  // 64:ff9b::a.b.c.d (NAT64)
  if (matchesPrefix([0, 0x64, 0xff, 0x9b]) && bytes.slice(4, 12).every((byte) => byte === 0)) {
    return isPublicIpv4(bytes.slice(12));
  }
  if (zeroPrefix(12)) return isPublicIpv4(bytes.slice(12));
  if ((bytes[0] & 0xfe) === 0xfc) return false;
  if (bytes[0] === 0xfe && (bytes[1] & 0xc0) === 0x80) return false;
  if (bytes[0] === 0xff) return false;
  return true;
}

function bareHost(host) {
  return host.startsWith("[") && host.endsWith("]") ? host.slice(1, -1) : host;
}

async function openTarget(server, host, port) {
  let socket;
  try {
    socket = connect({ hostname: bareHost(host), port });
    await socket.opened;
  } catch {
    sendControl(server, { ok: false, error: "connect" });
    closeQuietly(server);
    return;
  }

  const writer = socket.writable.getWriter();
  let closed = false;
  const shutdown = () => {
    if (closed) return;
    closed = true;
    closeQuietly(server);
    try {
      socket.close();
    } catch {}
    try {
      writer.close().catch(() => {});
    } catch {}
  };

  server.addEventListener("close", shutdown);
  server.addEventListener("error", shutdown);
  sendControl(server, { ok: true });

  (async () => {
    const reader = socket.readable.getReader();
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done || closed) break;
        server.send(value);
      }
    } catch {}
    shutdown();
  })();

  let pending = Promise.resolve();
  server.addEventListener("message", (event) => {
    if (closed || typeof event.data === "string") return;
    const bytes = toBytes(event.data);
    if (!bytes) return;
    pending = pending
      .then(async () => {
        await writer.ready;
        await writer.write(bytes);
      })
      .catch(shutdown);
  });
}

function sendControl(server, message) {
  try {
    server.send(JSON.stringify(message));
  } catch {}
}

function closeQuietly(ws) {
  try {
    ws.close();
  } catch {}
}
