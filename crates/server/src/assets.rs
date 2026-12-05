//! Static UI assets.
//!
//! With the `embedded-ui` feature the built Dioxus bundle in `crates/ui/dist`
//! is compiled into the binary. Without it a small built-in notice is served,
//! so a clean checkout builds and tests without running `dx`.

use axum::{
    http::{Uri, header},
    response::{IntoResponse, Response},
};

/// The built UI bundle, when the `embedded-ui` feature is on.
#[cfg(feature = "embedded-ui")]
static UI: include_dir::Dir<'_> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/../ui/dist");

/// The page served when the UI bundle was not embedded.
const UI_NOT_BUILT_HTML: &str = r#"<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>proxy-pool</title>
  </head>
  <body>
    <main>
      <h1>UI not built</h1>
      <p>This binary has no embedded UI bundle. Build one with <code>crates/ui/build.sh</code> and rebuild with the <code>embedded-ui</code> feature.</p>
      <p>The API is still available under <code>/api</code>.</p>
    </main>
  </body>
</html>
"#;

const INDEX_HTML: &str = "index.html";

/// Serves an asset, or the entry point for an unknown client-side route.
pub fn serve(uri: &Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.is_empty() {
        return entry_point();
    }
    let asset = if path == INDEX_HTML {
        None
    } else {
        lookup(path)
    };
    match asset {
        Some((bytes, content_type)) => (content_type_headers(content_type), bytes).into_response(),
        None => entry_point(),
    }
}

/// The SPA entry point, for `/` and every unknown non-API path.
fn entry_point() -> Response {
    #[cfg(feature = "embedded-ui")]
    {
        if let Some((bytes, content_type)) = lookup(INDEX_HTML) {
            return (content_type_headers(content_type), bytes).into_response();
        }
    }
    (
        content_type_headers("text/html; charset=utf-8"),
        UI_NOT_BUILT_HTML,
    )
        .into_response()
}

#[cfg(feature = "embedded-ui")]
fn lookup(path: &str) -> Option<(&'static [u8], &'static str)> {
    let file = UI.get_file(path)?;
    Some((file.contents(), content_type(path)))
}

#[cfg(not(feature = "embedded-ui"))]
fn lookup(_path: &str) -> Option<(&'static [u8], &'static str)> {
    None
}

/// The content type for an asset path.
pub fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or_default() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "wasm" => "application/wasm",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn content_type_headers(content_type: &'static str) -> [(header::HeaderName, &'static str); 1] {
    [(header::CONTENT_TYPE, content_type)]
}

#[cfg(test)]
mod tests {
    use axum::http::Uri;

    use super::{content_type, serve};

    #[test]
    fn content_types_are_explicit() {
        assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
        assert_eq!(
            content_type("assets/app.js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(content_type("assets/app.css"), "text/css; charset=utf-8");
        assert_eq!(content_type("assets/app_bg.wasm"), "application/wasm");
        assert_eq!(content_type("assets/icon.svg"), "image/svg+xml");
        assert_eq!(
            content_type("assets/no-extension"),
            "application/octet-stream"
        );
    }

    #[test]
    fn root_and_unknown_paths_serve_the_entry_point() {
        for path in ["/", "/pools", "/endpoints/ep_0123456789abcdef"] {
            let response = serve(&path.parse::<Uri>().expect("a uri"));
            assert_eq!(response.status(), 200, "{path}");
            assert_eq!(
                response.headers()["content-type"],
                "text/html; charset=utf-8",
                "{path}"
            );
        }
    }
}
