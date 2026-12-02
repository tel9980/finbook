//! 期末调汇（外币重估）Web 端接口。
//!
//! 这套功能在桌面端（`crates/finui/src/views/automation.rs`）早就有，Web 端一直没有
//! 入口 —— 用网页版的账套根本做不了期末调汇，有外币业务的公司只能换桌面端。
//! 这里把同一批 `findb::automation::fx_*` 函数接出来，口径与桌面端完全一致
//! （费率表 → 试算 → 生成凭证），不另写一套算法。
//!
//! **只做调汇，不做自动转账**：自动转账规则是一整套「取数口径 + 目标科目」的配置
//! 模型，桌面端有专门的编辑器，Web 端照搬会把一个页面撑成半个模块；先把外币这条
//! 最刚性的需求补齐。

use super::*;

/// 期间入参：接受 `202601` 与 `2026-01` 两种写法（前端有时传带横线的）。
fn ym_from(q: &HashMap<String, String>, key: &str) -> Result<fincore::Period, AppError> {
    let raw = q.get(key).map(String::as_str).unwrap_or("").trim();
    if raw.is_empty() {
        return Err(AppError::bad_request(format!(
            "缺少 {key} 参数（期间，形如 202601）"
        )));
    }
    parse_period(raw)
        .ok_or_else(|| AppError::bad_request(format!("期间 {raw} 看不懂，应为 202601 或 2026-01")))
}

/// 汇率维护表 + 试算差额 + 缺汇率币种，一次取全。
///
/// 为什么不拆三个接口：调汇页上一屏要同时看到「我维护了哪些汇率」「按这些汇率
/// 重估出来差多少」「哪些外币还没维护汇率」，三次往返只会让页面出现三段先后
/// 闪烁的中间态。
pub(super) async fn get_fx(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let period = ym_from(&q, "period")?;
    let rates = findb::automation::fx_list(db, period)?;
    let lines = findb::automation::fx_calc(db, period)?;
    let missing = findb::automation::fx_missing(db, period)?;
    let total: Money = lines.iter().map(|l| l.diff).sum();
    Ok(Json(json!({
        "period": period.ymm(),
        "gain_account": findb::automation::FX_GAIN_ACCOUNT,
        "rates": rates.iter().map(|r| json!({
            "currency": r.currency,
            "rate": r.rate.fmt_exact(),
            "rate_text": r.rate.fmt_money(),
        })).collect::<Vec<_>>(),
        "missing": missing,
        "lines": lines.iter().map(|l| json!({
            "account_code": l.account_code,
            "aux_key": l.aux_key,
            "currency": l.currency,
            "foreign": l.foreign.fmt_plain(),
            "book": l.book.fmt_money(),
            "restated": l.restated.fmt_money(),
            "diff": l.diff.fmt_money(),
        })).collect::<Vec<_>>(),
        "total_diff": total.fmt_money(),
        "total_abs": total.abs().fmt_money(),
    })))
}

#[derive(Deserialize)]
pub(super) struct FxRateReq {
    period: String,
    currency: String,
    rate: String,
}

/// 维护一条期末汇率。同一 (期间, 币种) 覆盖写，不产生历史版本 ——
/// 汇率是「期末那一个时点」的数，不是需要留痕的台账。
pub(super) async fn save_fx_rate(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<FxRateReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::CarryForward)?;
    let db = &user.db;
    let period = parse_period(req.period.trim())
        .ok_or_else(|| AppError::bad_request("期间格式应为 YYYYMM"))?;
    let currency = req.currency.trim().to_uppercase();
    if currency.is_empty() {
        return Err(AppError::bad_request("币种不能为空（如 USD / HKD / EUR）"));
    }
    let rate =
        parse_money_checked(&req.rate).map_err(|_| AppError::bad_request("汇率格式不正确"))?;
    findb::automation::fx_set(db, period, &currency, rate)?;
    db.log(
        user.username(),
        "期末",
        "维护汇率",
        &format!("{} {} {}", period.label(), currency, rate.fmt_exact()),
    )?;
    Ok(Json(json!({ "ok": true })))
}

pub(super) async fn delete_fx_rate(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path((ymm, currency)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::CarryForward)?;
    let db = &user.db;
    let period = parse_period(&ymm).ok_or_else(|| AppError::bad_request("期间格式应为 YYYYMM"))?;
    findb::automation::fx_delete(db, period, &currency.to_uppercase())?;
    db.log(
        user.username(),
        "期末",
        "删除汇率",
        &format!("{} {}", period.label(), currency.to_uppercase()),
    )?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub(super) struct FxAdjustReq {
    period: String,
    #[serde(default)]
    date: String,
}

/// 生成期末调汇凭证。
///
/// 与桌面端一致的两条纪律：
/// 1. **没有差额就不出凭证** —— 返回 `voucher_id: null` 而不是一张 0 元凭证；
/// 2. 生成的凭证是**草稿**（`vouchers::save`），要会计看过再记账。调汇影响
///    利润，不能业务点一下就直接进账。
pub(super) async fn post_fx_adjust(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<FxAdjustReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::CarryForward)?;
    let db = &user.db;
    let period = parse_period(req.period.trim())
        .ok_or_else(|| AppError::bad_request("期间格式应为 YYYYMM"))?;
    let date = if req.date.trim().is_empty() {
        period.last_day()
    } else {
        chrono::NaiveDate::parse_from_str(req.date.trim(), "%Y-%m-%d")
            .map_err(|_| AppError::bad_request("日期格式应为 YYYY-MM-DD"))?
    };
    let vid = findb::automation::fx_adjust(
        db,
        period,
        date,
        findb::automation::FX_GAIN_ACCOUNT,
        user.username(),
    )?;
    match vid {
        Some(id) => {
            db.log(
                user.username(),
                "期末",
                "调汇",
                &format!("{} 生成凭证#{}（草稿，需记账）", period.label(), id),
            )?;
            Ok(Json(json!({
                "ok": true,
                "voucher_id": id,
                "hint": "调汇凭证已生成为草稿，请到「凭证」里核对并记账。不记账不会进余额。",
            })))
        }
        None => Ok(Json(json!({
            "ok": true,
            "voucher_id": null,
            "hint": "本期没有需要调汇的差额（或还没维护期末汇率），未生成凭证。",
        }))),
    }
}
