//! 凭证校验
//!
//! 财务软件的价值一半在这里：把不合规的凭证挡在账外。
//! 校验返回 `Issues`——收集全部问题一次性反馈，而不是遇到第一个就弹窗打断录入。

use rust_decimal::Decimal;

use crate::account::BookOptions;
use crate::account::{Account, AuxKind, Chart};
use crate::error::Issues;
use crate::money::Money;
use crate::period::Period;
use crate::voucher::{Voucher, VoucherStatus};

/// 校验上下文
pub struct ValidateCtx<'a> {
    pub chart: &'a Chart,
    pub opts: &'a BookOptions,
    /// 已结账的最大期间（该期间及之前不允许再动）
    pub closed_upto: Option<Period>,
    /// 是否强制要求填写摘要
    pub require_summary: bool,
}

impl<'a> ValidateCtx<'a> {
    pub fn new(chart: &'a Chart, opts: &'a BookOptions, closed_upto: Option<Period>) -> Self {
        Self {
            chart,
            opts,
            closed_upto,
            require_summary: true,
        }
    }
}

/// 完整校验一张凭证（保存 / 审核 / 记账 共用）
///
/// = [`validate_for_save`] 的全部严格项，外加空分录行的软提示。
pub fn validate_voucher(v: &Voucher, ctx: &ValidateCtx) -> Issues {
    let mut iss = validate_for_save(v, ctx);
    if !iss.is_empty() {
        // 已经有硬错误时不再提示空行，避免噪声盖住真正的问题
        return iss;
    }
    let blanks = v.blank_lines();
    if !blanks.is_empty() && v.entries.len() > 2 {
        // 允许末尾留一个空行方便继续录入，其他空行提示
        let real = blanks
            .iter()
            .filter(|&&l| l as usize != v.entries.len())
            .count();
        if real > 0 {
            iss.push(format!(
                "存在 {real} 条借贷均为空的分录行，保存时会自动忽略"
            ));
        }
    }
    iss
}

/// 落库前的**强校验**：任何一条不通过都不允许写进数据库。
///
/// 与 [`validate_voucher`] 的区别是不含"空行提示"这类软提示，因此可以放心地
/// 作为持久化层的最后一道防线——界面可以漏检，数据库不能再放进一张烂凭证。
pub fn validate_for_save(v: &Voucher, ctx: &ValidateCtx) -> Issues {
    let mut iss = Issues::new();

    // 0) 金额/数量量级上限：rust_decimal 的加、乘溢出会直接 panic，
    //    必须早于 balanced()/合计等任何运算，拦住极端输入。
    let max_money = Money::parse("999999999999999.99").unwrap_or(Money::ZERO);
    let max_qty = Money::parse("999999999.999999").unwrap_or(Money::ZERO);
    let max_price = Money::parse("999999999.99").unwrap_or(Money::ZERO);
    let mut over_limit = false;
    for e in &v.entries {
        if e.debit.abs() > max_money || e.credit.abs() > max_money {
            over_limit = true;
        }
        if e.qty.map(|q| q.abs() > max_qty).unwrap_or(false)
            || e.price.map(|p| p.abs() > max_price).unwrap_or(false)
        {
            over_limit = true;
        }
    }
    if over_limit {
        iss.push(format!(
            "金额或数量超出系统上限（金额最大 {}，数量/单价最大 999,999,999）",
            max_money.fmt_money()
        ));
        return iss;
    }

    // 1. 期间锁定
    if let Some(upto) = ctx.closed_upto {
        if v.period <= upto {
            iss.push(format!(
                "{} 及以前期间已结账，不能再新增或修改凭证（当前凭证期间 {}）",
                upto.label(),
                v.period.label()
            ));
        }
    }

    // 2. 日期与期间一致
    if Period::from_date(v.date) != v.period {
        iss.push(format!(
            "凭证日期 {} 与所属期间 {} 不一致",
            v.date.format("%Y-%m-%d"),
            v.period.label()
        ));
    }

    // 3. 至少有两条有效分录
    if v.effective_lines() < 2 {
        iss.push("一张凭证至少需要两条有效分录（借贷各至少一笔）");
        return iss; // 后面逐行校验意义不大，提前返回
    }

    // 4. 借贷平衡
    if !v.balanced() {
        iss.push(format!(
            "借贷不平衡：借方合计 {}，贷方合计 {}，差额 {}",
            v.debit_total().fmt_money(),
            v.credit_total().fmt_money(),
            v.diff().fmt_money()
        ));
    }

    // 5. 存在借方与贷方
    if v.debit_total().is_zero() || v.credit_total().is_zero() {
        iss.push("凭证必须同时存在借方与贷方金额");
    }

    // 6. 逐行校验
    for e in &v.entries {
        if e.is_blank() {
            continue;
        }
        validate_entry(&e.account_code, e, ctx, &mut iss);
    }

    iss
}

/// 校验单行分录
pub fn validate_entry(code: &str, e: &crate::voucher::Entry, ctx: &ValidateCtx, iss: &mut Issues) {
    let line = e.line;

    // 借贷不能同时有值
    if e.both_sides() {
        iss.push(format!(
            "第 {line} 行借贷双方同时有金额（{} / {}），同一行只能记一方",
            e.debit.fmt_money(),
            e.credit.fmt_money()
        ));
    }
    if e.debit.is_negative() || e.credit.is_negative() {
        iss.push(format!("第 {line} 行金额不能为负数"));
    }

    // 科目必须存在
    let acct: &Account = match ctx.chart.get(code) {
        Some(a) => a,
        None => {
            iss.push(format!("第 {line} 行科目 {code} 不存在"));
            return;
        }
    };

    if acct.disabled {
        iss.push(format!(
            "第 {line} 行科目 {} {} 已停用",
            acct.code, acct.name
        ));
    }

    // 必须末级
    if !ctx.chart.is_leaf(code) {
        iss.push(format!(
            "第 {line} 行科目 {} {} 是非末级科目，不能记账",
            acct.code, acct.name
        ));
    }

    // 摘要
    if ctx.require_summary && e.summary.trim().is_empty() {
        iss.push(format!("第 {line} 行摘要不能为空"));
    }

    // 辅助核算必填（**部门除外**，理由见下）
    for k in acct.aux.list() {
        // 部门是「可选维度」，不强制填写：
        //
        // ① 小微公司普遍不分部门，强制填等于「没有部门档案就一行费用都记不了」；
        // ② 系统自动生成的凭证（成本分摊、制造费用结转、财务费用计提、跌价准备）
        //    拿不到「人选部门」这个信息，强制填会把它们全挡在保存之外——实测给
        //    660201 挂了部门后，landed cost 分摊直接报「第 2 行科目 660201
        //    核算部门，必须填写部门」，整条链路断掉；
        // ③ 缺部门时的口径明确是「全公司」：报表合计包含这条分录，部门数据范围
        //    也不因它挡人（`DataScope::allows_dept("")` 恒真，`can_see_voucher`
        //    对没有部门标签的分录放行）。
        //
        // 填了就能按部门出利润表／做部门费用分析，不填就是全公司口径。
        if k == AuxKind::Dept {
            continue;
        }
        if e.aux.get(k).map(|s| s.trim().is_empty()).unwrap_or(true) {
            iss.push(format!(
                "第 {line} 行科目 {} 核算{}，必须填写{}",
                acct.code,
                k.label(),
                k.label()
            ));
        }
    }

    // 数量核算
    if acct.has_qty {
        if e.qty.is_none() || e.qty.map(|q| q.is_zero()).unwrap_or(true) {
            iss.push(format!(
                "第 {line} 行科目 {} 核算数量，必须填写数量",
                acct.code
            ));
        }
        // 数量**只填绝对值**，方向由借贷方决定：借方=入库，贷方=出库。
        //
        // 曾经没有这条约定，于是同一个系统里三种写法并存：系统自己的业务凭证写
        // 「贷方 + 正数」，老账套里有「贷方 + 负数」，用户凭直觉又爱填负数。
        // 而余额表早先按 `qty.is_positive()` 判方向，把"贷方正数"当成了入库，
        // 结存数量直接翻倍（金额是对的，所以极难发现）。
        //
        // 现在口径定死：数量是物理件数，永远为正；方向看这一行记在借方还是贷方。
        // 负数只作兼容保留（老账套已落库的历史凭证），但录新凭证时提示一句。
        if let Some(q) = e.qty {
            if q.is_negative() {
                iss.warn(format!(
                    "第 {line} 行数量填了负数 {}。数量的方向由借贷方决定（借方=入库、贷方=出库），\
                     请填正数；负数只用于兼容老账套的历史凭证",
                    q.fmt_money()
                ));
            }
        }
        // 数量 × 单价 vs 金额：**只提醒，不拦截**
        //
        // 抹零、取整、抹去角分、整单折扣，都会让"数量×单价"和实付金额差几块钱，
        // 甚至差几十块。这是真实的商业事实——发票按 12,345.67 开，实付 12,300，
        // 差 45.67 是谈好的。若当成错误拦截，等于逼用户去篡改数量或单价迎合公式，
        // 那才是把账做假了。
        //
        // 所以这里只做**提醒**：差额大于 1 分就提示一句，用户看一眼确认是抹零就过了。
        // 真正该拦的是"数量或单价压根没填"，那是上面那条硬错误。
        //
        // 用 `q.abs()` 而不是 `q`：数量是件数、方向由借贷方给，若拿带符号的负数
        // 去乘，一张正常的出库行会算出"数量×单价 = -1000，与金额 1000 相差 -2000"
        // 这种纯属自己制造出来的提醒，用户只会以为软件坏了。
        if let (Some(q), Some(p)) = (e.qty, e.price) {
            let expect = (q.abs() * p.inner()).round2();
            let actual = e.amount();
            let diff = (expect - actual).round2();
            if diff.abs() > Money::parse("0.01").unwrap() {
                iss.warn(format!(
                    "第 {line} 行数量 × 单价 = {}，与金额 {} 相差 {}（抹零/取整可忽略）",
                    expect.fmt_money(),
                    actual.fmt_money(),
                    diff.fmt_money()
                ));
            }
        }
    }

    // 外币核算
    if let Some(cur) = &acct.currency {
        if e.currency.as_deref().unwrap_or("") != cur && e.amount_for.is_none() {
            iss.push(format!(
                "第 {line} 行科目 {} 核算外币 {}，必须填写原币金额与汇率",
                acct.code, cur
            ));
        }
        if e.rate.map(|r| r <= Decimal::ZERO).unwrap_or(false) {
            iss.push(format!("第 {line} 行汇率必须大于 0"));
        }
        if let (Some(af), Some(rate)) = (e.amount_for, e.rate) {
            let expect = af * rate;
            let actual = e.amount();
            if (expect - actual).abs() > Money::parse("0.01").unwrap() {
                iss.push(format!(
                    "第 {line} 行原币 {} × 汇率 = {}，与金额 {} 不符",
                    af.fmt_money(),
                    expect.fmt_money(),
                    actual.fmt_money()
                ));
            }
        }
    }

    // 现金/银行科目的现金流量项目
    if ctx.opts.enable_foreign && false {
        // 占位：外币分账制下的额外校验
    }
    if (acct.is_cash || acct.is_bank) && e.aux.get(AuxKind::CashFlow).is_none() {
        // 只在科目默认指定了现金流量项目时才强制；否则由用户事后指定，这里仅软提示
        if acct.cash_flow_item.is_some() {
            // 有默认值，不强制
        }
    }

    // 银行存款/现金的贷方余额，这里**故意不判**。
    //
    // 单张凭证看不到"这张之前账户上还有多少钱"，任何只看本行的判据都会把
    // 正常的付款（比如付货款、付房租）全部报成"可能出现负数余额"——
    // 一按保存就弹两条提醒，用户很快就会学会无视提醒，那比不提醒更糟。
    //
    // 真正的判断在 `cash_overdraft`：由 `vouchers::save` 先取该户此前余额
    // （`BalanceSnapshot::prior_balance`）再算"余额 + 本张净额"，只有真的会
    // 变负才提醒。同一件事只在一处判，避免两套口径互相打架。
}

/// 记账前校验（无审核环节：未记账凭证核对无误后直接记账）
pub fn validate_post(v: &Voucher, _opts: &BookOptions) -> Issues {
    let mut iss = Issues::new();
    if !v.status.can_post() {
        iss.push(format!("凭证当前状态为「{}」，不能记账", v.status.label()));
    }
    // 出纳签字前置的真正把关在 findb::vouchers::post_tx（BookOptions::require_cashier，仅现金/银行科目凭证）
    iss
}

/// 反记账前校验
pub fn validate_unpost(v: &Voucher, closed_upto: Option<Period>) -> Issues {
    let mut iss = Issues::new();
    if !v.status.can_unpost() {
        iss.push(format!(
            "凭证当前状态为「{}」，不能反记账",
            v.status.label()
        ));
    }
    if let Some(upto) = closed_upto {
        if v.period <= upto {
            iss.push(format!("{} 及以前期间已结账，请先反结账", upto.label()));
        }
    }
    iss
}

/// 删除前校验（未记账凭证可删；已记账需先反记账）
pub fn validate_delete(v: &Voucher, closed_upto: Option<Period>) -> Issues {
    let mut iss = Issues::new();
    if !v.status.can_delete() {
        iss.push(format!("凭证已{}，不能删除，请先反记账", v.status.label()));
    }
    if let Some(upto) = closed_upto {
        if v.period <= upto {
            iss.push(format!("{} 及以前期间已结账，不能删除凭证", upto.label()));
        }
    }
    iss
}

/// 作废/恢复校验
pub fn validate_void(v: &Voucher) -> Issues {
    let mut iss = Issues::new();
    if v.status == VoucherStatus::Posted {
        iss.push("已记账的凭证不能作废，请先反记账");
    }
    iss
}

/// 银行存款/现金科目的**透支**检查（带历史余额）
///
/// [`validate_for_save`] 只能看单张凭证，判不出"这张凭证之前账户上还有多少钱"。
/// 这个函数由仓储层在保存时调用，把该明细科目**已落库的期末余额**（同期间、
/// 已记账凭证，不含本张）与本张凭证的净额加起来，若为负就是透支。
///
/// 判据刻意宽松，只拦得住"真会变成负数"的情形：
/// - 只查 `is_bank` / `is_cash` 且**有余额余额方向为借方**（资产类）的科目；
/// - `prior + net >= 0` 一律放行 —— 手续费先付后补、月内周转都很常见；
/// - 只报**硬错误**（`Issues::push`）在"余额明确变负"时，其余为提醒。
///
/// 为什么默认只提醒不拦截：银行手续费、利息、代扣款可能先发生、后补款；老账套
/// 补录期初也可能一时为负。拦死会让人无法录账，而提醒足够让会计回头核对。
/// 若账套参数 `strict_cash` 打开，则把提醒升级为错误（见 `fincore::BookOptions`）。
pub fn cash_overdraft(
    v: &Voucher,
    prior: &std::collections::HashMap<String, Money>,
    strict: bool,
) -> Issues {
    let mut iss = Issues::new();
    // 只对本张凭证涉及的银行/现金明细科目算一次净额
    let mut net: std::collections::HashMap<&str, Money> = std::collections::HashMap::new();
    for e in &v.entries {
        if e.is_blank() {
            continue;
        }
        let n = net.entry(e.account_code.as_str()).or_insert(Money::ZERO);
        *n = *n + e.debit - e.credit;
    }
    // 稳定顺序：HashMap 迭代顺序随机，报错文案会忽左忽右
    let mut codes: Vec<&&str> = net.keys().collect();
    codes.sort();
    for code in codes {
        // 只看调用方点名的科目。`prior` 里装的是"本张凭证涉及且确实是银行/现金"
        // 的那几个明细科目（见仓储层 `vouchers::save_on` 的候选过滤）；不在里面的
        // 科目（实收资本 4001、应付账款 2202 之类）虽然也可能出现"贷方大于借方"，
        // 但那是正常记账方向，跟"账户被花成负数"毫无关系。
        //
        // 这里曾经漏了这道，空账套录第一张「借 1001 / 贷 4001」凭证就会报
        // 「科目 4001 本张凭证净付出 50.00 … 会变成 -50.00」——把实收资本当成
        // 被透支的银行户，会计看了只会怀疑系统坏了。
        if !prior.contains_key(*code) {
            continue;
        }
        let delta = net[*code];
        if !delta.is_negative() {
            continue;
        }
        let before = prior.get(*code).copied().unwrap_or(Money::ZERO);
        let after = before + delta;
        if after.is_negative() {
            let msg = format!(
                "科目 {code} 本张凭证净付出 {}，加上此前余额 {} 会变成 {}。\
                 银行/现金账户不会有负数余额，多半是漏记一笔收款，或这笔支出应记到别的账户",
                delta.abs().fmt_money(),
                before.fmt_money(),
                after.fmt_money()
            );
            if strict {
                iss.push(msg);
            } else {
                iss.warn(msg);
            }
        }
    }
    iss
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{Account, AcctCategory, AuxMask, CodeScheme};
    use crate::voucher::Entry;

    fn chart() -> Chart {
        let mut c = Chart::new(CodeScheme::default());
        c.insert(Account::new("1001", "库存现金", AcctCategory::Asset));
        c.insert(Account::new("1002", "银行存款", AcctCategory::Asset));
        c.insert(Account::new("100201", "工行基本户", AcctCategory::Asset));
        let mut ar = Account::new("1122", "应收账款", AcctCategory::Asset);
        ar.aux = AuxMask::NONE.with(AuxKind::Customer);
        c.insert(ar);
        let mut rev = Account::new("6001", "主营业务收入", AcctCategory::Income);
        rev.aux = AuxMask::NONE;
        c.insert(rev);
        c
    }

    fn opts() -> BookOptions {
        BookOptions::default()
    }

    fn base_voucher() -> Voucher {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 1, 15).unwrap();
        let mut v = Voucher::new(Period::new(2026, 1).unwrap(), d, "记", 1);
        v.prepared_by = "张三".to_string();
        v.push_entry(Entry {
            debit: Money::parse("1130").unwrap(),
            ..Entry::new(1, "1001", "销售收款")
        });
        v.push_entry(Entry {
            credit: Money::parse("1130").unwrap(),
            ..Entry::new(2, "6001", "销售收款")
        });
        v
    }

    #[test]
    fn ok_voucher() {
        let c = chart();
        let o = opts();
        let ctx = ValidateCtx::new(&c, &o, None);
        let v = base_voucher();
        let iss = validate_voucher(&v, &ctx);
        assert!(iss.is_empty(), "{:?}", iss.iter().collect::<Vec<_>>());
    }

    #[test]
    fn unbalanced_detected() {
        let c = chart();
        let o = opts();
        let ctx = ValidateCtx::new(&c, &o, None);
        let mut v = base_voucher();
        v.entries[1].credit = Money::parse("1000").unwrap();
        let iss = validate_voucher(&v, &ctx);
        assert!(iss.iter().any(|s| s.contains("借贷不平衡")));
    }

    /// 量化口径必须与落库一致：借 100.015 / 贷 100.010 的原始差额 0.005
    /// 会被旧的 `diff().round2()` 容差放过，但入库逐行 round2 后变成
    /// 100.02 / 100.01，账套里就多出一张不平的凭证。
    #[test]
    fn quantization_mismatch_detected() {
        let c = chart();
        let o = opts();
        let ctx = ValidateCtx::new(&c, &o, None);
        let mut v = base_voucher();
        v.entries[0].debit = Money::parse("100.015").unwrap();
        v.entries[1].credit = Money::parse("100.010").unwrap();
        let iss = validate_voucher(&v, &ctx);
        assert!(
            iss.iter().any(|s| s.contains("借贷不平衡")),
            "{:?}",
            iss.iter().collect::<Vec<_>>()
        );
    }

    #[test]
    fn non_leaf_detected() {
        let c = chart();
        let o = opts();
        let ctx = ValidateCtx::new(&c, &o, None);
        let mut v = base_voucher();
        v.entries[1].account_code = "1002".into();
        let iss = validate_voucher(&v, &ctx);
        assert!(iss.iter().any(|s| s.contains("非末级")));
    }

    #[test]
    fn aux_required() {
        let c = chart();
        let o = opts();
        let ctx = ValidateCtx::new(&c, &o, None);
        let mut v = base_voucher();
        v.entries[0].account_code = "1122".into();
        let iss = validate_voucher(&v, &ctx);
        assert!(iss.iter().any(|s| s.contains("客户")));
    }

    /// 部门是「可选维度」：不填不该拦人，其它维度照旧必填。
    ///
    /// 强制填部门会把两类分录全部挡死：小微公司压根没有部门档案；系统自动生成的
    /// 凭证（成本分摊、制造费用结转、财务费用计提）拿不到「人选部门」。实测给
    /// 660201 挂了部门后，landed cost 分摊直接报「必须填写部门」，整条链路断掉。
    /// 没填部门的分录按「全公司／未分配」处理（见 `dim_profit` 的未分配行）。
    #[test]
    fn dept_aux_is_optional() {
        let mut c = chart();
        let mut exp = Account::new("660201", "工资", AcctCategory::Expense);
        exp.aux = AuxMask::NONE.with(AuxKind::Dept);
        c.insert(exp);

        let o = opts();
        let ctx = ValidateCtx::new(&c, &o, None);
        let mut v = base_voucher();
        v.entries[0].account_code = "660201".into();
        v.entries[0].summary = "工资".into();
        let iss = validate_voucher(&v, &ctx);
        assert!(
            !iss.iter().any(|s| s.contains("部门")),
            "部门不该被当成必填：{iss:?}"
        );

        // 其它维度仍然必填（客户没填要报）
        let mut v = base_voucher();
        v.entries[0].account_code = "1122".into();
        let iss = validate_voucher(&v, &ctx);
        assert!(iss.iter().any(|s| s.contains("客户")), "{iss:?}");
    }

    #[test]
    fn closed_period_blocks() {
        let c = chart();
        let o = opts();
        let ctx = ValidateCtx::new(&c, &o, Some(Period::new(2026, 1).unwrap()));
        let v = base_voucher();
        let iss = validate_voucher(&v, &ctx);
        assert!(iss.iter().any(|s| s.contains("已结账")));
    }

    #[test]
    fn date_period_mismatch() {
        let c = chart();
        let o = opts();
        let ctx = ValidateCtx::new(&c, &o, None);
        let mut v = base_voucher();
        v.date = chrono::NaiveDate::from_ymd_opt(2026, 2, 3).unwrap();
        let iss = validate_voucher(&v, &ctx);
        assert!(iss.iter().any(|s| s.contains("不一致")));
    }

    /// 透支判定：此前余额 5000、本张再付 8000 → 会变成 -3000，必须报出来
    ///
    /// 这条逻辑之所以单独放在引擎里（而不是凭单校验里），是因为它需要
    /// 「此前余额」这个落库才有的前提，凭单校验单看一张凭证是不知道的。
    #[test]
    fn overdraft_is_reported_when_prior_balance_is_short() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 1, 20).unwrap();
        let mut v = Voucher::new(Period::new(2026, 1).unwrap(), d, "记", 3);
        v.push_entry(Entry {
            debit: Money::parse("8000").unwrap(),
            ..Entry::new(1, "6001", "付房租")
        });
        v.push_entry(Entry {
            credit: Money::parse("8000").unwrap(),
            ..Entry::new(2, "100201", "付房租")
        });
        let mut prior = std::collections::HashMap::new();
        prior.insert("100201".to_string(), Money::parse("5000").unwrap());

        let iss = cash_overdraft(&v, &prior, false);
        assert!(
            iss.warnings().any(|s| s.contains("负数余额")),
            "余额不足必须提示：{:?}",
            iss.warnings().collect::<Vec<_>>()
        );
        assert!(iss.is_empty(), "默认只提醒不拦");
        assert_eq!(iss.warn_len(), 1, "应有一条提醒");

        // strict：同一份数据变成硬错误
        let hard = cash_overdraft(&v, &prior, true);
        assert!(
            hard.iter().any(|s| s.contains("负数余额")),
            "强控时同一条要进错误列表：{:?}",
            hard.iter().collect::<Vec<_>>()
        );
        assert!(!hard.is_empty(), "强控模式下必须拦住");
    }

    /// 不是银行/现金的科目一律不判透支：实收资本、应付账款「贷方大于借方」是正常方向
    ///
    /// 空账套录第一张「借 1001 / 贷 4001」凭证时曾报「科目 4001 … 会变成 -50.00」，
    /// 把实收资本当成被透支的银行户。仓储层只把真正的 bank/cash 科目传进 `prior`，
    /// 引擎必须照这份名单来，不能自己按净额正负去猜。
    #[test]
    fn non_cash_credit_is_not_reported_as_overdraft() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 1, 20).unwrap();
        let mut v = Voucher::new(Period::new(2026, 1).unwrap(), d, "记", 5);
        v.push_entry(Entry {
            debit: Money::parse("50").unwrap(),
            ..Entry::new(1, "1001", "投入资本")
        });
        v.push_entry(Entry {
            credit: Money::parse("50").unwrap(),
            ..Entry::new(2, "4001", "投入资本")
        });
        let mut prior = std::collections::HashMap::new();
        prior.insert("1001".to_string(), Money::ZERO);

        let iss = cash_overdraft(&v, &prior, true);
        assert!(
            iss.all().is_empty(),
            "实收资本贷方不该被当成透支：{:?}",
            iss.all()
        );
    }

    /// 余额够时不能误报：此前 50000、本次付 8000，还剩 42000
    #[test]
    fn no_overdraft_when_prior_balance_is_enough() {
        let d = chrono::NaiveDate::from_ymd_opt(2026, 1, 20).unwrap();
        let mut v = Voucher::new(Period::new(2026, 1).unwrap(), d, "记", 4);
        v.push_entry(Entry {
            debit: Money::parse("8000").unwrap(),
            ..Entry::new(1, "6001", "付房租")
        });
        v.push_entry(Entry {
            credit: Money::parse("8000").unwrap(),
            ..Entry::new(2, "100201", "付房租")
        });
        let mut prior = std::collections::HashMap::new();
        prior.insert("100201".to_string(), Money::parse("50000").unwrap());

        let iss = cash_overdraft(&v, &prior, false);
        assert!(
            iss.all().is_empty(),
            "余额够不该有任何提示：{:?}",
            iss.all()
        );
    }
}
