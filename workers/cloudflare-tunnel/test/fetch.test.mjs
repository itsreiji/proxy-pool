import { contract } from "../../fetch-relay/test/contract.mjs";
import worker from "../src/index.js";
contract("Cloudflare adapter", (request, env) => worker.fetch(request, env));
