//! 全局限流的端到端语义：挂在哪、拦成什么、谁不该被拦。
//!
//! 为什么单独一个 target：限流是**横切**在所有 /api/* 前面的，用单测只能证明
//! 桶算得对，证明不了「它真的接在路由上」。而这正是最容易出错的地方 ——
//! layer 加在 `.with_state()` 之后会静默失效（axum 允许编译通过，只是永远
//! 不执行），那种「配了等于没配」的洞只有真的打一轮请求才看得见。
//!
//! 抽桶 + 持续施压，而不是「抽干一次就断言」：令牌最低只降到 0，桶每秒补 20 个，
//! 抽干与断言之间只要隔了 50ms 就补回 1 个 —— 那样的断言测的是自己的时序，
//! 机器慢一点绿、快一点红。所以 soak 每轮重新抽干再探一次，直到真的被拒。
//!
//! 也不用「并发打满」：串行打 160 个请求要 3 秒以上，这期间令牌已补回大半，
//! 桶根本见不了底。这反过来是个好性质 —— 慢速人工操作永远碰不到限流，
//! 被拦的本来就该是脚本那种一秒几百个的形态。

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use common::{authed_get, boss_in_b1, test_state};
use finweb::handlers;
use finweb::state::{WebState, RATE_BURST};

async fn get(state: &Arc<WebState>, uri: &str, sid: &str) -> StatusCode {
    handlers::router(state.clone())
        .oneshot(authed_get(uri, sid))
        .await
        .unwrap()
        .status()
}

async fn get_plain(state: &Arc<WebState>, uri: &str) -> StatusCode {
    handlers::router(state.clone())
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

/// 持续施压，直到这个会话真的被拒为止。
///
/// 为什么不「抽一次干就断言」：令牌最低只降到 0，而桶每秒补 20 个 —— 抽干之后
/// 只要隔了 50ms 就会补回 1 个，请求又通过了。测试机并行跑别的用例时这点延迟
/// 轻松就有，于是断言时红时绿，而限流本身完全正常。
///
/// 循环施压反而更贴近要防的场景：真实滥用是**持续**的，不是打一下就跑。
/// 这里每轮抽干再探一次，一旦拒了就停；20 轮仍不拒才说明限流没接上。
///
/// `sid` 是完整的 `finbook_sid=xxx` cookie 串，而限流器的键是其中的 token ——
/// 刻意从 cookie 里剥而不是另拼一个：断言「中间件与我用的是同一个键」，
/// 正是这条用例要守的东西。
async fn soak_until_rejected(
    state: &Arc<WebState>,
    sid: &str,
    uri: &str,
) -> axum::response::Response {
    let token = sid.strip_prefix("finbook_sid=").unwrap_or(sid).to_string();
    for round in 0..20 {
        for _ in 0..(RATE_BURST as usize + 5) {
            let _ = state.rate_limiter.take(&token);
        }
        let resp = handlers::router(state.clone())
            .oneshot(authed_get(uri, sid))
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            return resp;
        }
        assert!(
            round < 19,
            "持续施压 20 轮仍未触发限流 —— 限流没挂在 /api/* 上（layer 加错位置就会这样）"
        );
    }
    unreachable!("循环内已断言")
}

/// 额度抽干后必须回 429，而且要说清「等几秒」。
///
/// 断言 `Retry-After` 而不是只看 429：前端拿不到等待时间就只能立刻重试，
/// 于是重试风暴把桶越推越空 —— 用户看到的是「一直卡着不动」。
#[tokio::test]
async fn api_requests_are_throttled_when_the_bucket_is_empty() {
    let (state, _bd, _dir) = test_state();
    let sid = boss_in_b1(&state).await;

    // 先确认正常情况下放行（否则下面的 429 可能是别的原因造成的）
    assert_eq!(
        get(&state, "/api/periods", &sid).await,
        StatusCode::OK,
        "额度未耗尽时不该拦"
    );

    // 「被拒的那个响应」本身就是观测对象。
    //
    // 不能「抽干一次 → 断言下一个请求 429」：令牌最低只降到 0，桶每秒补 20 个，
    // 抽干与断言之间隔了 50ms 就补回 1 个 —— 断言的是自己的时序而不是产品行为，
    // 机器慢一点就绿、快一点就红。soak 每轮重新抽干直到真的被拒，才不依赖时序。
    let resp = soak_until_rejected(&state, &sid, "/api/periods").await;
    let retry = resp
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .expect("429 必须带可解析的 Retry-After");
    assert!(retry >= 1, "等待时间应是正数秒");
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        v["error"].as_str().unwrap_or("").contains("频繁"),
        "429 的文案要让人看懂是「太快了」，实际：{v}"
    );
}

/// 静态资源不占配额：首页一次要下二十几个 JS/CSS，算进去等于刷新先花掉大半预算。
#[tokio::test]
async fn static_assets_do_not_spend_the_quota() {
    let (state, _bd, _dir) = test_state();
    let sid = boss_in_b1(&state).await;

    // 必须打满一个桶以上：只打 60 个（不到 RATE_BURST）时，即使静态资源真的
    // 在扣令牌，下面那句也照样绿 —— 测试看着在守，其实没守。
    for _ in 0..((RATE_BURST as usize) + 30) {
        let st = get_plain(&state, "/app.js").await;
        assert_ne!(st, StatusCode::TOO_MANY_REQUESTS, "静态资源不该被限流拦住");
    }
    assert_eq!(
        get(&state, "/api/periods", &sid).await,
        StatusCode::OK,
        "刷静态资源不该把 API 额度花掉"
    );
}

/// 健康探针豁免：监控每几秒一次，被限流会让编排误判成宕机。
#[tokio::test]
async fn health_probes_are_never_throttled() {
    let (state, _bd, _dir) = test_state();
    for _ in 0..((RATE_BURST as usize) * 2) {
        assert_eq!(
            get_plain(&state, "/api/health").await,
            StatusCode::OK,
            "健康探针不该被限流"
        );
    }
}

/// 一个人刷爆自己那份额度，不该牵连同事。
///
/// 这条用例守的是「按会话而不是按 IP」这个决定：如果哪天改成按 IP，
/// 同一出口下所有人共用一个桶，同事的正常操作会被别人的脚本连坐。
#[tokio::test]
async fn one_noisy_session_does_not_throttle_others() {
    let (state, _bd, _dir) = test_state();
    let noisy = boss_in_b1(&state).await;
    let _ = soak_until_rejected(&state, &noisy, "/api/periods").await;

    // 另一个会话（重新登录拿到新 token）必须照常能用
    let other = boss_in_b1(&state).await;
    assert_eq!(
        get(&state, "/api/periods", &other).await,
        StatusCode::OK,
        "别人刷爆额度不该殃及我"
    );
}
