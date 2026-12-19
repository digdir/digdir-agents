//! The page's files.

use axum::{
    http::{HeaderValue, StatusCode, Uri, header},
    response::{Html, IntoResponse, Response},
};

/// The built page. Debug builds read it from disk, so a rebuilt page shows without rebuilding the server, and
/// `cargo build` never needs npm. Release builds carry it.
mod embedded {
    #![allow(
        clippy::disallowed_methods,
        reason = "the derive's code for debug builds finds the files with `Path::canonicalize`"
    )]

    #[derive(rust_embed::Embed)]
    #[folder = "web/dist"]
    pub(super) struct Page;
}

use embedded::Page;

const NOT_BUILT: &str = "<!doctype html><meta charset=utf-8><title>agentctl</title>\
    <p>The page is not built. Run <code>npm ci &amp;&amp; npm run build</code> in <code>gui/web</code>, \
    or <code>npm run dev</code> there for a development server.</p>";

/// Answers with the file at `uri`, or the page when the path names none.
pub(crate) fn serve(uri: &Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    match Page::get(path) {
        Some(file) => {
            let mut response = file.data.into_owned().into_response();
            let headers = response.headers_mut();
            if let Ok(mime) = HeaderValue::from_str(file.metadata.mimetype()) {
                headers.insert(header::CONTENT_TYPE, mime);
            }
            // Vite names built assets by their content, so only the page itself must be fetched again.
            let cache = if path.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
            response
        }
        None if path == "index.html" => Html(NOT_BUILT).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
