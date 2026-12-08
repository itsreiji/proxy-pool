import net from "node:net";

function toPayload(data) {
  if (typeof data === "string") return data;
  if (data instanceof ArrayBuffer) return data.slice(0);
  if (ArrayBuffer.isView(data)) {
    return data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength);
  }
  throw new TypeError("unsupported websocket payload");
}

export class FakeWebSocket {
  constructor() {
    this.peer = null;
    this.listeners = new Map();
    this.closed = false;
    // The platform's default: binary frames arrive as Blob unless the
    // receiving side asks for ArrayBuffer.
    this.binaryType = "blob";
  }

  accept() {}

  addEventListener(type, listener) {
    let listeners = this.listeners.get(type);
    if (!listeners) {
      listeners = new Set();
      this.listeners.set(type, listeners);
    }
    listeners.add(listener);
  }

  removeEventListener(type, listener) {
    this.listeners.get(type)?.delete(listener);
  }

  dispatch(type, event) {
    for (const listener of [...(this.listeners.get(type) ?? [])]) listener(event);
  }

  send(data) {
    if (this.closed) throw new Error("websocket is closed");
    const payload = toPayload(data);
    const binary = typeof payload !== "string" && this.peer?.binaryType !== "arraybuffer";
    queueMicrotask(() =>
      this.peer?.dispatch("message", { data: binary ? new Blob([payload]) : payload }),
    );
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    if (this.peer) this.peer.closed = true;
    queueMicrotask(() => {
      this.dispatch("close", {});
      this.peer?.dispatch("close", {});
    });
  }
}

export class FakeWebSocketPair {
  constructor() {
    const client = new FakeWebSocket();
    const server = new FakeWebSocket();
    client.peer = server;
    server.peer = client;
    this[0] = client;
    this[1] = server;
  }
}

export class FakeResponse {
  constructor(body = null, init = {}) {
    this.body = body;
    this.status = init.status ?? 200;
    this.headers = new Headers(init.headers ?? {});
    this.webSocket = init.webSocket ?? null;
  }
}

export function installRuntime() {
  globalThis.WebSocketPair = FakeWebSocketPair;
  globalThis.Response = FakeResponse;
}

export function makeEnv({ token, user, password } = {}) {
  const env = {};
  if (token !== undefined) env.MAGPIE_RELAY_TOKEN = token;
  if (user !== undefined) env.MAGPIE_RELAY_USER = user;
  if (password !== undefined) env.MAGPIE_RELAY_PASSWORD = password;
  return env;
}

export function makeRequest({ headers = {}, method = "GET", path = "/tunnel" } = {}) {
  const values = new Map(
    Object.entries(headers).map(([name, value]) => [name.toLowerCase(), value]),
  );
  return {
    method,
    url: `https://relay.test${path}`,
    headers: { get: (name) => values.get(name.toLowerCase()) ?? null },
  };
}

// The Worker imports `connect` from "cloudflare:sockets"; test/sockets.mjs
// re-exports this shim and test/loader.mjs resolves that specifier to it.
export function connect({ hostname, port }) {
  const host = hostname === "echo.test" ? "127.0.0.1" : hostname;
  const socket = net.connect({ host, port });

  let resolveOpened;
  let rejectOpened;
  const opened = new Promise((resolve, reject) => {
    resolveOpened = resolve;
    rejectOpened = reject;
  });
  socket.once("connect", resolveOpened);
  socket.once("error", rejectOpened);

  const readable = new ReadableStream({
    start(controller) {
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        try {
          controller.close();
        } catch {}
      };
      socket.on("data", (chunk) => {
        if (done) return;
        try {
          controller.enqueue(new Uint8Array(chunk));
        } catch {}
      });
      socket.on("end", finish);
      socket.on("close", finish);
      socket.on("error", (error) => {
        if (done) return;
        done = true;
        try {
          controller.error(error);
        } catch {}
      });
    },
    cancel() {
      socket.destroy();
    },
  });

  const writable = new WritableStream({
    write(chunk) {
      return new Promise((resolve, reject) => {
        if (socket.destroyed) {
          reject(new Error("socket closed"));
          return;
        }
        socket.write(chunk, (error) => (error ? reject(error) : resolve()));
      });
    },
    close() {
      return new Promise((resolve) => socket.end(resolve));
    },
    abort() {
      socket.destroy();
    },
  });

  return {
    readable,
    writable,
    opened,
    close() {
      socket.destroy();
    },
  };
}

export function messageQueue(ws) {
  const messages = [];
  const waiters = [];
  let closed = false;

  ws.addEventListener("message", (event) => {
    messages.push(event.data);
    waiters.shift()?.resolve();
  });
  ws.addEventListener("close", () => {
    closed = true;
    for (const waiter of waiters.splice(0)) waiter.reject(new Error("websocket closed"));
  });

  return {
    messages,
    async next(timeoutMs = 5000) {
      if (messages.length === 0) {
        if (closed) throw new Error("websocket closed");
        await withTimeout(
          new Promise((resolve, reject) => waiters.push({ resolve, reject })),
          timeoutMs,
          "websocket message",
        );
      }
      return messages.shift();
    },
  };
}

export function withTimeout(promise, timeoutMs, label = "operation") {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${label} timed out`)), timeoutMs);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

export async function waitUntil(predicate, timeoutMs = 5000, label = "condition") {
  const deadline = Date.now() + timeoutMs;
  while (!predicate()) {
    if (Date.now() >= deadline) throw new Error(`${label} not met`);
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}
