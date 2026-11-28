//! 静态资源的缓存策略：带版本号的可长缓存，首页必须回源。
//!
//! 为什么值得单开一个用例：这两条头一旦写错，症状是「升级后用户还在跑旧脚本」——
//! 前端与新接口对不上，报的却是一堆莫名其妙的错，而服务器日志里一切正常。
//! 反过来写太宽松（首页也可长缓存）同样致命，且**同样**只在升级那一刻暴露。

mod common;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use common::test_state_with_static;
use finweb::handlers;

/// 造一个最小静态目录：首页（含 `{{V}}` 占位符）+ 一个脚本资产
fn make_static_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().expect("建临时静态目录失败");
    std::fs::write(
        d.path().join("index.html"),
        "<html><script src=\"/app.js?v={{V}}\"></script></html>",
    )
    .unwrap();
    std::fs::write(d.path().join("app.js"), "// body\n").unwrap();
    d
}

fn cache_control(h: &header::HeaderMap) -> String {
    h.get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn get(
    state: std::sync::Arc<finweb::state::WebState>,
    uri: &str,
) -> axum::response::Response {
    handlers::router(state)
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn versioned_asset_is_cacheable_for_a_year() {
    let d = make_static_dir();
    let (state, _books, _guard) = test_state_with_static(d.path().to_path_buf());
    let resp = get(state, "/app.js?v=abc123").await;
    assert_eq!(resp.status(), StatusCode::OK, "带 ?v= 的资产应能取到");
    let cc = cache_control(resp.headers());
    assert!(
        cc.contains("immutable"),
        "带 ?v= 的资产应可长缓存（内容一变 URL 就变），实际：{cc:?}"
    );
}

#[tokio::test]
async fn unversioned_asset_must_revalidate() {
    let d = make_static_dir();
    let (state, _books, _guard) = test_state_with_static(d.path().to_path_buf());
    let resp = get(state, "/app.js").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let cc = cache_control(resp.headers());
    assert!(
        cc.contains("no-cache") && !cc.contains("immutable"),
        "没带版本号的直达请求必须回源验证，否则升级后用户拿旧脚本打新接口，实际：{cc:?}"
    );
}

#[tokio::test]
async fn index_html_is_never_cached() {
    let d = make_static_dir();
    let (state, _books, _guard) = test_state_with_static(d.path().to_path_buf());
    let resp = get(state, "/").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        cache_control(resp.headers()).contains("no-cache"),
        "首页带 {{{{V}}}} 替换，缓存住就等于把旧资源版本号钉在用户浏览器里"
    );
    let body = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
    let html = String::from_utf8_lossy(&body);
    assert!(!html.contains("{{V}}"), "占位符必须被替换掉，实际：{html}");
}

// ---------------------------------------------------------------------------
// PWA：manifest / 图标 / service worker
// ---------------------------------------------------------------------------

/// 造一个带 PWA 资源的最小静态目录。
fn make_pwa_static_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().expect("建临时静态目录失败");
    std::fs::write(
        d.path().join("index.html"),
        concat!(
            r##"<meta name="theme-color" content="#1e40af" />"##,
            r#"<meta name="asset-ver" content="{{V}}" />"#,
            r#"<link rel="manifest" href="/manifest.webmanifest?v={{V}}" />"#,
            r#"<link rel="apple-touch-icon" href="/icon-180.png?v={{V}}" />"#,
            r#"<script defer src="/app.js?v={{V}}"></script>"#
        ),
    )
    .unwrap();
    std::fs::write(d.path().join("app.js"), "// body\n").unwrap();
    std::fs::write(d.path().join("manifest.webmanifest"), "{}").unwrap();
    std::fs::write(d.path().join("icon-180.png"), b"\x89PNG").unwrap();
    std::fs::write(d.path().join("icon-192.png"), b"\x89PNG").unwrap();
    d
}

/// manifest 必须能被浏览器按正确的 MIME 取到。
///
/// `application/manifest+json` 是 Chrome 判定「这是不是一个可安装应用」的硬条件之一；
/// 返回 `text/plain` 或 `application/octet-stream` 时**不会报错**，只是装不了 ——
/// 排查时最容易漏掉。
#[tokio::test]
async fn manifest_is_served_with_the_manifest_mime_type() {
    let d = make_pwa_static_dir();
    let (state, _books, _guard) = test_state_with_static(d.path().to_path_buf());
    let resp = get(state, "/manifest.webmanifest?v=abc123").await;
    assert_eq!(resp.status(), StatusCode::OK, "manifest 应能取到");
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(
        ct.contains("manifest+json") || ct.contains("application/json"),
        "manifest 的 Content-Type 必须是 manifest+json，否则浏览器不认可安装，实际：{ct:?}"
    );
}

/// 图标与 manifest 都要参与版本号 —— 只改图标时 `?v=` 必须变，
/// 否则浏览器那条一年期 immutable 会把旧图钉死。
#[tokio::test]
async fn pwa_assets_are_versioned_and_cacheable() {
    let d = make_pwa_static_dir();
    let (state, _books, _guard) = test_state_with_static(d.path().to_path_buf());
    for uri in ["/icon-192.png?v=abc123", "/manifest.webmanifest?v=abc123"] {
        let resp = get(state.clone(), uri).await;
        assert!(
            cache_control(resp.headers()).contains("immutable"),
            "{uri} 带 ?v= 时应可长缓存"
        );
    }
}

/// 首页必须真的把 manifest、theme-color、defer 写进去。
///
/// 这条盯的是「接线」而不是某个函数：漏一个 link 或漏一个 defer，
/// 上面那些资源级用例照样全绿，但用户侧 PWA 装不上 / 首屏又退回串行。
#[tokio::test]
async fn real_index_wires_manifest_theme_color_and_defer_scripts() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
    let html = std::fs::read_to_string(dir.join("index.html")).expect("读真 index.html 失败");

    assert!(
        html.contains(r#"rel="manifest""#),
        "index.html 缺 manifest link，PWA 装不上"
    );
    assert!(
        html.contains("theme-color"),
        "index.html 缺 theme-color，安装后的标题栏会是默认色"
    );
    assert!(
        html.contains(r#"name="asset-ver""#),
        "index.html 缺 asset-ver meta，Service Worker 拿不到版本号"
    );

    // 每一个 <script> 都必须 defer：
    // 顶层立即执行代码只有事件注册（不依赖 DOM），而 18 个脚本串行等待
    // 会把首屏拖成 18 个往返。漏一个就又退回串行。
    let mut scripts = 0usize;
    for line in html.lines() {
        let t = line.trim();
        if !t.starts_with("<script") {
            continue;
        }
        scripts += 1;
        assert!(
            t.contains("defer"),
            "这个 <script> 少了 defer（18 个脚本必须全部 defer，漏一个就退回串行）：{t}"
        );
        assert!(
            !t.contains("async"),
            "不要用 async：它不保证执行顺序，而 VIEWS 依赖前面的函数声明：{t}"
        );
    }
    assert!(
        scripts >= 18,
        "index.html 应有 18 个脚本，实际 {scripts}（少了就说明漏了文件）"
    );
}

/// Service Worker 的三条边界必须写在代码里：不碰 /api/、不接管导航、只处理同源 GET。
///
/// 这条是**纯静态检查**，因为 SW 跑在浏览器里、本地测试跑不到它。
/// 而一旦 `/api/` 被缓存，多人共用的服务器上就会出现「A 看到 B 的数字」——
/// 这不是性能问题，是数据泄露，所以用门禁盯死。
#[test]
fn service_worker_never_caches_api_or_navigation() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
    let src = std::fs::read_to_string(dir.join("sw.js")).expect("读 sw.js 失败");

    assert!(
        src.contains(r#"url.pathname.startsWith("/api/")) return;"#),
        "sw.js 必须在 fetch 最前面放行 /api/：缓存接口响应会让后一个人看到前一个人的数据"
    );
    assert!(
        src.contains(r#"req.mode === "navigate") return;"#),
        "sw.js 不接管导航请求：页面外壳带 {{V}} 版本号，缓存住就把旧版本号钉死"
    );
    assert!(
        src.contains(r#"req.method !== "GET") return;"#),
        "sw.js 只处理 GET：写请求被 SW 介入会破坏幂等语义"
    );
    assert!(
        src.contains("url.origin !== self.location.origin"),
        "sw.js 只处理同源请求"
    );
}
