//! Static claim page: plain HTML/CSS/JS served by the same Axum app from `/`
//! (docs/architecture.md §7 stage 2, "同源双 Tab"). The assets live as
//! standalone files under `static/` and are embedded with `include_str!` so a
//! plain `cargo run` serves them with no frontend build chain, no extra
//! runtime files, and no new dependencies. This module only owns static
//! routes; the API stays in `routes.rs`, quotas/migrations in `lib.rs`.

use std::sync::LazyLock;

use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use sha2::{Digest, Sha256};

const INDEX_HTML: &str = include_str!("../static/index.html");
const APP_CSS: &str = include_str!("../static/app.css");
const APP_JS: &str = include_str!("../static/app.js");
const CSS_TYPE: &str = "text/css; charset=utf-8";
const JS_TYPE: &str = "text/javascript; charset=utf-8";
const IMMUTABLE: &str = "public, max-age=31536000, immutable";

static CSS_PATH: LazyLock<String> = LazyLock::new(|| asset_path("css", APP_CSS));
static JS_PATH: LazyLock<String> = LazyLock::new(|| asset_path("js", APP_JS));
static RENDERED_INDEX: LazyLock<String> = LazyLock::new(|| {
    INDEX_HTML
        .replace("/app.css", CSS_PATH.as_str())
        .replace("/app.js", JS_PATH.as_str())
});

fn asset_path(extension: &str, body: &str) -> String {
    format!("/assets/app.{:x}.{extension}", Sha256::digest(body))
}

/// Static routes for the claim page. Merged into the API router by
/// `routes::router`; handlers are stateless so this is a `Router<()>`.
pub fn router() -> Router {
    Router::new()
        .route("/", get(index))
        .route(
            CSS_PATH.as_str(),
            get(|| async { asset(CSS_TYPE, IMMUTABLE, APP_CSS) }),
        )
        .route(
            JS_PATH.as_str(),
            get(|| async { asset(JS_TYPE, IMMUTABLE, APP_JS) }),
        )
        // Keep the old URLs available for clients that already reference them.
        .route(
            "/app.css",
            get(|| async { asset(CSS_TYPE, "no-cache", APP_CSS) }),
        )
        .route(
            "/app.js",
            get(|| async { asset(JS_TYPE, "no-cache", APP_JS) }),
        )
        .route("/favicon.ico", get(favicon))
}

async fn index() -> Response {
    // Revalidate the HTML so it picks up the asset URLs for this release.
    (
        [(header::CACHE_CONTROL, "no-cache")],
        Html(RENDERED_INDEX.as_str()),
    )
        .into_response()
}

fn asset(content_type: &'static str, cache_control: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

async fn favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::ServiceExt;

    async fn get_path(app: &Router, path: &str) -> Response {
        app.clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn index_revalidates_and_references_immutable_assets() {
        let app = router();
        let index = get_path(&app, "/").await;
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(index.headers()[header::CACHE_CONTROL], "no-cache");
        let html = to_bytes(index.into_body(), usize::MAX).await.unwrap();
        let html = std::str::from_utf8(&html).unwrap();

        for (attribute, extension, content_type, contents) in [
            ("href", "css", CSS_TYPE, APP_CSS),
            ("src", "js", JS_TYPE, APP_JS),
        ] {
            let path = asset_path(extension, contents);
            assert!(html.contains(&format!("{attribute}=\"{path}\"")));
            assert!(!html.contains(&format!("{attribute}=\"/app.{extension}\"")));

            let response = get_path(&app, &path).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], content_type);
            assert_eq!(response.headers()[header::CACHE_CONTROL], IMMUTABLE);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(body.as_ref(), contents.as_bytes());

            let previous = asset_path(extension, "previous release");
            assert_eq!(
                get_path(&app, &previous).await.status(),
                StatusCode::NOT_FOUND
            );
            let legacy = get_path(&app, &format!("/app.{extension}")).await;
            assert_eq!(legacy.status(), StatusCode::OK);
            assert_eq!(legacy.headers()[header::CACHE_CONTROL], "no-cache");
        }
    }
}
