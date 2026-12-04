//! Deployment template assembled from the shared fetch handler and the Vercel
//! adapter sources.
//!
//! The repository adapter imports the sibling `fetch-relay` sources, which do
//! not exist in a standalone Vercel deployment. The packaged copy keeps the
//! same handler and egress module under `lib/fetch-relay/` and rewrites only
//! that import.

#[derive(Debug, Clone)]
pub struct TemplateFile {
    pub path: &'static str,
    pub contents: String,
}

const ADAPTER: &str = include_str!("../../../../../workers/vercel-fetch/api/relay.js");
const HANDLER: &str = include_str!("../../../../../workers/fetch-relay/src/index.js");
const POLICY: &str = include_str!("../../../../../workers/fetch-relay/src/policy.js");
const EGRESS: &str = include_str!("../../../../../workers/fetch-relay/src/egress.js");
const PACKAGE: &str = r#"{
  "private": true,
  "type": "module"
}
"#;
const VERCEL: &str = include_str!("../../../../../workers/vercel-fetch/vercel.json");

const REPOSITORY_IMPORT: &str = "../../fetch-relay/src/index.js";
const PACKAGED_IMPORT: &str = "../lib/fetch-relay/index.js";

pub fn files() -> Vec<TemplateFile> {
    let adapter = ADAPTER.replace(REPOSITORY_IMPORT, PACKAGED_IMPORT);
    debug_assert!(!adapter.contains(REPOSITORY_IMPORT));
    vec![
        TemplateFile {
            path: "api/relay.js",
            contents: adapter,
        },
        TemplateFile {
            path: "lib/fetch-relay/index.js",
            contents: HANDLER.to_string(),
        },
        TemplateFile {
            path: "lib/fetch-relay/policy.js",
            contents: POLICY.to_string(),
        },
        TemplateFile {
            path: "lib/fetch-relay/egress.js",
            contents: EGRESS.to_string(),
        },
        TemplateFile {
            path: "vercel.json",
            contents: VERCEL.to_string(),
        },
        TemplateFile {
            path: "package.json",
            contents: PACKAGE.to_string(),
        },
    ]
}
