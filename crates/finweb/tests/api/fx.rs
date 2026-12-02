//! 期末调汇（外币重估）Web 接口用例。
//!
//! 这条链在桌面端已经跑了很久，Web 端是 v1.8.143 才补的入口 —— 所以这里不只验
//! 「接口能通」，还要验三件只有真跑一遍才知道对不对的事：
//!   1. 汇率维护是覆盖写（同期间同币种改一次不会变成两行）；
//!   2. 试算差额的方向对（原币 × 新汇率 − 账面本位币）；
//!   3. 生成的凭证**不影响试算**（它是草稿）—— 否则重复点「生成」会把上次的
//!      调汇结果当成基数再调一次，汇兑损益越滚越大。

use super::*;

/// 建一个带币种的科目；返回科目编码。
async fn usd_account(state: &std::sync::Arc<WebState>, sid: &str, code: &str) -> String {
    let resp = handlers::router(state.clone())
        .oneshot(authed_post(
            "/api/accounts",
            sid,
            serde_json::json!({
                "account": {
                    "code": code, "name": "美元户", "category": "asset", "dir": "debit",
                    "aux": 0, "unit": null, "currency": "USD", "has_qty": false,
                    "is_cash": false, "is_bank": false, "cash_flow_item": null,
                    "bs_item": null, "pl_item": null, "disabled": false, "memo": ""
                },
                "aux_kinds": []
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "建美元科目应成功");
    code.to_string()
}

/// 记一张外币凭证：借外币科目（原币 100 × 7.20 = 720），贷记人民币科目。
async fn foreign_voucher(state: &std::sync::Arc<WebState>, sid: &str, acct: &str, no: i32) {
    let resp = handlers::router(state.clone())
        .oneshot(authed_post(
            "/api/vouchers",
            sid,
            serde_json::json!({
                "id": 0, "period": 202601, "date": "2026-01-18", "word": "记",
                "no": no, "attachments": 0, "memo": "外币收款",
                "entries": [
                    {
                        "line": 1, "account_code": acct, "summary": "美元收款",
                        "debit": "720", "credit": "0",
                        "currency": "USD", "rate": "7.2", "amount_for": "100"
                    },
                    { "line": 2, "account_code": "2001", "summary": "借款", "debit": "0", "credit": "720" }
                ]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "外币凭证应可保存");
    let id = serde_json::from_str::<serde_json::Value>(&body_string(resp).await).unwrap()["id"]
        .as_i64()
        .unwrap();
    // 调汇只取已记账分录（H-3 口径），不记账就什么都不算
    let resp = handlers::router(state.clone())
        .oneshot(authed_post(
            &format!("/api/vouchers/{id}/post"),
            sid,
            serde_json::json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "记账应成功");
}

#[tokio::test]
async fn fx_rate_get_save_and_overwrite() {
    let (state, _bd, _dir) = test_state();
    let sid = boss_in_b1(&state).await;

    // 一开始什么都没有
    let resp = handlers::router(state.clone())
        .oneshot(authed_get("/api/fx?period=202601", &sid))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let d: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(d["rates"].as_array().unwrap().len(), 0, "初始无汇率");

    // 存一条，再存同币种不同汇率 —— 必须是覆盖，不是两条
    for rate in ["7.18", "7.20"] {
        let resp = handlers::router(state.clone())
            .oneshot(authed_post(
                "/api/fx/rates",
                &sid,
                serde_json::json!({ "period": "202601", "currency": "usd", "rate": rate }),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "存汇率应成功：{rate}");
    }
    let resp = handlers::router(state.clone())
        .oneshot(authed_get("/api/fx?period=202601", &sid))
        .await
        .unwrap();
    let d: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let rates = d["rates"].as_array().unwrap();
    assert_eq!(rates.len(), 1, "同期间同币种只能有一条汇率");
    assert_eq!(
        rates[0]["currency"],
        serde_json::json!("USD"),
        "币种统一转大写"
    );
    assert_eq!(
        rates[0]["rate"],
        serde_json::json!("7.20"),
        "后存的覆盖前面的"
    );

    // 删掉
    let resp = handlers::router(state.clone())
        .oneshot(authed_delete("/api/fx/rates/202601/USD", &sid))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "删汇率应成功");
    let resp = handlers::router(state.clone())
        .oneshot(authed_get("/api/fx?period=202601", &sid))
        .await
        .unwrap();
    let d: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(d["rates"].as_array().unwrap().len(), 0, "删完应为空");
}

#[tokio::test]
async fn fx_revaluation_line_and_voucher() {
    let (state, _bd, _dir) = test_state();
    let sid = boss_in_b1(&state).await;
    let acct = usd_account(&state, &sid, "8888").await;
    foreign_voucher(&state, &sid, &acct, 1).await;

    // 先看「缺汇率」提示：有外币业务但没维护汇率
    let resp = handlers::router(state.clone())
        .oneshot(authed_get("/api/fx?period=202601", &sid))
        .await
        .unwrap();
    let d: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert!(
        d["missing"].as_array().unwrap().iter().any(|x| x == "USD"),
        "没维护汇率应提示缺 USD：{d}"
    );
    assert_eq!(
        d["total_abs"],
        serde_json::json!("0.00"),
        "没汇率时不算差额"
    );

    // 维护期末汇率 7.30：原币 100 → 重述 730，账面 720，差额 +10（调增）
    let resp = handlers::router(state.clone())
        .oneshot(authed_post(
            "/api/fx/rates",
            &sid,
            serde_json::json!({ "period": "202601", "currency": "USD", "rate": "7.30" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = handlers::router(state.clone())
        .oneshot(authed_get("/api/fx?period=202601", &sid))
        .await
        .unwrap();
    let d: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let lines = d["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "应有一条调汇差额：{d}");
    assert_eq!(lines[0]["currency"], serde_json::json!("USD"));
    assert_eq!(lines[0]["foreign"], serde_json::json!("100.00"), "原币余额");
    assert_eq!(lines[0]["book"], serde_json::json!("720.00"), "账面本位币");
    assert_eq!(
        lines[0]["restated"],
        serde_json::json!("730.00"),
        "重述后本位币"
    );
    assert_eq!(lines[0]["diff"], serde_json::json!("10.00"), "差额应 +10");
    assert_eq!(d["total_abs"], serde_json::json!("10.00"));

    // 生成调汇凭证
    let resp = handlers::router(state.clone())
        .oneshot(authed_post(
            "/api/fx/adjust",
            &sid,
            serde_json::json!({ "period": "202601" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let r: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    let vid = r["voucher_id"].as_i64().expect("应生成凭证");
    assert!(
        r["hint"].as_str().unwrap_or("").contains("草稿"),
        "应提示凭证是草稿：{r}"
    );

    // 凭证内容：借外币科目 10（调增资产），贷 660304 汇兑损益 10
    let resp = handlers::router(state.clone())
        .oneshot(authed_get(&format!("/api/vouchers/{vid}"), &sid))
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(v["status"], serde_json::json!("draft"), "调汇凭证应是草稿");
    let entries = v["entries"].as_array().unwrap();
    let gain = entries
        .iter()
        .find(|e| e["account_code"] == "660304")
        .expect("应有汇兑损益分录");
    assert_eq!(gain["credit"], serde_json::json!("10.00"), "贷汇兑损益 10");

    // 关键回归：凭证还是草稿，再试算差额必须**原样不动**（+10），
    // 不能因为多了一张草稿凭证就把自己上次的输出当基数再调一次。
    let resp = handlers::router(state.clone())
        .oneshot(authed_get("/api/fx?period=202601", &sid))
        .await
        .unwrap();
    let d: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert_eq!(
        d["total_abs"],
        serde_json::json!("10.00"),
        "草稿调汇凭证不能重复计入试算基数：{d}"
    );
}

#[tokio::test]
async fn fx_adjust_without_rates_reports_no_voucher() {
    let (state, _bd, _dir) = test_state();
    let sid = boss_in_b1(&state).await;
    let acct = usd_account(&state, &sid, "8888").await;
    foreign_voucher(&state, &sid, &acct, 1).await;

    // 没有汇率 → 不生成 0 元凭证，返回 null 并说明原因
    let resp = handlers::router(state.clone())
        .oneshot(authed_post(
            "/api/fx/adjust",
            &sid,
            serde_json::json!({ "period": "202601" }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let r: serde_json::Value = serde_json::from_str(&body_string(resp).await).unwrap();
    assert!(r["voucher_id"].is_null(), "没有差额不该出凭证：{r}");
    assert!(
        r["hint"].as_str().unwrap_or("").contains("未生成"),
        "应说明未生成：{r}"
    );
}
