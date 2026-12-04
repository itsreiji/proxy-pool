export async function resolve(specifier, context, nextResolve) {
  if (specifier === "./egress.js" && context.parentURL.endsWith("/fetch-relay/src/index.js")) {
    return { url: new URL("../../fetch-relay/test/egress.mjs", import.meta.url).href, shortCircuit: true };
  }
  if (specifier === "cloudflare:sockets") {
    return { url: new URL("./sockets.mjs", import.meta.url).href, shortCircuit: true };
  }
  return nextResolve(specifier, context);
}
