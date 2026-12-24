use std::path::Path;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use tower_http::services::ServeDir;

pub const GUI_DIR_ENV: &str = "TILETOPIA_GUI_DIR";
const STORY_PAGE: &str = "/story.html";
// Cesium.js calls eval while it loads, starts workers from blob urls and sets inline styles
const STORY_PAGE_POLICY: &str = "default-src 'self'; script-src 'self' blob: 'unsafe-eval'; \
     worker-src 'self' blob:; style-src 'self' 'unsafe-inline'; \
     img-src 'self' data: blob: http: https:; connect-src 'self' data: blob: http: https:; \
     object-src 'none'; base-uri 'none'; form-action 'none'";
const DASHBOARD_POLICY: &str = "frame-ancestors 'none'; object-src 'none'; base-uri 'none'";

pub fn with_dashboard(api: Router, gui_dir: &Path) -> Result<Router, String> {
    for page in ["index.html", STORY_PAGE.trim_start_matches('/')] {
        if !gui_dir.join(page).is_file() {
            return Err(format!(
                "{GUI_DIR_ENV} is {}, which has no {page}: point it at gui/dist after `pnpm --dir gui build`",
                gui_dir.display()
            ));
        }
    }
    let files = Router::new()
        .fallback_service(ServeDir::new(gui_dir))
        .layer(middleware::from_fn(add_page_headers));
    Ok(api.fallback_service(files))
}

async fn add_page_headers(request: Request, next: Next) -> Response {
    let policy = if request.uri().path() == STORY_PAGE {
        STORY_PAGE_POLICY
    } else {
        DASHBOARD_POLICY
    };
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(policy),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}
