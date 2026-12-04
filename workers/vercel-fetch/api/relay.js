import { handleFetch } from "../../fetch-relay/src/index.js";

export default {
  fetch(request) {
    return handleFetch(request, process.env);
  },
};
