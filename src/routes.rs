// Router setup
use crate::handlers;
use crate::server::state::AppState;
use axum::error_handling::HandleErrorLayer;
use axum::extract::{MatchedPath, Request};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use axum::{Router, http};
use http::HeaderValue;
use http::header::CACHE_CONTROL;
use http::header::HeaderName;
use http::uri::{PathAndQuery, Uri};
use std::time;
use tower::timeout::TimeoutLayer;
use tower::{BoxError, ServiceBuilder, ServiceExt};
use tower_http::cors;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeaderLayer;
use tracing::error;

/// Response header carrying the route pattern that handled the request, so request logs
/// (Caddy) can be grouped per endpoint without leaking IDs or other request data.
pub const X_ROUTE: HeaderName = HeaderName::from_static("x-route");

const STATIC_PREFIX: &str = "/static";
/// Registered as a regular route (not `nest_service`) so that axum sets `MatchedPath` for it;
/// nested services only get a private matched path that middleware can't read.
const STATIC_ROUTE: &str = "/static/{*path}";

/// Sets `X-Route` to the matched route pattern on every response from a matched route,
/// including error responses. Only attached via `route_layer`, so the 404 fallback for
/// unmatched paths never gets the header.
async fn route_header(req: Request, next: Next) -> Response {
    // Patterns are registered by us and are always valid header values; skip rather than panic.
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .and_then(|matched| HeaderValue::from_str(matched.as_str()).ok());
    let mut response = next.run(req).await;
    if let Some(route) = route {
        response.headers_mut().insert(X_ROUTE, route);
    }
    response
}

/// Strip `STATIC_PREFIX` so `ServeDir` resolves `/static/style.css` to `static/style.css`.
/// Only operates on the raw path, so percent-encoding and the query string are preserved.
fn strip_static_prefix(mut req: Request) -> Request {
    let stripped = req
        .uri()
        .path_and_query()
        .and_then(|pq| pq.as_str().strip_prefix(STATIC_PREFIX))
        .and_then(|rest| rest.parse::<PathAndQuery>().ok());
    if let Some(path_and_query) = stripped {
        let mut parts = req.uri().clone().into_parts();
        parts.path_and_query = Some(path_and_query);
        if let Ok(uri) = Uri::from_parts(parts) {
            *req.uri_mut() = uri;
        }
    }
    req
}

/// Attach the `X-Route` middleware. Must be called on the final router, after all
/// routes and nests are registered, so it covers every route with its full prefix.
fn with_route_header<S: Clone + Send + Sync + 'static>(router: Router<S>) -> Router<S> {
    router.route_layer(middleware::from_fn(route_header))
}

pub fn create_router(state: AppState) -> Router {
    let router = Router::new()
        .route("/", get(handlers::root))
        .route("/healthy", get(handlers::healthy))
        .route("/stop/{stop_name}", get(handlers::by_stop_name))
        .route("/stops", get(handlers::stop_names))
        .route("/trains", get(handlers::train_journeys))
        .route("/trains.html", get(handlers::train_journeys_html))
        .route_service(
            STATIC_ROUTE,
            ServeDir::new("static").map_request(strip_static_prefix),
        )
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(|_: BoxError| async {
                    error!("Timed out");
                    (StatusCode::REQUEST_TIMEOUT, "Timed out. Sorry!".to_string())
                }))
                .layer(TimeoutLayer::new(time::Duration::from_millis(500)))
                .layer(
                    CorsLayer::new()
                        .allow_methods([http::Method::GET])
                        .allow_origin(cors::Any),
                ),
        )
        .layer(SetResponseHeaderLayer::if_not_present(
            CACHE_CONTROL,
            HeaderValue::from_static("public, s-maxage=10, max-age=30"),
        ));
    with_route_header(router).with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::membased::{Journeys, Stops};
    use crate::server::infra::WebappError;
    use axum::body::Body;
    use std::sync::{Arc, RwLock};

    fn app() -> Router {
        let stops = Stops::new(vec![]);
        let journeys = Journeys::new(&stops, std::iter::empty());
        create_router(AppState {
            state: Arc::new(RwLock::new(journeys)),
            stops: Arc::new(stops),
            last_successful_sync: Arc::new(RwLock::new(0)),
            next_sync: Arc::new(RwLock::new(0)),
            assets_path: "/static".to_string(),
        })
    }

    async fn get_response(app: Router, uri: &str) -> Response {
        app.oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    fn x_route(response: &Response) -> Option<&str> {
        response.headers().get(X_ROUTE).map(|v| v.to_str().unwrap())
    }

    #[tokio::test]
    async fn path_parameter_reports_pattern_not_path() {
        let response = get_response(app(), "/stop/Oslo%20S").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(x_route(&response), Some("/stop/{stop_name}"));
    }

    #[tokio::test]
    async fn static_files_report_fixed_pattern() {
        let response = get_response(app(), "/static/style.css").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(x_route(&response), Some(STATIC_ROUTE));
    }

    #[tokio::test]
    async fn nested_route_includes_full_prefix() {
        let api = Router::new().route("/items/{id}", get(|| async { "ok" }));
        let app = with_route_header(Router::new().nest("/api/v1", api));
        let response = get_response(app, "/api/v1/items/42").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(x_route(&response), Some("/api/v1/items/{id}"));
    }

    #[tokio::test]
    async fn unknown_path_has_no_route_header() {
        let response = get_response(app(), "/does/not/exist").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(x_route(&response), None);
    }

    #[tokio::test]
    async fn error_status_from_handler_still_sets_header() {
        async fn failing() -> Result<String, WebappError> {
            Err(anyhow::anyhow!("boom").into())
        }
        let app = with_route_header(
            Router::new().nest("/api", Router::new().route("/fail/{id}", get(failing))),
        );
        let response = get_response(app, "/api/fail/123").await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(x_route(&response), Some("/api/fail/{id}"));
    }
}
