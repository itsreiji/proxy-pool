export const MAX_ORIGIN_BYTES = 2048;
export const MAX_PATH_BYTES = 8192;

export function validOrigin(origin) {
  if (typeof origin !== "string" || origin.length > MAX_ORIGIN_BYTES || /[^\x00-\x7f]|\*/.test(origin)) return false;
  try {
    const url = new URL(origin);
    return url.protocol === "https:" && url.hostname !== "" && url.port !== "0" && url.origin === origin;
  } catch {
    return false;
  }
}

export function parseTarget(origin, path) {
  if (!validOrigin(origin) || typeof path !== "string" || path.length > MAX_PATH_BYTES || !path.startsWith("/") || path.startsWith("//")) return null;
  for (let i = 0; i < path.length; i++) {
    if (path[i] === "%") {
      if (!/^[0-9a-f]{2}$/i.test(path.slice(i + 1, i + 3))) return null;
      const octet = parseInt(path.slice(i + 1, i + 3), 16);
      if (octet <= 31 || octet === 127 || octet === 92 || (i === 1 && octet === 47)) return null;
      i += 2;
    } else if (!/[a-zA-Z0-9\-._~!$&'()*+,;=:@/?]/.test(path[i])) return null;
  }
  const url = new URL(origin + path);
  if (url.href !== origin + path || url.origin !== origin) return null;
  return { origin, url: url.href, hostname: url.hostname, port: Number(url.port || 443) };
}

export function allowedOrigins(value) {
  try {
    const origins = JSON.parse(value ?? "[]");
    return Array.isArray(origins) && origins.every(validOrigin) ? origins : null;
  } catch {
    return null;
  }
}

export function allowedMethod(method, headers) {
  return ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"].includes(method)
    && headers.get("upgrade") === null
    && !(headers.get("connection") ?? "").split(",").some((token) => token.trim().toLowerCase() === "upgrade");
}

// Conservative classification, not a DNS or connection-time security boundary.
export function publicAddress(address) {
  if (typeof address !== "string") return false;
  if (/^(?:\d{1,3}\.){3}\d{1,3}$/.test(address)) {
    const parts = address.split(".");
    const [a, b, c] = parts.map(Number);
    if (parts.some((part) => String(Number(part)) !== part || Number(part) > 255)) return false;
    if (a === 0 || a === 10 || a === 127 || a >= 224) return false;
    if (a === 100 && b >= 64 && b <= 127) return false;
    if (a === 169 && b === 254) return false;
    if (a === 172 && b >= 16 && b <= 31) return false;
    if (a === 192 && (b === 168 || (b === 0 && (c === 0 || c === 2)) || (b === 88 && c === 99))) return false;
    if (a === 198 && (b === 18 || b === 19 || (b === 51 && c === 100))) return false;
    if (a === 203 && b === 0 && c === 113) return false;
    return true;
  }
  if (!address.includes(":") || !/^[0-9a-f:]+$/i.test(address)) return false;
  try {
    const host = new URL(`https://[${address}]/`).hostname.slice(1, -1);
    const [first, second = "0"] = host.split(":");
    const a = parseInt(first, 16), b = parseInt(second || "0", 16);
    // Only global unicast; exclude special-purpose, documentation and 6to4.
    if (!(a >= 0x2000 && a <= 0x3fff)) return false;
    if (a === 0x2001 && (b < 0x200 || b === 0xdb8)) return false;
    if (a === 0x2002 || (a === 0x3fff && b <= 0xfff)) return false;
    return true;
  } catch {
    return false;
  }
}

export function publicHost(host) {
  if (host.startsWith("[")) return publicAddress(host.slice(1, -1));
  if (/^[0-9.]+$/.test(host)) return publicAddress(host);
  const name = host.toLowerCase().replace(/\.$/, "");
  if (!name.includes(".") || !/^[a-z0-9.-]+$/.test(name)) return false;
  return !["localhost", "local", "internal", "home.arpa", "metadata.google"].some((suffix) => name === suffix || name.endsWith(`.${suffix}`));
}
