// Coverage for the web batch-scan surface (`crates/sloc-web/src/batch_page.rs`):
// the `GET /batch` form page (local + server-mode copy), the `POST /batch/run`
// handler (empty-list error, and a real end-to-end scan of a temp project that
// writes per-project + combined artifacts), and `GET /batch-out/{*path}`
// (served artifact, traversal rejection, and missing file). Driven through the
// real router so middleware and route wiring are exercised too.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use sloc_web::{TEST_SERVER_MODE_API_KEY, make_test_router, make_test_router_server_mode};
use tower::ServiceExt;

async fn get(app: Router, uri: &str) -> (StatusCode, String) {
    let resp = app
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn post_form(app: Router, uri: &str, body: String) -> axum::response::Response {
    app.oneshot(
        Request::post(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn batch_page_renders_local_copy() {
    let (status, body) = get(make_test_router(), "/batch").await;
    assert_eq!(status, StatusCode::OK);
    // Local-mode copy + the form action both come from the template.
    assert!(body.contains("Local"), "local label missing: {body:.200}");
    assert!(body.contains("/batch/run"), "form action missing");
}

#[tokio::test]
async fn batch_page_renders_server_copy() {
    let resp = make_test_router_server_mode()
        .oneshot(
            Request::get("/batch")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {TEST_SERVER_MODE_API_KEY}"),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("Server"),
        "server-mode label missing: {:.200}",
        body
    );
}

#[tokio::test]
async fn batch_run_rejects_empty_project_list() {
    let resp = post_form(make_test_router(), "/batch/run", "projects=".to_owned()).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("Could not read the project list"),
        "expected the parse-error page, got: {:.200}",
        body
    );
}

#[tokio::test]
async fn batch_artifact_missing_file_is_404() {
    let (status, _) = get(
        make_test_router(),
        "/batch-out/does-not-exist/batch-index.html",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn batch_run_scans_project_and_serves_index() {
    // A real one-file project to scan.
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("main.rs"),
        "fn main() {\n    // hello\n    println!(\"hi\");\n}\n",
    )
    .unwrap();

    // Encode the path into the form body (Windows backslashes etc.).
    let encoded: String =
        url::form_urlencoded::byte_serialize(proj.path().to_string_lossy().as_bytes()).collect();
    let body = format!("projects={encoded}&fmt_html=on&fmt_csv=on&jobs=2");

    let resp = post_form(make_test_router(), "/batch/run", body).await;
    assert_eq!(
        resp.status(),
        StatusCode::SEE_OTHER,
        "successful batch run should redirect to the index"
    );
    let location = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        location.starts_with("/batch-out/") && location.ends_with("/batch-index.html"),
        "unexpected redirect target: {location}"
    );
    // id = middle segment of /batch-out/<id>/batch-index.html
    let id = location
        .trim_start_matches("/batch-out/")
        .trim_end_matches("/batch-index.html")
        .to_owned();

    // The generated index is now served path-safely.
    let (status, index_html) = get(make_test_router(), &location).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        index_html.contains("<html") || index_html.contains("<!doctype"),
        "index should be an HTML document"
    );

    // Traversal attempt stays inside the batch tree → 404, not a file read.
    let (trav_status, _) = get(make_test_router(), "/batch-out/../../../../Cargo.toml").await;
    assert_eq!(trav_status, StatusCode::NOT_FOUND);

    // Best-effort cleanup of the generated run dir (gitignored out/ tree).
    let out_dir = std::env::current_dir()
        .unwrap()
        .join("out/web/batch")
        .join(&id);
    let _ = std::fs::remove_dir_all(out_dir);
}
