export const state = {};
export function reset() {
  Object.assign(state, {
    supported: true, addresses: ["8.8.8.8"], resolves: 0, opens: [], sends: [],
    closes: 0, tlsFailure: false, resolveFailure: false, resolving: null,
    reply: () => new Response("origin"),
  });
}
reset();
export default {
  get supported() { return state.supported; },
  async resolve(hostname, signal) {
    state.resolves++;
    if (state.resolving) await state.resolving();
    if (state.resolveFailure) throw new Error("fixture detail");
    return state.addresses;
  },
  async open(options) {
    state.opens.push(options);
    if (state.tlsFailure || options.signal.aborted) throw new Error("fixture detail");
    return {
      async send(request) {
        state.sends.push(request);
        return state.reply(request);
      },
      close() { state.closes++; },
    };
  },
};
