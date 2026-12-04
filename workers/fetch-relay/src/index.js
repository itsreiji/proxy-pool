import egress from "./egress.js";
import { allowedMethod, allowedOrigins, parseTarget, publicAddress, publicHost } from "./policy.js";

const encoder = new TextEncoder();

function failure(status, error, headers = {}) {
  return new Response(null, { status, headers: { ...headers, "x-relay-error": error } });
}

async function secretEquals(given, expected) {
  const digest = async (value) => new Uint8Array(await crypto.subtle.digest("SHA-256", encoder.encode(value)));
  const [a, b] = await Promise.all([digest(given), digest(expected)]);
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a[i] ^ b[i];
  return diff === 0;
}

async function authorize(request, env) {
  const string = (value) => typeof value === "string" ? value : "";
  const token = string(env.MAGPIE_RELAY_TOKEN);
  const user = string(env.MAGPIE_RELAY_USER);
  const password = string(env.MAGPIE_RELAY_PASSWORD);
  const basic = user !== "" || password !== "";
  if ((token === "" && !basic) || (token !== "" && basic) || (basic && (!user || !password))) return failure(403, "configuration");
  const givenToken = request.headers.get("x-relay-auth");
  const givenBasic = request.headers.get("proxy-authorization");
  const denied = () => failure(401, "authentication", { "x-relay-auth": "required" });
  if (givenToken !== null && givenBasic !== null) return denied();
  if (givenToken !== null) {
    if (token && givenToken.length <= 8192 && await secretEquals(givenToken, token)) return null;
    return denied();
  }
  if (givenBasic !== null && /^basic\s+/i.test(givenBasic)) {
    let decoded = "";
    try {
      if (givenBasic.length <= 8192) decoded = atob(givenBasic.replace(/^basic\s+/i, "").trim());
    } catch {}
    const colon = decoded.indexOf(":");
    const userOk = await secretEquals(colon < 0 ? "" : decoded.slice(0, colon), user);
    const passOk = await secretEquals(colon < 0 ? "" : decoded.slice(colon + 1), password);
    if (basic && colon > 0 && userOk && passOk) return null;
    return failure(407, "authentication", { "Proxy-Authenticate": 'Basic realm="proxy-pool"' });
  }
  return denied();
}

function cleanHeaders(input) {
  const removed = new Set([
    "connection", "proxy-connection", "keep-alive", "te", "trailer", "transfer-encoding", "upgrade",
    "proxy-authorization", "proxy-authenticate", "host", "content-length", "forwarded", "via",
    "x-real-ip", "true-client-ip", "cf-connecting-ip", "cf-connecting-ipv6", "cf-pseudo-ipv4",
    "cf-ray", "cf-ipcountry", "cf-visitor", "x-client-ip", "x-cluster-client-ip", "fastly-client-ip",
  ]);
  for (const token of (input.get("connection") ?? "").split(",")) removed.add(token.trim().toLowerCase());
  const output = new Headers();
  for (const [name, value] of input) {
    const lower = name.toLowerCase();
    if (!removed.has(lower) && !lower.startsWith("x-relay-") && !lower.startsWith("x-forwarded-") && !lower.startsWith("x-vercel-")) output.append(name, value);
  }
  return output;
}

function lifecycle(signal) {
  const controller = new AbortController();
  const cancellations = new Set();
  let stopped = false;
  const life = {
    signal: controller.signal,
    channel: null,
    cancellations,
    stop() {
      if (stopped) return;
      stopped = true;
      signal?.removeEventListener("abort", life.stop);
      controller.abort();
      for (const cancel of [...cancellations]) cancel();
      cancellations.clear();
      try { Promise.resolve(life.channel?.close()).catch(() => {}); } catch {}
    },
  };
  signal?.addEventListener("abort", life.stop, { once: true });
  if (signal?.aborted) life.stop();
  return life;
}

function stream(source, life, finish) {
  const reader = source.getReader();
  let controller;
  const cancel = () => {
    life.cancellations.delete(cancel);
    try { controller.error(new Error("relay stream failed")); } catch {}
    reader.cancel().catch(() => {});
  };
  life.cancellations.add(cancel);
  return new ReadableStream({
    start(value) { controller = value; },
    async pull() {
      try {
        const { done, value } = await reader.read();
        if (life.signal.aborted) return;
        if (done) {
          life.cancellations.delete(cancel);
          reader.releaseLock();
          controller.close();
          if (finish) life.stop();
        } else controller.enqueue(value);
      } catch {
        life.stop();
      }
    },
    cancel() { life.stop(); },
  }, { highWaterMark: 0 });
}

export async function handleFetch(request, env) {
  let life;
  try {
    const denied = await authorize(request, env);
    if (denied) return denied;
    const base = env.MAGPIE_RELAY_BASE_PATH ?? "";
    if (base !== "" && (typeof base !== "string" || !/^\/(?:[a-zA-Z0-9_-]+\/)*[a-zA-Z0-9_-]+$/.test(base))) return failure(403, "configuration");
    const route = new URL(request.url);
    if (route.search || route.hash) return failure(404, "route");
    if (route.pathname === `${base}/health`) {
      return request.method === "HEAD" ? new Response(null, { status: 204 }) : failure(405, "method");
    }
    if (route.pathname !== `${base}/fetch`) return failure(404, "route");
    if (!allowedMethod(request.method, request.headers)) return failure(405, "method");
    const target = parseTarget(request.headers.get("x-relay-target"), request.headers.get("x-relay-path"));
    if (!target) return failure(400, "destination");
    const approvals = allowedOrigins(env.MAGPIE_RELAY_ALLOWED_ORIGINS);
    if (!approvals || !approvals.includes(target.origin) || !publicHost(target.hostname)) return failure(403, "destination");
    if (egress.supported !== true) return failure(502, "safety-unavailable");

    life = lifecycle(request.signal);
    if (life.signal.aborted) return failure(502, "upstream");
    const addresses = await egress.resolve(target.hostname, life.signal);
    if (life.signal.aborted) return failure(502, "upstream");
    if (!Array.isArray(addresses) || addresses.length === 0 || !addresses.every(publicAddress)) {
      life.stop();
      return failure(502, "destination");
    }
    // Internal connector contract: no second lookup, TLS identity verified for
    // hostname before returning; send derives authority/framing and never redirects.
    life.channel = await egress.open({ hostname: target.hostname, port: target.port, addresses: Object.freeze([...addresses]), signal: life.signal });
    if (life.signal.aborted) {
      await life.channel.close();
      return failure(502, "upstream");
    }
    const source = ["GET", "HEAD"].includes(request.method) ? null : request.body;
    const body = source ? stream(source, life, false) : null;
    const upstream = await life.channel.send({
      url: target.url, method: request.method, headers: cleanHeaders(request.headers), body,
      redirect: "manual", signal: life.signal,
    });
    if (life.signal.aborted) {
      await upstream.body?.cancel();
      return failure(502, "upstream");
    }
    const headers = cleanHeaders(upstream.headers);
    if (request.method === "HEAD" || [204, 205, 304].includes(upstream.status) || upstream.body === null) {
      await upstream.body?.cancel();
      life.stop();
      return new Response(null, { status: upstream.status, headers });
    }
    return new Response(stream(upstream.body, life, true), { status: upstream.status, headers });
  } catch {
    life?.stop();
    return failure(502, "upstream");
  }
}
