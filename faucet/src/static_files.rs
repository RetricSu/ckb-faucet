//! Static claim page: plain HTML/CSS/JS served by the same Axum app from `/`
//! (docs/architecture.md §7 stage 2, "同源双 Tab"). The assets live as
//! standalone files under `static/` and are embedded with `include_str!` so a
//! plain `cargo run` serves them with no frontend build chain, no extra
//! runtime files, and no new dependencies. This module only owns static
//! routes; the API stays in `routes.rs`, quotas/migrations in `lib.rs`.

use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;

const INDEX_HTML: &str = include_str!("../static/index.html");
const APP_CSS: &str = include_str!("../static/app.css");
const APP_JS: &str = include_str!("../static/app.js");

/// Static routes for the claim page. Merged into the API router by
/// `routes::router`; handlers are stateless so this is a `Router<()>`.
pub fn router() -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.css", get(css))
        .route("/app.js", get(js))
        .route("/favicon.ico", get(favicon))
}

async fn index() -> Response {
    // No-cache so edits to the page show up on the next reload; the asset
    // files below carry a short cache instead.
    ([(header::CACHE_CONTROL, "no-cache")], Html(INDEX_HTML)).into_response()
}

async fn css() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        APP_CSS,
    )
        .into_response()
}

async fn js() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        APP_JS,
    )
        .into_response()
}

async fn favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}
