export async function resolve(specifier, context, nextResolve) {
  if (specifier === "./egress.js" && context.parentURL.endsWith("/fetch-relay/src/index.js")) {
    return { url: new URL("./egress.mjs", import.meta.url).href, shortCircuit: true };
  }
  return nextResolve(specifier, context);
}
