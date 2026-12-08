//! Worker sources packaged for a Cloudflare module upload.
//!
//! The repository sources import their sibling modules by relative path. A
//! Workers upload carries each module separately, so the packaged copy keeps
//! the same relative layout and rewrites only the tunnel's cross-worker
//! import. The entry module is always `index.js`, and it is the only module
//! with a default export: Cloudflare registers and routes a Worker only from
//! that export, so the fetch entry wraps the handler library.

#[derive(Debug, Clone)]
pub struct TemplateFile {
    pub path: &'static str,
    pub contents: String,
}

const INDEX_MODULE: &str = "index.js";
const TUNNEL: &str = include_str!("../../../../workers/cloudflare-tunnel/src/index.js");
const HANDLER: &str = include_str!("../../../../workers/fetch-relay/src/index.js");
const POLICY: &str = include_str!("../../../../workers/fetch-relay/src/policy.js");
const EGRESS: &str = include_str!("../../../../workers/fetch-relay/src/egress.js");

const TUNNEL_REPOSITORY_IMPORT: &str = "../../fetch-relay/src/index.js";
const TUNNEL_PACKAGED_IMPORT: &str = "./fetch-relay/index.js";

/// The fetch-only entry: a routed default export over the shared handler.
/// Without it the upload succeeds but the Worker has no handler and its
/// workers.dev route answers 404.
const FETCH_ENTRY: &str = r#"import { handleFetch } from "./fetch-relay/index.js";

export default { fetch: handleFetch };
"#;

/// The entry module name the upload metadata declares.
pub fn main_module() -> &'static str {
    INDEX_MODULE
}

/// The packaged modules for a tunnel or a fetch Worker.
///
/// Both kinds keep the shared handler under `fetch-relay/`, where its
/// relative imports resolve unchanged; only the entry module differs.
pub fn files(tunnel: bool) -> Vec<TemplateFile> {
    if tunnel {
        let tunnel = TUNNEL.replace(TUNNEL_REPOSITORY_IMPORT, TUNNEL_PACKAGED_IMPORT);
        debug_assert!(!tunnel.contains(TUNNEL_REPOSITORY_IMPORT));
        vec![
            TemplateFile {
                path: INDEX_MODULE,
                contents: tunnel,
            },
            TemplateFile {
                path: "fetch-relay/index.js",
                contents: HANDLER.to_string(),
            },
            TemplateFile {
                path: "fetch-relay/policy.js",
                contents: POLICY.to_string(),
            },
            TemplateFile {
                path: "fetch-relay/egress.js",
                contents: EGRESS.to_string(),
            },
        ]
    } else {
        vec![
            TemplateFile {
                path: INDEX_MODULE,
                contents: FETCH_ENTRY.to_string(),
            },
            TemplateFile {
                path: "fetch-relay/index.js",
                contents: HANDLER.to_string(),
            },
            TemplateFile {
                path: "fetch-relay/policy.js",
                contents: POLICY.to_string(),
            },
            TemplateFile {
                path: "fetch-relay/egress.js",
                contents: EGRESS.to_string(),
            },
        ]
    }
}
