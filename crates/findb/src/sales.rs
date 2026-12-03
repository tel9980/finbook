//! 销售深化：报价单 / 发货 / 收款 / 退货 / 统计 / 执行跟踪 / 信用管理
//!
//! 对标金蝶/用友销售管理。金额一律 TEXT 存储、Rust 侧 Decimal 累加。

use chrono::NaiveDate;
use fincore::{Money, Period};
use rusqlite::OptionalExtension;

use crate::{Db, DbResult};

fn m(s: &str) -> Money {
    Money::parse_or_zero(s)
}

// ===========================================================================
// 销售报价单
// ===========================================================================

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Quotation {
    /// 0 = 新增（客户端可省略）
    #[serde(default)]
    pub id: i64,
    /// 单号：可由服务端按期间自动生成，允许客户端省略
    #[serde(default)]
    pub no: String,
    pub period: Period,
    pub date: NaiveDate,
    pub customer_code: String,
    pub customer_name: String,
    /// 首行物料（保留给老报表/老打印：始终同步 lines 的第一行）
    #[serde(default)]
    pub item_code: String,
    #[serde(default)]
    pub item_name: String,
    #[serde(default)]
    pub qty: Money,
    #[serde(default)]
    pub unit_price: Money,
    pub status: String, // draft / approved / converted / cancelled
    #[serde(default)]
    pub prepared_by: String,
    #[serde(default)]
    pub memo: String,
    /// 规格（首行快照，如 1250*250*3；空 = 不按规格算）
    #[serde(default)]
    pub spec: String,
    /// 计价口径（首行快照，㎡ / 米 / kg；空 = 按库存单位）
    #[serde(default)]
    pub calc_unit: String,
    /// 工艺档（首行快照，硬质氧化 …；空 = 不分档）
    #[serde(default)]
    pub process: String,
    /// 折算后的计价数量快照（首行，93.75 ㎡ 这种）
    #[serde(default)]
    pub calc_qty: String,
    /// 用的是哪一条价（首行，0 = 手填或老单子）
    #[serde(default)]
    pub rule_id: i64,
    // ---- v62：单据级金额与税 ----
    /// 不含税合计（明细为空时 = qty × unit_price）
    #[serde(default)]
    pub total_amount: Money,
    /// 税额合计
    #[serde(default)]
    pub total_tax: Money,
    /// 价税合计（已按 round_mode / round_to 取整）
    #[serde(default)]
    pub total_incl: Money,
    /// 报价有效期（YYYY-MM-DD；空 = 长期有效）
    #[serde(default)]
    pub valid_until: String,
    /// 单据级取整口径（'' / down / round / up；空 = 不取整）
    #[serde(default)]
    pub round_mode: String,
    #[serde(default)]
    pub round_to: Money,
    /// 明细行（v62 起一单多行；为空时按首行单物料老逻辑处理）
    #[serde(default)]
    pub lines: Vec<QuotationLine>,
}

impl Default for Quotation {
    fn default() -> Self {
        Quotation {
            id: 0,
            no: String::new(),
            period: Period::from_ymm(0),
            date: NaiveDate::from_ymd_opt(1970, 1, 1).unwrap(),
            customer_code: String::new(),
            customer_name: String::new(),
            item_code: String::new(),
            item_name: String::new(),
            qty: Money::ZERO,
            unit_price: Money::ZERO,
            status: String::new(),
            prepared_by: String::new(),
            memo: String::new(),
            spec: String::new(),
            calc_unit: String::new(),
            process: String::new(),
            calc_qty: String::new(),
            rule_id: 0,
            total_amount: Money::ZERO,
            total_tax: Money::ZERO,
            total_incl: Money::ZERO,
            valid_until: String::new(),
            round_mode: String::new(),
            round_to: Money::ZERO,
            lines: Vec::new(),
        }
    }
}

/// 报价单明细行（v62）。字段与 `so_line` 对齐，另外带「规格 / 口径 / 工艺 / 取整」，
/// 这样报价单才能把「这个价怎么算出来的」原样留档，转订单时整段带过去。
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct QuotationLine {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub quo_id: i64,
    #[serde(default)]
    pub line_no: i64,
    #[serde(default)]
    pub item_code: String,
    #[serde(default)]
    pub item_name: String,
    #[serde(default)]
    pub spec: String,
    #[serde(default)]
    pub calc_unit: String,
    #[serde(default)]
    pub process: String,
    #[serde(default)]
    pub qty: Money,
    #[serde(default)]
    pub calc_qty: String,
    #[serde(default)]
    pub rule_id: i64,
    #[serde(default)]
    pub unit_price: Money,
    #[serde(default)]
    pub tax_rate: Money,
    #[serde(default)]
    pub tax_incl: bool,
    #[serde(default)]
    pub round_mode: String,
    #[serde(default)]
    pub round_to: Money,
    /// 不含税金额（= qty × unit_price 摊回后 round2）
    #[serde(default)]
    pub amount: Money,
    #[serde(default)]
    pub tax_amount: Money,
    /// 价税合计（行级，已取整）
    #[serde(default)]
    pub total: Money,
    #[serde(default)]
    pub memo: String,
}

fn map_quo(r: &rusqlite::Row) -> rusqlite::Result<Quotation> {
    Ok(Quotation {
        id: r.get(0)?,
        no: r.get(1)?,
        period: Period::from_ymm(r.get(2)?),
        date: NaiveDate::parse_from_str(&r.get::<_, String>(3)?, "%Y-%m-%d")
            .unwrap_or_else(|_| NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()),
        customer_code: r.get(4)?,
        customer_name: r.get(5)?,
        item_code: r.get(6)?,
        item_name: r.get(7)?,
        qty: m(&r.get::<_, String>(8)?),
        unit_price: m(&r.get::<_, String>(9)?),
        status: r.get(10)?,
        prepared_by: r.get(11)?,
        memo: r.get(12)?,
        spec: r.get(13)?,
        calc_unit: r.get(14)?,
        process: r.get(15)?,
        calc_qty: r.get(16)?,
        rule_id: r.get(17)?,
        total_amount: crate::read_money(r, 18)?,
        total_tax: crate::read_money(r, 19)?,
        total_incl: crate::read_money(r, 20)?,
        valid_until: r.get(21)?,
        round_mode: r.get(22)?,
        round_to: crate::read_money(r, 23)?,
        lines: Vec::new(),
    })
}

const Q_COLS: &str = "id,no,period,date,customer_code,customer_name,item_code,item_name,\
     qty,unit_price,status,prepared_by,memo,spec,calc_unit,process,calc_qty,rule_id,\
     total_amount,total_tax,total_incl,valid_until,round_mode,round_to";

const QL_COLS: &str = "id,quo_id,line_no,item_code,item_name,spec,calc_unit,process,qty,\
     calc_qty,rule_id,unit_price,tax_rate,tax_incl,round_mode,round_to,amount,tax_amount,total,memo";

fn map_quo_line(r: &rusqlite::Row) -> rusqlite::Result<QuotationLine> {
    Ok(QuotationLine {
        id: r.get(0)?,
        quo_id: r.get(1)?,
        line_no: r.get(2)?,
        item_code: r.get(3)?,
        item_name: r.get(4)?,
        spec: r.get(5)?,
        calc_unit: r.get(6)?,
        process: r.get(7)?,
        qty: m(&r.get::<_, String>(8)?),
        calc_qty: r.get(9)?,
        rule_id: r.get(10)?,
        unit_price: m(&r.get::<_, String>(11)?),
        tax_rate: m(&r.get::<_, String>(12)?),
        tax_incl: r.get::<_, i64>(13)? != 0,
        round_mode: r.get(14)?,
        round_to: m(&r.get::<_, String>(15)?),
        amount: m(&r.get::<_, String>(16)?),
        tax_amount: m(&r.get::<_, String>(17)?),
        total: m(&r.get::<_, String>(18)?),
        memo: r.get(19)?,
    })
}

/// 读一张报价单的全部明细行（按 line_no）。
pub fn quo_lines(db: &Db, quo_id: i64) -> DbResult<Vec<QuotationLine>> {
    let mut st = db.conn().prepare(&format!(
        "SELECT {QL_COLS} FROM quotation_line WHERE quo_id=?1 ORDER BY line_no, id"
    ))?;
    let rows = st
        .query_map([quo_id], map_quo_line)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// 行级价税分离：与 `processfee::split_tax` 同口径，但这里按「行是否含税」独立算。
///
/// - `incl=false`：`unit_price` 是不含税单价 → `amount = qty×price`，`tax = round2(amount×rate)`
/// - `incl=true` ：`unit_price` 是含税单价   → `total = qty×price`，`tax = round2(total×rate/(1+rate))`，`amount = total − tax`
///
/// 顺序不能反：先除再减会跑出 1 分尾差，发票惯例是税额吸收尾差。
/// 税率一律用小数（13% 填 0.13），上限卡在 1。
///
/// 后端坚决不猜「填 13 是不是 13%」：一旦猜，填 0.13 的人就会被算成 0.13%，
/// 而填 13 的人被算成 1300%，两种错都只差一个数量级、票面上看不出来。
/// 与其静默放大一百倍，不如直接报错让人改。
pub fn check_tax_rate(rate: Money) -> Result<(), fincore::FinError> {
    if rate.is_negative() || rate > Money::ONE {
        return Err(fincore::FinError::msg(format!(
            "税率要填小数（13% 填 0.13），应在 0-1 之间，实际填的是 {}。如果这是百分数，请除以 100",
            rate.fmt_exact()
        )));
    }
    Ok(())
}

fn line_split(qty: Money, price: Money, rate: Money, incl: bool) -> (Money, Money, Money) {
    let gross = (qty * price).round2();
    if rate.is_zero() {
        return (gross, Money::ZERO, gross);
    }
    if incl {
        // 税额 = 含税 × 税率 / (1 + 税率)，再让不含税 = 含税 − 税额 吸收尾差。
        // 不能拿 gross/(1+rate) 当税额（那是「不含税」，写反了税额会变成价）。
        let denom = Money::ONE + rate;
        let tax = (gross * rate)
            .checked_div(denom)
            .map(|x| x.round2())
            .unwrap_or(Money::ZERO);
        let amount = gross - tax;
        (amount, tax, gross)
    } else {
        let amount = gross;
        let tax = (amount * rate).round2();
        (amount, tax, amount + tax)
    }
}

/// 重算并回填一张报价单的合计（不含税 / 税额 / 价税合计），并按单据级取整口径取整。
///
/// 有明细行时按行汇总；没有明细（历史单行单）时按首行 qty×unit_price 兜底
/// （历史单不含税，税额为 0）。
fn quo_recompute_totals(q: &mut Quotation) {
    let (mut amt, mut tax, mut incl) = (Money::ZERO, Money::ZERO, Money::ZERO);
    if q.lines.is_empty() {
        let gross = (q.qty * q.unit_price).round2();
        amt = gross;
        incl = gross;
    } else {
        for l in &q.lines {
            amt += l.amount;
            tax += l.tax_amount;
            incl += l.total;
        }
    }
    if !q.round_mode.trim().is_empty() && !q.round_to.is_zero() {
        let rounded = crate::processfee::apply_round(incl, &q.round_mode, q.round_to);
        // 取整差额并入税额一侧（保证 amount + tax == total 恒等）
        tax += rounded - incl;
        incl = rounded;
    }
    q.total_amount = amt;
    q.total_tax = tax;
    q.total_incl = incl;
}

pub fn quo_next_no(db: &Db, period: Period) -> DbResult<String> {
    let prefix = format!(
        "{}{:04}{:02}",
        crate::doc_prefix(db, "quo", "BJ"),
        period.year(),
        period.month()
    );
    // 索引友好取号 + 撞号顺延（删单后 COUNT 变小会重发已存在的号 → UNIQUE 报错）
    let sep = prefix.len() + 1;
    crate::next_no_by_prefix(db.conn(), "quotation", "no", &prefix, sep, None, |n| {
        format!("{prefix}-{n:03}")
    })
}

pub fn quo_save(db: &Db, q: &mut Quotation) -> DbResult<i64> {
    // 明细行先算好行级金额，再汇总单据合计
    for l in q.lines.iter_mut() {
        check_tax_rate(l.tax_rate)?;
        let (a, t, tot) = line_split(l.qty, l.unit_price, l.tax_rate, l.tax_incl);
        l.amount = a;
        l.tax_amount = t;
        l.total = tot;
    }
    q.lines.sort_by_key(|l| l.line_no);
    for (i, l) in q.lines.iter_mut().enumerate() {
        l.line_no = i as i64 + 1;
    }
    quo_recompute_totals(q);
    // 主表首行快照同步（老报表/老打印直接读 item_code/qty/unit_price）
    if let Some(first) = q.lines.first() {
        q.item_code = first.item_code.clone();
        q.item_name = first.item_name.clone();
        q.qty = first.qty;
        q.unit_price = first.unit_price;
        q.spec = first.spec.clone();
        q.calc_unit = first.calc_unit.clone();
        q.process = first.process.clone();
        q.calc_qty = first.calc_qty.clone();
        q.rule_id = first.rule_id;
    }
    if q.status.trim().is_empty() {
        q.status = "draft".to_string();
    }

    let tx = db.write_tx()?;
    let id = if q.id > 0 {
        tx.execute(
            "UPDATE quotation SET period=?2,date=?3,customer_code=?4,customer_name=?5,
             item_code=?6,item_name=?7,qty=?8,unit_price=?9,status=?10,prepared_by=?11,memo=?12,
             spec=?13,calc_unit=?14,process=?15,calc_qty=?16,rule_id=?17,
             total_amount=?18,total_tax=?19,total_incl=?20,valid_until=?21,round_mode=?22,round_to=?23
             WHERE id=?1",
            rusqlite::params![
                q.id,
                q.period.ymm(),
                q.date.format("%Y-%m-%d").to_string(),
                q.customer_code,
                q.customer_name,
                q.item_code,
                q.item_name,
                crate::exact_param(q.qty),
                crate::exact_param(q.unit_price),
                q.status,
                q.prepared_by,
                q.memo,
                q.spec,
                q.calc_unit,
                q.process,
                q.calc_qty,
                q.rule_id,
                crate::exact_param(q.total_amount),
                crate::exact_param(q.total_tax),
                crate::exact_param(q.total_incl),
                q.valid_until,
                q.round_mode,
                crate::exact_param(q.round_to),
            ],
        )?;
        q.id
    } else {
        tx.execute(
            "INSERT INTO quotation(no,period,date,customer_code,customer_name,item_code,item_name,
             qty,unit_price,status,prepared_by,memo,spec,calc_unit,process,calc_qty,rule_id,
             total_amount,total_tax,total_incl,valid_until,round_mode,round_to)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,
             ?18,?19,?20,?21,?22,?23)",
            rusqlite::params![
                q.no,
                q.period.ymm(),
                q.date.format("%Y-%m-%d").to_string(),
                q.customer_code,
                q.customer_name,
                q.item_code,
                q.item_name,
                crate::exact_param(q.qty),
                crate::exact_param(q.unit_price),
                q.status,
                q.prepared_by,
                q.memo,
                q.spec,
                q.calc_unit,
                q.process,
                q.calc_qty,
                q.rule_id,
                crate::exact_param(q.total_amount),
                crate::exact_param(q.total_tax),
                crate::exact_param(q.total_incl),
                q.valid_until,
                q.round_mode,
                crate::exact_param(q.round_to),
            ],
        )?;
        tx.last_insert_rowid()
    };
    // 明细整删整插（草稿编辑最省心的做法；单据量小，不心疼）
    tx.execute("DELETE FROM quotation_line WHERE quo_id=?1", [id])?;
    for l in q.lines.iter_mut() {
        tx.execute(
            "INSERT INTO quotation_line(quo_id,line_no,item_code,item_name,spec,calc_unit,
             process,qty,calc_qty,rule_id,unit_price,tax_rate,tax_incl,round_mode,round_to,
             amount,tax_amount,total,memo)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            rusqlite::params![
                id,
                l.line_no,
                l.item_code,
                l.item_name,
                l.spec,
                l.calc_unit,
                l.process,
                crate::exact_param(l.qty),
                l.calc_qty,
                l.rule_id,
                crate::exact_param(l.unit_price),
                crate::exact_param(l.tax_rate),
                if l.tax_incl { 1i64 } else { 0i64 },
                l.round_mode,
                crate::exact_param(l.round_to),
                crate::exact_param(l.amount),
                crate::exact_param(l.tax_amount),
                crate::exact_param(l.total),
                l.memo,
            ],
        )?;
        l.quo_id = id;
        l.id = tx.last_insert_rowid();
    }
    tx.commit()?;
    q.id = id;
    Ok(id)
}
pub fn quo_list(db: &Db, period: Period) -> DbResult<Vec<Quotation>> {
    let mut st = db.conn().prepare(&format!(
        "SELECT {Q_COLS} FROM quotation WHERE period=?1 ORDER BY id DESC"
    ))?;
    let mut rows = st
        .query_map(rusqlite::params![period.ymm()], map_quo)?
        .collect::<Result<Vec<_>, _>>()?;
    drop(st);
    for q in rows.iter_mut() {
        q.lines = quo_lines(db, q.id)?;
    }
    Ok(rows)
}

pub fn quo_get(db: &Db, id: i64) -> DbResult<Option<Quotation>> {
    let mut q: Option<Quotation> = db
        .conn()
        .query_row(
            &format!("SELECT {Q_COLS} FROM quotation WHERE id=?1"),
            [id],
            map_quo,
        )
        .optional()?;
    if let Some(q) = q.as_mut() {
        q.lines = quo_lines(db, q.id)?;
    }
    Ok(q)
}

/// 报价单打印行的说明：把「这个价怎么算出来的」拼进明细行的备注里，
/// 客户问「这 0.28 怎么来的」时照着念就行。只讲锁在单子上的快照
/// （规格 / 折合 / 工艺 / 原备注），不讲价目表当时的费率——
/// 那张价后来可能改了，讲出来反而对不上。
pub fn quo_print_memo(q: &Quotation) -> String {
    let mut bits: Vec<String> = Vec::new();
    if !q.spec.trim().is_empty() {
        bits.push(format!("规格 {}", q.spec.trim()));
    }
    if !q.calc_qty.trim().is_empty() && !q.calc_unit.trim().is_empty() {
        bits.push(format!("折合 {} {}", q.calc_qty.trim(), q.calc_unit.trim()));
    }
    if !q.process.trim().is_empty() {
        bits.push(format!("工艺 {}", q.process.trim()));
    }
    if !q.memo.trim().is_empty() {
        bits.push(q.memo.trim().to_string());
    }
    bits.join("；")
}

/// 报价明细行的打印说明：与 [`quo_print_memo`] 同口径，但作用在单行上。
/// 客户问「这行 0.28 怎么来的」时照着念；只讲锁在行上的快照（规格/折合/工艺），
/// 不讲价目表当时的费率（后来可能改过，讲出来反而对不上）。
pub fn quo_line_print_memo(l: &QuotationLine) -> String {
    let mut bits: Vec<String> = Vec::new();
    if !l.spec.trim().is_empty() {
        bits.push(format!("规格 {}", l.spec.trim()));
    }
    if !l.calc_qty.trim().is_empty() && !l.calc_unit.trim().is_empty() {
        bits.push(format!("折合 {} {}", l.calc_qty.trim(), l.calc_unit.trim()));
    }
    if !l.process.trim().is_empty() {
        bits.push(format!("工艺 {}", l.process.trim()));
    }
    if !l.memo.trim().is_empty() {
        bits.push(l.memo.trim().to_string());
    }
    bits.join("；")
}

/// 报价单审批：draft → approved
pub fn quo_approve(db: &Db, id: i64) -> DbResult<()> {
    let q = quo_get(db, id)?.ok_or_else(|| fincore::FinError::msg("报价单不存在"))?;
    if q.status != "draft" {
        return Err(fincore::FinError::msg(format!("报价单已{}，不能审批", q.status)).into());
    }
    db.conn()
        .execute("UPDATE quotation SET status='approved' WHERE id=?1", [id])?;
    Ok(())
}

/// 报价单改（仅草稿）：草稿允许反复改价改行；已审批/已转单的不许改，只能复制新版本。
pub fn quo_update(db: &Db, q: &mut Quotation, who: &str) -> DbResult<i64> {
    let cur = quo_get(db, q.id)?.ok_or_else(|| fincore::FinError::msg("报价单不存在"))?;
    if cur.status != "draft" {
        return Err(fincore::FinError::msg(format!(
            "只有草稿能改（当前：{}）。已审批的报价请用「复制」生成新版本改价，原单保留",
            cur.status
        ))
        .into());
    }
    q.no = cur.no.clone();
    q.status = "draft".to_string();
    let id = quo_save(db, q)?;
    db.log(
        who,
        "销售",
        "修改报价单",
        &format!("{} {}", q.no, q.customer_name),
    )?;
    Ok(id)
}

/// 报价单删（仅草稿）。
pub fn quo_delete(db: &Db, id: i64, who: &str) -> DbResult<()> {
    let q = quo_get(db, id)?.ok_or_else(|| fincore::FinError::msg("报价单不存在"))?;
    if q.status != "draft" {
        return Err(fincore::FinError::msg(format!(
            "只有草稿能删（当前：{}）。已发出的报价请用「作废」，保留痕迹",
            q.status
        ))
        .into());
    }
    let tx = db.write_tx()?;
    tx.execute("DELETE FROM quotation_line WHERE quo_id=?1", [id])?;
    tx.execute("DELETE FROM quotation WHERE id=?1", [id])?;
    tx.commit()?;
    db.log(
        who,
        "销售",
        "删除报价单",
        &format!("{} {}", q.no, q.customer_name),
    )?;
    Ok(())
}

/// 报价单作废（draft / approved 可作废；converted 锁死）。
pub fn quo_cancel(db: &Db, id: i64, reason: &str, who: &str) -> DbResult<()> {
    let q = quo_get(db, id)?.ok_or_else(|| fincore::FinError::msg("报价单不存在"))?;
    if q.status == "converted" {
        return Err(fincore::FinError::msg("已转订单的报价单不能作废").into());
    }
    if q.status == "cancelled" {
        return Ok(());
    }
    let memo = if reason.trim().is_empty() {
        q.memo.clone()
    } else if q.memo.trim().is_empty() {
        format!("作废：{}", reason.trim())
    } else {
        format!("{}；作废：{}", q.memo.trim(), reason.trim())
    };
    db.conn().execute(
        "UPDATE quotation SET status='cancelled', memo=?2 WHERE id=?1",
        rusqlite::params![id, memo],
    )?;
    db.log(
        who,
        "销售",
        "作废报价单",
        &format!("{} {}", q.no, q.customer_name),
    )?;
    Ok(())
}

/// 报价单复制成新草稿：把任意状态的单子（含已审批/已转单）复制一份新的草稿，
/// 供「客户要求改价但原价已发出」时另开新版本。原单不动。
pub fn quo_copy(db: &Db, id: i64, who: &str) -> DbResult<i64> {
    let src = quo_get(db, id)?.ok_or_else(|| fincore::FinError::msg("报价单不存在"))?;
    let mut q = src.clone();
    q.id = 0;
    q.no = quo_next_no(db, src.period)?;
    q.status = "draft".to_string();
    q.prepared_by = who.to_string();
    q.memo = format!("复制自 {}（原备注：{}）", src.no, src.memo.trim());
    let mut lines = src.lines.clone();
    for l in lines.iter_mut() {
        l.id = 0;
        l.quo_id = 0;
    }
    q.lines = lines;
    let new_id = quo_save(db, &mut q)?;
    db.log(who, "销售", "复制报价单", &format!("{} → {}", src.no, q.no))?;
    Ok(new_id)
}

/// 报价单转销售订单（approved → converted）：按报价**明细行**生成草稿销售订单，
/// **逐行带上税率与税额**（v62 起不再清零；以前税在转单时被丢掉，开票会多收一遍）。
/// 先建订单后改状态；状态并发变化时报错（已生成的订单草稿可在订单列表删除）。
pub fn quo_to_order(db: &Db, id: i64, who: &str) -> DbResult<i64> {
    let q = quo_get(db, id)?.ok_or_else(|| fincore::FinError::msg("报价单不存在"))?;
    if q.status != "approved" {
        return Err(fincore::FinError::msg(format!(
            "仅已审批的报价单可转订单（当前：{}）",
            q.status
        ))
        .into());
    }
    let mut so =
        crate::scm::SalesOrder::new(q.period, q.date, &q.customer_code, &q.customer_name, who);
    so.no = crate::scm::so_next_no(db, q.period)?;
    so.memo = format!("由报价单 {} 转入", q.no);
    if q.lines.is_empty() {
        // 历史单行单：按首行带税兜底（老单无税，rate=0）
        let amount = (q.qty * q.unit_price).round2();
        so.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: q.item_code.clone(),
            item_name: q.item_name.clone(),
            qty_ordered: q.qty,
            qty_shipped: Money::ZERO,
            unit_price: q.unit_price,
            tax_rate: Money::ZERO,
            amount,
            tax_amount: Money::ZERO,
            memo: String::new(),
        });
    } else {
        for l in &q.lines {
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: l.item_code.clone(),
                item_name: l.item_name.clone(),
                qty_ordered: l.qty,
                qty_shipped: Money::ZERO,
                unit_price: l.unit_price,
                tax_rate: l.tax_rate,
                amount: l.amount,
                tax_amount: l.tax_amount,
                memo: crate::sales::quo_line_memo_from(l),
            });
        }
    }
    let so_id = crate::scm::so_save(db, &mut so)?;
    let n = db.conn().execute(
        "UPDATE quotation SET status='converted' WHERE id=?1 AND status='approved'",
        [id],
    )?;
    if n == 0 {
        return Err(fincore::FinError::msg("报价单状态已变化，请刷新后重试").into());
    }
    // 单据链：报价 → 销售订单（供单据链面板追溯上游）
    crate::docflow::link_add(db, "quote", id, "so", so_id, "报价转订单")?;
    Ok(so_id)
}

/// 把明细行的「规格 / 折合 / 工艺 / 备注」拼成订单行备注（转单时保真带过去）。
fn quo_line_memo_from(l: &QuotationLine) -> String {
    quo_line_print_memo(l)
}

/// 报价单 vs 实际结算对账（按月）：每张报价单一行，已转订单的带上「实际单价」，
/// 差价 = 实际单价 − 报价单价、差额 = 实际金额 − 报价金额。
///
/// 只认**已转换**（converted）的报价单的差价 —— 草稿 / 已审批还没落到订单，谈不上
/// 「结算」；作废的更不参与。实际单价取下游销售订单首行的 `unit_price`（订单在转单
/// 后仍可在明细里调整，那份才是真正卖给客户的价格），金额取该行的 `amount`。
#[derive(Clone, Debug, serde::Serialize)]
pub struct QuoReconcile {
    pub quo_id: i64,
    pub quo_no: String,
    pub quo_date: String,
    pub customer_code: String,
    pub customer_name: String,
    pub item_code: String,
    pub item_name: String,
    pub quo_qty: Money,
    pub quo_price: Money,
    pub quo_amount: Money,
    /// 0 = 还没转订单
    pub so_id: i64,
    pub so_no: String,
    /// 汉化状态（未转订单为空串）
    pub so_status: String,
    pub so_qty: Money,
    pub so_price: Money,
    pub so_amount: Money,
    /// 实际单价 − 报价单价
    pub diff: Money,
    /// 实际金额 − 报价金额
    pub diff_amount: Money,
}

pub fn quo_reconcile(db: &Db, period: Period) -> DbResult<Vec<QuoReconcile>> {
    let quotes = quo_list(db, period)?;
    let mut out: Vec<QuoReconcile> = Vec::with_capacity(quotes.len());
    for q in quotes {
        // 取下游订单（若有）
        let mut order_lines: Vec<crate::scm::SoLine> = Vec::new();
        let mut so_head: Option<(i64, String, String)> = None;
        if q.status == "converted" {
            let so_id: Option<i64> = db
                .conn()
                .query_row(
                    "SELECT dst_id FROM doc_link WHERE src_type='quote' AND src_id=?1
                     AND dst_type='so' ORDER BY id LIMIT 1",
                    [q.id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(so_id) = so_id {
                if let Some(so) = crate::scm::so_get(db, so_id)? {
                    so_head = Some((so.id, so.no.clone(), so.status.label().to_string()));
                    order_lines = so.lines.clone();
                }
            }
        }
        // 报价侧行：优先用明细行；无明细（历史单行单）时用首行兜底
        let quo_lines_own: Vec<(String, String, Money, Money, Money)> = if q.lines.is_empty() {
            vec![(
                q.item_code.clone(),
                q.item_name.clone(),
                q.qty,
                q.unit_price,
                (q.qty * q.unit_price).round2(),
            )]
        } else {
            q.lines
                .iter()
                .map(|l| {
                    (
                        l.item_code.clone(),
                        l.item_name.clone(),
                        l.qty,
                        l.unit_price,
                        l.amount,
                    )
                })
                .collect()
        };
        for (item_code, item_name, qty, price, amount) in quo_lines_own {
            let mut row = QuoReconcile {
                quo_id: q.id,
                quo_no: q.no.clone(),
                quo_date: q.date.format("%Y-%m-%d").to_string(),
                customer_code: q.customer_code.clone(),
                customer_name: q.customer_name.clone(),
                item_code,
                item_name,
                quo_qty: qty,
                quo_price: price,
                quo_amount: amount,
                so_id: 0,
                so_no: String::new(),
                so_status: String::new(),
                so_qty: Money::ZERO,
                so_price: Money::ZERO,
                so_amount: Money::ZERO,
                diff: Money::ZERO,
                diff_amount: Money::ZERO,
            };
            if let Some((so_id, so_no, so_status)) = &so_head {
                row.so_id = *so_id;
                row.so_no = so_no.clone();
                row.so_status = so_status.clone();
                // 按 item_code 匹配对应订单行；匹配不到再退回首行
                let ol = order_lines
                    .iter()
                    .find(|l| l.item_code == row.item_code)
                    .or_else(|| order_lines.first());
                if let Some(line) = ol {
                    row.so_qty = line.qty_ordered;
                    row.so_price = line.unit_price;
                    row.so_amount = line.amount;
                    row.diff = line.unit_price - row.quo_price;
                    row.diff_amount = line.amount - row.quo_amount;
                }
            }
            out.push(row);
        }
    }
    // 新单在前，与列表同序
    out.sort_by_key(|a| std::cmp::Reverse(a.quo_id));
    Ok(out)
}

// ===========================================================================
// 发货 / 收款 / 退货
// ===========================================================================

pub fn so_shipment_add(
    db: &Db,
    so_id: i64,
    period: Period,
    date: NaiveDate,
    qty: Money,
    memo: &str,
) -> DbResult<i64> {
    if qty.is_negative() || qty.is_zero() {
        return Err(fincore::FinError::msg("发货数量必须为正数").into());
    }
    // 款到发货闸门（账套参数 prepay_gate）：默认关闭，老账套行为不变
    if let Some(so) = crate::scm::so_get(db, so_id)? {
        prepay_gate_check_on(db.conn(), &so, qty, "")?;
    }
    let tx = db.write_tx()?;
    tx.execute(
        "INSERT INTO so_shipment(so_id,period,date,qty,memo) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![
            so_id,
            period.ymm(),
            date.format("%Y-%m-%d").to_string(),
            crate::exact_param(qty),
            memo
        ],
    )?;
    let rid = tx.last_insert_rowid();
    // 纯流水入口同样按数量占用通知：桌面端走这条路发货，不占用的话通知会一直挂着
    notice_allocate_on(&tx, so_id, qty)?;
    tx.commit()?;
    Ok(rid)
}

/// 销售退货：负发货记录
pub fn so_return_add(
    db: &Db,
    so_id: i64,
    period: Period,
    date: NaiveDate,
    qty: Money,
    memo: &str,
) -> DbResult<i64> {
    if qty.is_negative() || qty.is_zero() {
        return Err(fincore::FinError::msg("退货数量必须为正数").into());
    }
    db.conn().execute(
        "INSERT INTO so_shipment(so_id,period,date,qty,memo) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![
            so_id,
            period.ymm(),
            date.format("%Y-%m-%d").to_string(),
            qty.negated().to_string(),
            format!("退货 {}", memo)
        ],
    )?;
    Ok(db.conn().last_insert_rowid())
}

// ---- 发货/退货 × 库存（Web 入口：执行行 + 销售出库流水同事务，与采购侧对称）----

/// 销售出库流水（调用方事务内）：出库负 / 退货正；price=amount=0 ——发出成本由
/// 「销售成本结转」（stock_summary 按计价方法回写）确定，与领料/组装同口径。
fn stock_sale_in(
    tx: &rusqlite::Transaction,
    so_no: &str,
    item: &str,
    qty: Money,
    period: Period,
    date: NaiveDate,
    memo: &str,
    warehouse: &str,
) -> DbResult<i64> {
    // 仓库：空 = 默认仓；非空必须存在且未停用（仓库主数据 v30）
    let wh = crate::warehouse::resolve_conn(tx, warehouse)?;
    let mv = crate::business::StockMove {
        id: 0,
        period,
        biz_date: date,
        kind: crate::business::StockKind::Sale,
        item: item.to_string(),
        warehouse: wh,
        batch_no: String::new(),
        qty,
        price: Money::ZERO,
        amount: Money::ZERO,
        voucher_id: None,
        memo: if memo.is_empty() {
            format!("销售出库 {so_no}")
        } else {
            memo.to_string()
        },
    };
    crate::business::stock_insert_of(tx, &mv)
}

fn first_so_line(so: &crate::scm::SalesOrder) -> Result<&crate::scm::SoLine, fincore::FinError> {
    so.lines
        .first()
        .ok_or_else(|| fincore::FinError::msg("销售订单没有明细行，不能出库"))
}

/// 发货：执行行 + 销售出库流水（负数量）**同事务**。
/// 品名取订单首行（多行订单按首行出库）；无明细行拒绝。
pub fn so_shipment_with_stock(
    db: &Db,
    so_id: i64,
    period: Period,
    date: NaiveDate,
    qty: Money,
    memo: &str,
    warehouse: &str,
) -> DbResult<i64> {
    let (rid, _) = so_shipment_all(db, so_id, period, date, qty, memo, warehouse, "")?;
    Ok(rid)
}

/// 发货全链：收入确认凭证 + 执行行 + 销售出库流水，**全部落在同一个事务里**。
///
/// 为什么不拆成两个各自 commit 的函数：早先 Web 入口先调 `so_income_voucher`
/// （自己开事务并提交）再调 `so_shipment_with_stock`（另一个事务）。第二步失败时
/// 收入与应收已经入账并提交，却没有任何发货/出库记录——退货超量、或仓库编码不存在
/// 都会踩到，留下无法自动撤销的孤儿凭证。本函数把三处写入合并，`?` 任意一处失败
/// 全部回滚。
///
/// 返回 `(发货执行行 id, 收入凭证 id 或 None)`。`who` 为空表示不生成收入凭证
/// （保留旧的「只记库存不出凭证」调用方式）。
pub fn so_shipment_all(
    db: &Db,
    so_id: i64,
    period: Period,
    date: NaiveDate,
    qty: Money,
    memo: &str,
    warehouse: &str,
    who: &str,
) -> DbResult<(i64, Option<i64>)> {
    if qty.is_negative() || qty.is_zero() {
        return Err(fincore::FinError::msg("发货数量必须为正数").into());
    }
    let so = crate::scm::so_get(db, so_id)?
        .ok_or_else(|| fincore::FinError::not_found("销售订单不存在"))?;
    let item = first_so_line(&so)?.item_code.clone();
    // 款到发货闸门：放在任何写入**之前**。放进事务里再回滚也能保证数据一致，
    // 但用户会先看到「凭证已生成」的错觉；而且在事务里拒绝还得处理 last_insert_rowid
    // 之类的残留状态，没有必要。
    prepay_gate_check_on(db.conn(), &so, qty, who)?;
    let tx = db.write_tx()?;
    // 有效发货量**只算一次**，收入确认 / 发货流水 / 库存出库三处共用。
    //
    // 回归背景：以前 `so_income_voucher_in` 内部自己封顶（`min(remaining)`），
    // 而 `so_shipment` 插入与 `stock_sale_in` 用的是**原始 qty**。于是订购 10 件、
    // 发 6 再发 6 时：账上只确认 10 件收入，**仓库实际出了 12 件**——账实不符，
    // 而且接口返回 200、不报任何错。金额封顶而实物不封顶是这类链路上最难自查的错，
    // 根治办法是让「能发多少」成为一个数，而不是三处各算一遍。
    //
    // 已发完时保持既有的**静默不确认**语义（返回 200、无凭证、无发货、无出库），
    // 不改成报错：那是产品行为，不在本次修复范围内。截断与否写进审计日志，
    // 便于事后查「为什么发出去的比申请的少」。
    let shipped_now: Money = so_shipment_sum_on(&tx, so_id)?;
    let total_qty: Money = so.lines.iter().map(|l| l.qty_ordered).sum();
    let remaining = total_qty - shipped_now;
    if !remaining.is_positive() {
        db.log(
            who,
            "销售",
            "发货截断",
            &format!(
                "{} 已全部发货（订购 {total_qty}，已发 {shipped_now}），本次请求 {qty} 未执行",
                so.no
            ),
        )?;
        tx.commit()?;
        return Ok((0, None));
    }
    let eff = qty.min(remaining);
    if eff < qty {
        db.log(
            who,
            "销售",
            "发货截断",
            &format!("{} 请求 {qty}，实际发货 {eff}（剩余 {remaining}）", so.no),
        )?;
    }
    // ---- 负库存守卫：库存不够就必须先说话 ----
    //
    // 回归背景：盘点时发现「库存 10 件照样能发 99999 件」，流水里落一行
    // `sale I01 -99999`，结存直接变成 -99895，而接口返回 200、一个字的提示都没有。
    // 账上长出一个几万件的负库存，既没人知道是哪一步错的，也不知道该冲哪张单。
    //
    // 判据：`stock_qty(存货, 本期)` —— 截至本期（含）的全部流水求和。不用
    // `stock_state().qty` 是为了避免为拿一个数量就重放成本引擎（见 `stock_qty` 注释）。
    //
    // 默认只提醒（`negative_stock` 非 `strong`）：现实中「先出库后补入库单」
    // 「期初没录全」确实存在，拦死会让账**录不进去**，人就会去改数据库——那更危险。
    // 但必须提醒并写审计，否则这类错永远浮不上来。
    {
        let opts = crate::options_of(&tx);
        let have = crate::business::stock_qty(db, &item, period)?;
        let after = have - eff;
        if after.is_negative() {
            let msg = format!(
                "{} 库存不足：{} 截至本期结存 {}，本次出库 {}，发完会变成 {}",
                so.no,
                item,
                have.fmt_qty(),
                eff.fmt_qty(),
                after.fmt_qty()
            );
            db.log(who, "销售", "负库存", &msg)?;
            if opts.negative_stock.trim() == "strong" {
                return Err(fincore::FinError::state(format!(
                    "{}。账套参数「负库存」为强控，已拒绝出库（可改成「只提醒」后放行）",
                    msg
                ))
                .into());
            }
        }
    }
    let ivid = if who.is_empty() {
        None
    } else {
        so_income_voucher_in(&tx, &so, eff, date, who)?
    };
    tx.execute(
        "INSERT INTO so_shipment(so_id,period,date,qty,memo) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![
            so_id,
            period.ymm(),
            date.format("%Y-%m-%d").to_string(),
            crate::exact_param(eff),
            memo
        ],
    )?;
    let rid = tx.last_insert_rowid();
    // 出库流水**故意不挂**收入凭证的 voucher_id。
    //
    // 这个列被两处当不同含义用：`reports` 拿 `voucher_id IS NULL` 判「业务单据还没
    // 出凭证」，而 `stock_cost_voucher` 拿 `kind='sale' AND voucher_id IS NULL` 判
    // 「这笔发出成本还没结转」。挂上收入凭证会让成本结转以为已经结转过了，直接拒绝
    // （实测报「本期销售出库成本已全部结转」）。所以销售出库行的 voucher_id 只由
    // 成本结转来填，这是既有口径，不能动。
    let _ = stock_sale_in(
        &tx,
        &so.no,
        &item,
        eff.negated(),
        period,
        date,
        &format!("销售出库 {}", so.no),
        warehouse,
    )?;
    // 发货通知按数量逐条占用，与出库**同一个事务**：通知是备货指令，占用了多少
    // 必须和真出库的件数一致；分开提交会出现「货发了、通知还欠着」或反过来。
    notice_allocate_on(&tx, so_id, eff)?;
    tx.commit()?;
    Ok((rid, ivid))
}

/// 退货：负执行行 + 销售流水回库（正数量）同事务；**超退防呆**（本次 ≤ 净发货，
/// 净发货 = 发货 − 历史退货，与采购侧 po_receipt_sum 对称）。
pub fn so_return_with_stock(
    db: &Db,
    so_id: i64,
    period: Period,
    date: NaiveDate,
    qty: Money,
    memo: &str,
    warehouse: &str,
) -> DbResult<i64> {
    let (rid, _) = so_return_all(db, so_id, period, date, qty, memo, warehouse, "")?;
    Ok(rid)
}

/// 退货全链：收入冲回凭证 + 退货执行行 + 回库流水，**全部同一事务**。
/// 与 [`so_shipment_all`] 对称，见该函数的「为什么不拆成两个事务」说明。
pub fn so_return_all(
    db: &Db,
    so_id: i64,
    period: Period,
    date: NaiveDate,
    qty: Money,
    memo: &str,
    warehouse: &str,
    who: &str,
) -> DbResult<(i64, Option<i64>)> {
    if qty.is_negative() || qty.is_zero() {
        return Err(fincore::FinError::msg("退货数量必须为正数").into());
    }
    let so = crate::scm::so_get(db, so_id)?
        .ok_or_else(|| fincore::FinError::not_found("销售订单不存在"))?;
    let item = first_so_line(&so)?.item_code.clone();
    // 超退校验放在任何写入之前：早先它在第二个事务里，报错时第一个事务的收入
    // 冲回凭证已经提交了
    let shipped = so_shipment_sum(db, so_id)?;
    if qty > shipped {
        return Err(fincore::FinError::state(format!(
            "退货数量 {} 超过净发货 {}",
            qty.fmt_qty(),
            shipped.fmt_qty()
        ))
        .into());
    }
    let tx = db.write_tx()?;
    let ivid = if who.is_empty() {
        None
    } else {
        so_income_voucher_in(&tx, &so, qty.negated(), date, who)?
    };
    tx.execute(
        "INSERT INTO so_shipment(so_id,period,date,qty,memo) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![
            so_id,
            period.ymm(),
            date.format("%Y-%m-%d").to_string(),
            qty.negated().to_string(),
            format!("退货 {memo}")
        ],
    )?;
    let rid = tx.last_insert_rowid();
    // 退货入库行同理不挂收入冲回凭证（见发货处注释）。
    let _ = stock_sale_in(
        &tx,
        &so.no,
        &item,
        qty,
        period,
        date,
        &format!("销售退货 {}", so.no),
        warehouse,
    )?;
    tx.commit()?;
    Ok((rid, ivid))
}

/// 净发货量（连接级）：发货执行行数量之和（退货以负行计入）。
pub fn so_shipment_sum_on(conn: &rusqlite::Connection, so_id: i64) -> DbResult<Money> {
    let mut st = conn.prepare("SELECT qty FROM so_shipment WHERE so_id=?1")?;
    let rows = st
        .query_map([so_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.iter().map(|s| m(s)).sum())
}

pub fn so_shipment_sum(db: &Db, so_id: i64) -> DbResult<Money> {
    so_shipment_sum_on(db.conn(), so_id)
}

/// 一次性汇总所有销售订单的净发货量（替代逐单 `so_shipment_sum`，消除 N+1）。
///
/// `so_execution_track` 每跑一条订单就查一次 `so_shipment`；这里只扫一遍表，
/// 按 `so_id` 累加成一张表（退货行是负值，自然轧成净发货）。
pub fn so_shipment_sums(db: &Db) -> DbResult<std::collections::HashMap<i64, Money>> {
    let mut st = db.conn().prepare("SELECT so_id, qty FROM so_shipment")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut map: std::collections::HashMap<i64, Money> = std::collections::HashMap::new();
    for row in rows {
        let (so_id, qty) = row?;
        let e = map.entry(so_id).or_insert(Money::ZERO);
        *e += m(&qty);
    }
    Ok(map)
}

// ---------------- 发货通知（对标金蝶发货通知单） ----------------

/// 发货通知单：订单确认后备货指令；出库后自动完成
#[derive(Clone, Debug, serde::Serialize)]
pub struct ShipNotice {
    pub id: i64,
    pub so_id: i64,
    pub qty: Money,
    /// 已按本条通知出库的数量（逐条对齐用）
    pub qty_done: Money,
    pub date: String,
    /// pending / shipped
    pub status: String,
    pub memo: String,
    pub created_by: String,
}

/// 通知列表（待发优先，近期 50 条）
pub fn notice_list(db: &Db) -> DbResult<Vec<ShipNotice>> {
    let mut st = db.conn().prepare(
        "SELECT id,so_id,qty,qty_done,date,status,memo,created_by FROM ship_notice
         ORDER BY CASE status WHEN 'pending' THEN 0 ELSE 1 END, id DESC LIMIT 50",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok(ShipNotice {
                id: r.get(0)?,
                so_id: r.get(1)?,
                qty: m(&r.get::<_, String>(2)?),
                qty_done: m(&r.get::<_, String>(3)?),
                date: r.get(4)?,
                status: r.get(5)?,
                memo: r.get(6)?,
                created_by: r.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// 建发货通知：订单需已确认；数量 ≤ 未发量（Σ行 qty_ordered - qty_shipped）
pub fn notice_create(
    db: &Db,
    so_id: i64,
    qty: Money,
    date: NaiveDate,
    memo: &str,
    who: &str,
) -> DbResult<i64> {
    if !qty.is_positive() {
        return Err(fincore::FinError::msg("通知数量必须大于 0").into());
    }
    let so = crate::scm::so_get(db, so_id)?
        .ok_or_else(|| fincore::FinError::not_found("销售订单不存在"))?;
    if matches!(
        so.status,
        crate::scm::SoStatus::Draft | crate::scm::SoStatus::Cancelled
    ) {
        return Err(fincore::FinError::state("订单未确认，确认后才能发出发货通知").into());
    }
    let unshipped: Money = so.lines.iter().map(|l| l.qty_ordered - l.qty_shipped).sum();
    if qty > unshipped {
        return Err(fincore::FinError::state(format!(
            "通知数量 {} 超过未发量 {}",
            qty.fmt_qty(),
            unshipped.fmt_qty()
        ))
        .into());
    }
    db.conn().execute(
        "INSERT INTO ship_notice(so_id,qty,date,status,memo,created_by,created_at)
         VALUES(?1,?2,?3,'pending',?4,?5,?6)",
        rusqlite::params![
            so_id,
            crate::exact_param(qty),
            date.format("%Y-%m-%d").to_string(),
            memo,
            who,
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
        ],
    )?;
    Ok(db.conn().last_insert_rowid())
}

/// 发货后按通知顺序逐条占用数量（数量对齐），返回本次被通知认领掉的数量。
///
/// 旧实现是「出库一次就把**最早一条**待发通知整条置 shipped」：通知 3+3+4、
/// 先发 2 件，第一条 3 件的通知就被标成已发完——通知与实际出库对不上，剩下的
/// 10 件在通知列表里凭空消失。备货指令和实际出库一旦脱钩，仓管就失去了「还欠
/// 客户多少」的唯一线索。
///
/// 现在的口径：按通知创建顺序（id 升序）逐条占用本次发货量，占满一条才置
/// `shipped`，占不满就只累加 `qty_done` 留在 pending。发货量超过所有待发通知
/// 之和时，多出来的部分只是没有通知可认领，不影响发货本身（通知是备货指令，
/// 不是发货的前置条件）。
pub fn notice_fulfill_on_shipment(db: &Db, so_id: i64, qty: Money) -> DbResult<Money> {
    let tx = db.write_tx()?;
    let got = notice_allocate_on(&tx, so_id, qty)?;
    tx.commit()?;
    Ok(got)
}

/// 上面那条的**事务内**版本：发货链路在同一个事务里调它，出库与通知占用要么
/// 一起成功、要么一起回滚，不会出现「货发了通知没动」。
pub fn notice_allocate_on(conn: &rusqlite::Connection, so_id: i64, qty: Money) -> DbResult<Money> {
    if !qty.is_positive() {
        return Ok(Money::ZERO);
    }
    let mut pending: Vec<(i64, Money, Money)> = {
        let mut st = conn.prepare(
            "SELECT id, qty, qty_done FROM ship_notice
             WHERE so_id=?1 AND status='pending' ORDER BY id",
        )?;
        let rows = st.query_map([so_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                m(&r.get::<_, String>(1)?),
                m(&r.get::<_, String>(2)?),
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut left = qty;
    let mut allocated = Money::ZERO;
    for (id, need, done) in pending.drain(..) {
        if !left.is_positive() {
            break;
        }
        let remain = need - done;
        if !remain.is_positive() {
            // 数量已被占满但状态没跟上（历史脏数据）：顺手置 shipped，别卡住后面
            conn.execute("UPDATE ship_notice SET status='shipped' WHERE id=?1", [id])?;
            continue;
        }
        let take = if left < remain { left } else { remain };
        let now_done = done + take;
        let status = if now_done >= need {
            "shipped"
        } else {
            "pending"
        };
        conn.execute(
            "UPDATE ship_notice SET qty_done=?2, status=?3 WHERE id=?1",
            rusqlite::params![id, crate::exact_param(now_done), status],
        )?;
        left -= take;
        allocated += take;
    }
    Ok(allocated)
}

pub fn so_payment_add(
    db: &Db,
    so_id: i64,
    period: Period,
    date: NaiveDate,
    amount: Money,
    memo: &str,
) -> DbResult<i64> {
    db.conn().execute(
        "INSERT INTO so_payment(so_id,period,date,amount,memo) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![
            so_id,
            period.ymm(),
            date.format("%Y-%m-%d").to_string(),
            crate::money_param(amount),
            memo
        ],
    )?;
    Ok(db.conn().last_insert_rowid())
}

pub fn so_payment_sum(db: &Db, so_id: i64) -> DbResult<Money> {
    so_payment_sum_on(db.conn(), so_id)
}

/// 单张订单的已收款（事务内可用）。
pub fn so_payment_sum_on(conn: &rusqlite::Connection, so_id: i64) -> DbResult<Money> {
    let mut st = conn.prepare("SELECT amount FROM so_payment WHERE so_id=?1")?;
    let rows = st
        .query_map([so_id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.iter().map(|s| m(s)).sum())
}

/// 款到发货闸门：算「本次发货后累计应确认的含税收入」与「累计已收款」的缺口。
///
/// 返回 `Some((发货后累计含税收入, 累计已收款))` 表示收款不足；`None` 表示够了或无从判断
/// （订单没有明细行 / 金额为零）。
///
/// ## 为什么按**累计**比，不按单次比
/// 按单次比会漏掉「发一半、收一半，再发一半、一分没收」这种越拖越多的情形：
/// 每次单看都只差一点点，累计起来客户已经欠了一整车的钱。累计口径下，
/// 第二笔发货会立刻暴露缺口。
///
/// ## 为什么金额要含税
/// `so_payment.amount` 是客户实付的**含税**收款额，而 `SalesOrder.total_amount` 是
/// 不含税合计。拿不含税去比含税，会系统性地高估缺口、把正常订单拦下来。
/// 摊分口径与 `so_income_voucher_in` 完全一致（按数量比例摊、`round2`），
/// 否则闸门说的金额和凭证上的金额对不上，用户没法自己核。
pub fn prepay_shortfall_on(
    conn: &rusqlite::Connection,
    so: &crate::scm::SalesOrder,
    add_qty: Money,
) -> DbResult<Option<(Money, Money)>> {
    let total_qty: Money = so.lines.iter().map(|l| l.qty_ordered).sum();
    if total_qty.is_zero() {
        return Ok(None);
    }
    let gross_total = so.total_amount + so.total_tax;
    if gross_total.is_zero() {
        return Ok(None);
    }
    let shipped_now = so_shipment_sum_on(conn, so.id)?;
    let after = shipped_now + add_qty;
    if !after.is_positive() {
        return Ok(None);
    }
    let ratio = after
        .checked_div(total_qty)
        .ok_or_else(|| fincore::FinError::state("订购总量为零"))?;
    let shipped_gross = (gross_total * ratio).round2();
    let paid = so_payment_sum_on(conn, so.id)?;
    if shipped_gross > paid {
        Ok(Some((shipped_gross, paid)))
    } else {
        Ok(None)
    }
}

/// 按账套参数 `prepay_gate` 执行款到发货闸门。
///
/// - `""` / `off`：不检查（默认，与老账套行为一致）
/// - `warn`：收款不足只写审计日志放行
/// - `strong`：收款不足直接拒绝，调用方拿到的是一句能照着做的话
///
/// 认不出的值按关闭处理（`BookOptions::validate` 会在保存参数时提示），
/// 这里再兜一次是因为旧账套的 meta 可能是手改的。
pub fn prepay_gate_check_on(
    conn: &rusqlite::Connection,
    so: &crate::scm::SalesOrder,
    add_qty: Money,
    who: &str,
) -> DbResult<()> {
    let mode = crate::options_of(conn).prepay_gate.trim().to_string();
    if mode.is_empty() || mode == "off" {
        return Ok(());
    }
    let Some((need, paid)) = prepay_shortfall_on(conn, so, add_qty)? else {
        return Ok(());
    };
    let detail = format!(
        "{} 收款不足：本次发货后累计应确认收入（含税）{need}，累计已收款 {paid}",
        so.no
    );
    if mode == "strong" {
        // 拒绝时把「差多少、差在哪」说清楚：只说「收款不足」用户还得自己算一遍
        return Err(fincore::FinError::state(format!(
            "{detail}；按「款到发货」策略拒绝发货，请先收款或调整账套参数"
        ))
        .into());
    }
    crate::log_on(conn, who, "销售", "款到发货提醒", &detail)
}

/// 一次性汇总所有订单的已收款（替代逐单 `so_payment_sum`，消除 N+1）。
///
/// `so_receivable` / `credit_check` 每跑一条订单就查一次 `so_payment`，几十张开着的单
/// 就是几十次往返；小厂单子虽不多，但这是纯浪费。这里只扫一遍 `so_payment` 表，
/// 按 `so_id` 累加成一张表，两条路径各查一次就够。
pub fn so_payment_sums(db: &Db) -> DbResult<std::collections::HashMap<i64, Money>> {
    let mut st = db.conn().prepare("SELECT so_id, amount FROM so_payment")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut map: std::collections::HashMap<i64, Money> = std::collections::HashMap::new();
    for row in rows {
        let (so_id, amt) = row?;
        let e = map.entry(so_id).or_insert(Money::ZERO);
        *e += m(&amt);
    }
    Ok(map)
}

/// 每张销售订单的**最早发货日**（账龄起点）。
///
/// 只取 `so_shipment` 里的发货流水；没发过货的订单不在这张表里（账龄退回订单日期）。
/// 退货（负数量）也记在同一张 `so_shipment`，但退货只可能发生在发货之后，所以
/// `MIN(date)` 天然是第一次发货的那天。
pub fn so_shipment_dates(db: &Db) -> DbResult<std::collections::HashMap<i64, String>> {
    let mut st = db
        .conn()
        .prepare("SELECT so_id, MIN(date) FROM so_shipment GROUP BY so_id")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut map: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    for row in rows {
        let (so_id, d) = row?;
        map.insert(so_id, d);
    }
    Ok(map)
}

/// 每张销售订单的**最早开票日**（账期起点可选口径）。
///
/// 开票记录不直接挂在订单上，而是通过 `docflow` 勾稽表关联：`so → invoice`。
/// 只取销项发票、排除已作废的，`ORDER BY src_id, date` 后每个订单保留第一条即最早。
/// 没开过票的订单不在这张表里（账期退回发货日，再退回订单日期）。
pub fn so_invoice_dates(db: &Db) -> DbResult<std::collections::HashMap<i64, String>> {
    let mut st = db.conn().prepare(
        "SELECT dl.src_id, i.date FROM doc_link dl
         JOIN invoice i ON i.id = dl.dst_id
         WHERE dl.src_type = 'so' AND dl.dst_type = 'invoice'
           AND i.kind = 'out' AND i.status != 'rejected'
         ORDER BY dl.src_id, i.date",
    )?;
    let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    let mut map: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    for row in rows {
        let (so_id, d) = row?;
        map.entry(so_id).or_insert(d);
    }
    Ok(map)
}

/// 待开发票的销售订单数：已发货（至少发过一批）但还没有任何一张**有效销项发票**的确认单。
///
/// 发票与订单的关联在 docflow 勾稽表（`push_from_so` 下推发票时 `link_add("so",..,"invoice",..)`）；
/// 「有效」= `kind='out'`（销项）且 `status!='rejected'`（作废的不算，得重新开）。
/// 草稿/作废订单不发也不开票，直接排除。
pub fn so_uninvoiced_count(db: &Db) -> DbResult<i64> {
    let n = db.conn().query_row(
        "SELECT COUNT(*) FROM sales_order o
         WHERE o.status NOT IN ('Cancelled','Draft')
           AND EXISTS (SELECT 1 FROM so_shipment s WHERE s.so_id = o.id)
           AND NOT EXISTS (
             SELECT 1 FROM doc_link dl JOIN invoice i ON i.id = dl.dst_id
             WHERE dl.src_type = 'so' AND dl.src_id = o.id AND dl.dst_type = 'invoice'
               AND i.kind = 'out' AND i.status != 'rejected'
           )",
        [],
        |r| r.get::<_, i64>(0),
    )?;
    Ok(n)
}

/// 待开发票订单里**最早一批发货**的日期（`%Y-%m-%d`，无则 `None`）。
///
/// 与 `so_uninvoiced_count` 同一套「已发货 + 无有效销项发票」口径，只是这里多问一句
/// 「最早发的是哪天」——工作台「待开发票」待办的 detail 用它提示紧迫程度（越早越该催）。
pub fn so_uninvoiced_oldest_ship(db: &Db) -> DbResult<Option<String>> {
    let s = db.conn().query_row(
        "SELECT MIN(s.date) FROM so_shipment s
         JOIN sales_order o ON o.id = s.so_id
         WHERE o.status NOT IN ('Cancelled','Draft')
           AND NOT EXISTS (
             SELECT 1 FROM doc_link dl JOIN invoice i ON i.id = dl.dst_id
             WHERE dl.src_type = 'so' AND dl.src_id = o.id AND dl.dst_type = 'invoice'
               AND i.kind = 'out' AND i.status != 'rejected'
           )",
        [],
        |r| r.get::<_, Option<String>>(0),
    )?;
    Ok(s)
}

// ===========================================================================
// 统计 / 执行跟踪 / 信用管理

/// 发货 / 退货 → 收入确认凭证（对标金蝶：出库时点确认收入与应收）
///
/// 按订单累计口径**按比例确认**：确认额 = 订单(不含税收入 / 税额) × (本次数量 ÷ 订购总数量)；
/// 发货封顶到未发货余量（超发不重复确认），退货封顶到已发货量（不超额冲回）。
/// 科目取账套 `biz_accounts`（应收/收入/销项税），应收 = 收入 + 税额（借贷必平）。
/// 金额为零或订单无明细 → `Ok(None)`（不生成凭证）。
pub fn so_income_voucher(
    db: &Db,
    so_id: i64,
    delta_qty: Money,
    date: NaiveDate,
    who: &str,
) -> DbResult<Option<i64>> {
    let Some(so) = crate::scm::so_get(db, so_id)? else {
        return Err(fincore::FinError::not_found("销售订单").into());
    };
    let tx = db.write_tx()?;
    let vid = so_income_voucher_in(&tx, &so, delta_qty, date, who)?;
    tx.commit()?;
    Ok(vid)
}

/// [`so_income_voucher`] 的事务内版本：写入调用方的事务，**不自行 commit**。
///
/// 供 [`so_shipment_all`] / [`so_return_all`] 把「收入确认 + 库存流水」合成单事务；
/// 直接调本函数时调用方负责 commit。
pub fn so_income_voucher_in(
    tx: &rusqlite::Transaction,
    so: &crate::scm::SalesOrder,
    delta_qty: Money,
    date: NaiveDate,
    who: &str,
) -> DbResult<Option<i64>> {
    let total_qty: Money = so.lines.iter().map(|l| l.qty_ordered).sum();
    if total_qty.is_zero() || (so.total_amount.is_zero() && so.total_tax.is_zero()) {
        return Ok(None);
    }
    let shipped = so_shipment_sum_on(tx, so.id)?;
    let eff = if delta_qty.is_positive() {
        let remaining = total_qty - shipped;
        if !remaining.is_positive() {
            return Ok(None); // 已发完，超发不重复确认
        }
        delta_qty.min(remaining)
    } else {
        let back = delta_qty.abs().min(shipped);
        if !back.is_positive() {
            return Ok(None); // 未发过货，无从冲回
        }
        back.negated()
    };
    let ratio = eff
        .checked_div(total_qty)
        .ok_or_else(|| fincore::FinError::state("订购总量为零"))?;
    let income = (so.total_amount * ratio).round2();
    let tax = (so.total_tax * ratio).round2();
    let ar = income + tax;
    if income.is_zero() && tax.is_zero() {
        return Ok(None);
    }
    let ret = eff.is_negative();
    let biz = crate::options_of(tx).biz_accounts.clone();
    let period = fincore::Period::from_date(date);
    let no = crate::vouchers::next_no_of(tx, period, "记")?;
    let mut v = fincore::Voucher::new(period, date, "记", no);
    v.prepared_by = who.to_string();
    v.source = fincore::VoucherSource::Business;
    v.memo = if ret {
        format!("销售退货冲回 {}", so.no)
    } else {
        format!("发货确认 {}", so.no)
    };
    let memo = v.memo.clone();
    let ar_aux = fincore::AuxRef {
        customer: Some(so.customer_code.clone()),
        ..Default::default()
    };
    if !ret {
        v.push_entry(fincore::Entry {
            debit: ar,
            aux: ar_aux,
            ..fincore::Entry::new(1, biz.ar.as_str(), memo.as_str())
        });
        v.push_entry(fincore::Entry {
            credit: income,
            ..fincore::Entry::new(2, biz.income.as_str(), memo.as_str())
        });
        if !tax.is_zero() {
            v.push_entry(fincore::Entry {
                credit: tax,
                ..fincore::Entry::new(3, biz.tax_sales.as_str(), memo.as_str())
            });
        }
    } else {
        v.push_entry(fincore::Entry {
            debit: income.abs(),
            ..fincore::Entry::new(1, biz.income.as_str(), memo.as_str())
        });
        if !tax.is_zero() {
            v.push_entry(fincore::Entry {
                debit: tax.abs(),
                ..fincore::Entry::new(2, biz.tax_sales.as_str(), memo.as_str())
            });
        }
        v.push_entry(fincore::Entry {
            credit: ar.abs(),
            aux: ar_aux,
            ..fincore::Entry::new(3, biz.ar.as_str(), memo.as_str())
        });
    }
    v.renumber();
    let vid = crate::vouchers::save_in(tx, &mut v)?;
    Ok(Some(vid))
}
// ===========================================================================

#[derive(Clone, Debug, serde::Serialize)]
pub struct SalesStat {
    pub customer_code: String,
    pub customer_name: String,
    pub order_count: i64,
    pub amount: Money,
}

pub fn sales_stats(db: &Db, period: Period) -> DbResult<Vec<SalesStat>> {
    let orders = crate::scm::so_list(db, period, None)?;
    let mut map: std::collections::BTreeMap<String, SalesStat> = std::collections::BTreeMap::new();
    for o in orders {
        let e = map
            .entry(o.customer_code.clone())
            .or_insert_with(|| SalesStat {
                customer_code: o.customer_code.clone(),
                customer_name: o.customer_name.clone(),
                order_count: 0,
                amount: Money::ZERO,
            });
        e.order_count += 1;
        e.amount += o.total_amount;
    }
    Ok(map.into_values().collect())
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SoTrack {
    pub so_id: i64,
    pub no: String,
    pub customer_name: String,
    pub ordered_qty: Money,
    pub shipped_qty: Money,
    pub rate: Money,
}

pub fn so_execution_track(db: &Db, period: Period) -> DbResult<Vec<SoTrack>> {
    let orders = crate::scm::so_list(db, period, None)?;
    let shipped_sums = so_shipment_sums(db)?;
    let mut out = Vec::new();
    for o in orders {
        if matches!(o.status, crate::scm::SoStatus::Cancelled) {
            continue;
        }
        let ordered: Money = o.lines.iter().map(|l| l.qty_ordered).sum();
        let shipped = shipped_sums.get(&o.id).copied().unwrap_or(Money::ZERO);
        let rate = if ordered.is_zero() {
            Money::ZERO
        } else {
            (shipped.abs() * Money::from_i64(100))
                .checked_div(ordered.abs().inner())
                .expect("ordered 已判非零")
                .round2()
        };
        out.push(SoTrack {
            so_id: o.id,
            no: o.no,
            customer_name: o.customer_name,
            ordered_qty: ordered,
            shipped_qty: shipped,
            rate,
        });
    }
    Ok(out)
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SoReceivable {
    pub so_id: i64,
    pub no: String,
    pub date: String,
    pub ship_date: String,
    pub aging_start: String,
    pub customer_code: String,
    pub customer_name: String,
    pub status: String,
    pub total_amount: Money,
    pub collected: Money,
    pub balance: Money,
    pub pay_days: i64,
    pub overdue_days: i64,
}

/// 谁还欠我钱：所有未作废、未结清的销售订单，按未收金额从大到小排。
///
/// 跨期间——上个月的单还没收完，这个月也要列出来；草稿订单不算数（还没承诺）。
///
/// `overdue_days` 以**发货日**起算账期（没发过货的退回订单日期）：
/// `max(0, 今天 − 账龄起点 − 账期)`。真正的到期日是「发货/开票日 + 账期」，
/// 发货日比订单日期更贴近真实到期日（下单到发货之间那几天不该算客户的账期）。
pub fn so_receivable(db: &Db) -> DbResult<Vec<SoReceivable>> {
    so_receivable_as_of(db, chrono::Local::now().date_naive())
}

/// 内部：以指定「今天」计算账期（测试传固定日期，避免依赖机器时钟）。
fn so_receivable_as_of(db: &Db, today: chrono::NaiveDate) -> DbResult<Vec<SoReceivable>> {
    let mut stmt = db.conn().prepare(
        "SELECT id, no, date, customer_code, customer_name, status, total_amount
         FROM sales_order
         WHERE status NOT IN ('Cancelled','Draft')
         ORDER BY date DESC, id DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            Money::parse_or_zero(&r.get::<_, String>(6)?),
        ))
    })?;
    let pay_days_map = crate::settle::customer_pay_days_map(db)?;
    let sums = so_payment_sums(db)?;
    let ship_dates = so_shipment_dates(db)?;
    let use_invoice = db.options().ar_aging_start.trim() == "invoice";
    let invoice_dates = if use_invoice {
        so_invoice_dates(db)?
    } else {
        std::collections::HashMap::new()
    };
    let mut out = Vec::new();
    for row in rows {
        let (id, no, date, cc, cn, status, total) = row?;
        let collected = sums.get(&id).copied().unwrap_or(Money::ZERO);
        let balance = (total - collected).round2();
        if balance.is_zero() {
            continue; // 已经结清，不进「谁还欠我钱」这张表
        }
        let pay_days = pay_days_map.get(cc.trim()).copied().unwrap_or(0);
        let ship_date = ship_dates.get(&id).cloned().unwrap_or_default();
        // 账龄起点：开票日口径 → 发过票用「最早开票日」；否则发过货用「最早发货日」；
        // 都没发生退回订单日期。
        let aging_start = if use_invoice {
            invoice_dates
                .get(&id)
                .cloned()
                .filter(|d| !d.trim().is_empty())
                .or_else(|| (!ship_date.is_empty()).then(|| ship_date.clone()))
                .unwrap_or_else(|| date.clone())
        } else if ship_date.is_empty() {
            date.clone()
        } else {
            ship_date.clone()
        };
        let age = chrono::NaiveDate::parse_from_str(aging_start.trim(), "%Y-%m-%d")
            .map(|d| (today - d).num_days())
            .unwrap_or(0);
        let overdue_days = (age - pay_days).max(0);
        out.push(SoReceivable {
            so_id: id,
            no,
            date,
            ship_date,
            aging_start: aging_start.clone(),
            customer_code: cc,
            customer_name: cn,
            status: crate::scm::status_from::<crate::scm::SoStatus>(&status)
                .map(|s| s.label().to_string())
                .unwrap_or(status),
            total_amount: total,
            collected,
            balance,
            pay_days,
            overdue_days,
        });
    }
    out.sort_by(|a, b| {
        b.balance
            .cmp(&a.balance)
            .then_with(|| b.so_id.cmp(&a.so_id))
    });
    Ok(out)
}

/// 客户信用额度（辅助档案 props.credit_limit），0 = 未设额度
pub fn customer_credit_limit(db: &Db, customer_code: &str) -> DbResult<Money> {
    let props: Option<String> = db
        .conn()
        .query_row(
            "SELECT props_json FROM aux_entity WHERE kind='customer' AND code=?1",
            [customer_code],
            |r| r.get(0),
        )
        .optional()?;
    let Some(props) = props else {
        return Ok(Money::ZERO);
    };
    let map: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&props).unwrap_or_default();
    Ok(map.get("credit_limit").map(|s| m(s)).unwrap_or(Money::ZERO))
}

/// 某客户买某物料的历史成交价（从**已确认**销售订单明细取，排除草稿和作废单）。
/// 返回 `(上次成交价, 历史最低价)`；没有成交历史时返回 `None`。
/// 供报价单/销售订单开单时带出参考价。
pub fn customer_item_price_history(
    db: &Db,
    customer_code: &str,
    item_code: &str,
) -> DbResult<Option<(Money, Money)>> {
    let mut st = db.conn().prepare(
        "SELECT l.unit_price FROM so_line l JOIN sales_order o ON o.id = l.so_id \
         WHERE o.customer_code = ?1 AND l.item_code = ?2 AND o.status NOT IN ('Cancelled','Draft') \
         ORDER BY o.date DESC, o.id DESC",
    )?;
    let mut prices: Vec<Money> = Vec::new();
    let rows = st.query_map([customer_code, item_code], |r| {
        let s: String = r.get(0)?;
        Ok(Money::parse_or_zero(&s))
    })?;
    for p in rows {
        prices.push(p?);
    }
    let Some(last) = prices.first().copied() else {
        return Ok(None);
    };
    let min = prices.iter().copied().min().unwrap_or(last);
    Ok(Some((last, min)))
}

// ===========================================================================
// 报价单行的成本 / 毛利探针
// ===========================================================================

/// 一行报价的成本与毛利。**只给有「成本作业」权限的人看数字**，
/// HTTP 层会按 `Perm::CostOps` 把金额掩掉，只留两个布尔红灯。
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct LineMargin {
    pub item_code: String,
    pub item_name: String,
    /// 单位成本（每**库存单位**，与 unit_price 同口径）
    pub cost: Money,
    /// 成本来自哪里：`stock` 结存 / `ref` 存货档案参考成本 / `none` 没数据
    pub cost_source: String,
    /// 报价单价（每库存单位，不含税）
    pub price: Money,
    pub margin: Money,
    /// 毛利率（百分数，如 23.50 表示 23.5%）
    pub margin_rate: Money,
    /// 报价低于成本
    pub below_cost: bool,
    /// 报价低于该客户的历史最低成交价
    pub below_history: bool,
    pub last_price: Money,
    pub min_price: Money,
}

/// 取一个物料的单位成本，附带来源标记（`stock` / `ref` / `none`）。
///
/// 顺序是**有讲究的**：先看本期结存单价（尊重该存货自己的计价方法，是账上真实
/// 算出来的成本），结存为 0 才退到存货档案里的「参考成本」（新存货还没入库时
/// 手工填的估算价），两者都没数据才返回 0 并标 `none`。
///
/// 这个顺序被两处共用（报价行毛利、报价工作台的成本面），所以抽出来而不是各写
/// 一遍 —— 两处取值顺序一旦走岔，同一张报价单在列表里显示「赚」、在工作台里
/// 显示「亏」，没人能说清哪个对。
pub fn item_unit_cost(db: &Db, item: &str, period: Period) -> DbResult<(Money, &'static str)> {
    let method = crate::business::item_cost_method_opt(db, item)?
        .unwrap_or(fincore::engine::costing::CostMethod::MovingAverage);
    let from_stock = crate::business::stock_state(db, item, period, method)?.unit_cost();
    if from_stock.is_positive() {
        return Ok((from_stock, "stock"));
    }
    let refc = crate::stdcost::item_ref_cost(db, item);
    if refc.is_positive() {
        return Ok((refc, "ref"));
    }
    Ok((Money::ZERO, "none"))
}

/// 逐行算成本与毛利（P1-5）。
///
/// 成本取值顺序：本期结存单价（尊重该存货自己的计价方法）→ 存货档案
/// 「参考成本」→ 无。三条都取不到时 `cost_source = "none"` 且**不判**
/// `below_cost` —— 新上的账套里存货还没入库，零成本会把每一行都标红，
/// 那样红点就没有信息量了。
///
/// 同一物料只重放一次流水（报价单常出现同规格多行，逐行各算一遍纯属浪费）。
pub fn line_margin(
    db: &Db,
    customer_code: &str,
    period: Period,
    lines: &[QuotationLine],
) -> DbResult<Vec<LineMargin>> {
    let mut costs: std::collections::BTreeMap<String, (Money, &'static str)> =
        std::collections::BTreeMap::new();
    let mut out: Vec<LineMargin> = Vec::with_capacity(lines.len());
    for l in lines {
        // 空物料行也占一位：返回值与入参**逐位对齐**，前端才能按下标把
        // 成本/毛利贴回对应那一行。跳过会让下标错位，红点贴错行。
        if l.item_code.trim().is_empty() {
            out.push(LineMargin::default());
            continue;
        }
        let (cost, source) = match costs.get(&l.item_code) {
            Some(v) => *v,
            None => {
                let v = item_unit_cost(db, &l.item_code, period)?;
                costs.insert(l.item_code.clone(), v);
                v
            }
        };
        let price = l.unit_price;
        let margin = price - cost;
        let margin_rate = if cost.is_positive() {
            (margin.checked_div(cost).unwrap_or(Money::ZERO) * 100i64).round2()
        } else {
            Money::ZERO
        };
        let (last_price, min_price) = customer_item_price_history(db, customer_code, &l.item_code)?
            .unwrap_or((Money::ZERO, Money::ZERO));
        out.push(LineMargin {
            item_code: l.item_code.clone(),
            item_name: l.item_name.clone(),
            cost,
            cost_source: source.to_string(),
            price,
            margin,
            margin_rate,
            below_cost: cost.is_positive() && price < cost,
            below_history: min_price.is_positive() && price < min_price,
            last_price,
            min_price,
        });
    }
    Ok(out)
}

// ===========================================================================
// 报价工作台（P2-8）：一屏给出「最近报价 / 历史成交 / 当前成本」三联
// ===========================================================================

/// 报价单状态文案。`customers.rs` 里那份是私有的，跨模块拿不到 ——
/// 与其把它改成 pub（那会让两个模块互相依赖），不如这里留一份同源的四行。
fn quo_status_text(s: &str) -> &'static str {
    match s {
        "draft" => "草稿",
        "approved" => "已审批",
        "converted" => "已转订单",
        "cancelled" => "已作废",
        _ => "",
    }
}

/// 工作台里一行「最近报价」——只留接电话时真用得到的几列。
///
/// 故意**不带** `memo` / `prepared_by` / 明细全文：这个面板是边打电话边看的，
/// 拖一堆字段进去除了让屏幕更挤没有任何好处，反而会把「上次报多少」埋掉。
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct RecentQuote {
    pub id: i64,
    pub no: String,
    pub date: String,
    pub status: String,
    pub status_label: String,
    pub customer_code: String,
    pub customer_name: String,
    pub item_code: String,
    pub item_name: String,
    pub spec: String,
    pub qty: Money,
    pub unit_price: Money,
    pub tax_rate: Money,
    pub total_incl: Money,
    pub valid_until: String,
    /// 有效期已过（接电话时先说「这价过期了，得重报」）
    pub expired: bool,
    pub line_count: i64,
}

/// 一行「历史成交」——已确认订单里这个物料卖过的最低价/最高价/最近一次。
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct DealHistory {
    pub item_code: String,
    pub item_name: String,
    pub times: i64,
    pub last_date: String,
    pub last_price: Money,
    pub min_price: Money,
    pub max_price: Money,
}

/// 工作台一屏所需的一切。
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct QuoteWorkbench {
    /// 客户筛选生效时的客户编码（空 = 没筛）
    pub customer_code: String,
    pub customer_name: String,
    /// 最近报价（按日期倒序，最多 `limit` 条）
    pub recent: Vec<RecentQuote>,
    /// 历史成交（同一客户 + 物料口径，按最近一次成交倒序）
    pub deals: Vec<DealHistory>,
    /// 当前成本（按物料，`quotes` 里出现过的物料去重）
    pub costs: Vec<LineMargin>,
    /// 每个物料的历史最低价，前端直接拿去比对，不用自己再算
    pub warns: Vec<String>,
}

/// 报价工作台一屏数据（P2-8）。
///
/// 现实场景是「客户打电话来问某个东西多少钱」，所以要的是**一屏**：
/// 这客户上次报的什么价、这货之前卖过他多少钱、现在成本多少。
/// 三个面各查一次，而不是让业务员在「报价列表 / 订单列表 / 存货查询」
/// 三页之间来回切 —— 切页的代价是电话那头等 30 秒。
///
/// `item` 为空时按客户取最近报价；给了 `item` 则只取该物料的报价与成交。
pub fn quote_workbench(
    db: &Db,
    period: Period,
    customer_code: &str,
    item: &str,
    limit: i64,
) -> DbResult<QuoteWorkbench> {
    let limit = limit.clamp(1, 200);
    let cust = customer_code.trim();
    let item = item.trim();
    let mut wb = QuoteWorkbench::default();
    wb.customer_code = cust.to_string();

    // ---- 1) 最近报价 ----
    // 按主表筛（客户 / 期间）后再逐单取明细：明细里 item_code 才是准确的，
    // 主表 item_code 只是首行快照（v62 起多行，快照可能不等于任何一行）。
    let mut sql = format!("SELECT {Q_COLS} FROM quotation WHERE period=?1");
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(period.ymm())];
    if !cust.is_empty() {
        sql.push_str(" AND customer_code=?2");
        params.push(Box::new(cust.to_string()));
    }
    sql.push_str(" ORDER BY date DESC, id DESC LIMIT ?");
    sql.push_str(&(params.len() + 1).to_string());
    params.push(Box::new(limit));
    let mut st = db.conn().prepare(&sql)?;
    let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
    let heads = st
        .query_map(refs.as_slice(), map_quo)?
        .collect::<Result<Vec<_>, _>>()?;
    drop(st);
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    for q in heads {
        if !cust.is_empty() {
            wb.customer_name = q.customer_name.clone();
        }
        let lines = quo_lines(db, q.id)?;
        // 给了物料就只留含该物料的报价单，且只出那一行 —— 打电话问「某某多少钱」
        // 时，把同一张单里别的物料也列出来是噪音。
        let mut picked: Vec<&QuotationLine> = if item.is_empty() {
            lines.iter().collect()
        } else {
            lines.iter().filter(|l| l.item_code == item).collect()
        };
        if picked.is_empty() && !item.is_empty() {
            continue;
        }
        if picked.is_empty() {
            // 老数据（v62 之前）没有明细，退回主表首行快照，别让这些单在
            // 工作台里凭空消失 —— 业务员会以为「这客户从来没报过价」。
            if !item.is_empty() && q.item_code != item {
                continue;
            }
            let expired =
                !q.valid_until.trim().is_empty() && q.valid_until.as_str() < today.as_str();
            wb.recent.push(RecentQuote {
                id: q.id,
                no: q.no.clone(),
                date: q.date.format("%Y-%m-%d").to_string(),
                status: q.status.clone(),
                status_label: quo_status_text(&q.status).to_string(),
                customer_code: q.customer_code.clone(),
                customer_name: q.customer_name.clone(),
                item_code: q.item_code.clone(),
                item_name: q.item_name.clone(),
                spec: q.spec.clone(),
                qty: q.qty,
                unit_price: q.unit_price,
                tax_rate: Money::ZERO,
                total_incl: q.total_incl,
                valid_until: q.valid_until.clone(),
                expired,
                line_count: 1,
            });
            continue;
        }
        let n = picked.len() as i64;
        // 一张单里同物料多行时只出第一行（价格通常相同），但 line_count 报真实条数，
        // 免得业务员以为「就报了这一个」。
        let l = picked.remove(0);
        let expired = !q.valid_until.trim().is_empty() && q.valid_until.as_str() < today.as_str();
        wb.recent.push(RecentQuote {
            id: q.id,
            no: q.no.clone(),
            date: q.date.format("%Y-%m-%d").to_string(),
            status: q.status.clone(),
            status_label: quo_status_text(&q.status).to_string(),
            customer_code: q.customer_code.clone(),
            customer_name: q.customer_name.clone(),
            item_code: l.item_code.clone(),
            item_name: l.item_name.clone(),
            spec: l.spec.clone(),
            qty: l.qty,
            unit_price: l.unit_price,
            tax_rate: l.tax_rate,
            total_incl: l.total,
            valid_until: q.valid_until.clone(),
            expired,
            line_count: n,
        });
    }

    // ---- 2) 历史成交 ----
    if !cust.is_empty() {
        let mut sql = String::from(
            "SELECT l.item_code, l.item_name, COUNT(*), MAX(o.date),              MIN(l.unit_price), MAX(l.unit_price)              FROM so_line l JOIN sales_order o ON o.id = l.so_id              WHERE o.customer_code = ?1 AND o.status NOT IN ('Cancelled','Draft')",
        );
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(cust.to_string())];
        if !item.is_empty() {
            sql.push_str(" AND l.item_code = ?2");
            params.push(Box::new(item.to_string()));
        }
        sql.push_str(" GROUP BY l.item_code, l.item_name ORDER BY MAX(o.date) DESC LIMIT 50");
        let mut st = db.conn().prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
        let rows = st.query_map(refs.as_slice(), |r| {
            let code: String = r.get(0)?;
            let name: String = r.get(1)?;
            let times: i64 = r.get(2)?;
            let last_date: Option<String> = r.get(3)?;
            let min_s: String = r.get(4)?;
            let max_s: String = r.get(5)?;
            Ok(DealHistory {
                item_code: code,
                item_name: name,
                times,
                last_date: last_date.unwrap_or_default(),
                last_price: Money::parse_or_zero(&max_s),
                min_price: Money::parse_or_zero(&min_s),
                max_price: Money::parse_or_zero(&max_s),
            })
        })?;
        for r in rows {
            wb.deals.push(r?);
        }
    }

    // ---- 3) 当前成本 ----
    // 物料来源：最近报价里出现过的 + 明确点名的那个。按首次出现顺序去重。
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut items: Vec<String> = Vec::new();
    if !item.is_empty() {
        items.push(item.to_string());
        seen.insert(item.to_string());
    }
    for r in &wb.recent {
        if !r.item_code.trim().is_empty() && seen.insert(r.item_code.clone()) {
            items.push(r.item_code.clone());
        }
    }
    for code in items {
        let (cost, source) = item_unit_cost(db, &code, period)?;
        let name = wb
            .recent
            .iter()
            .find(|r| r.item_code == code)
            .map(|r| r.item_name.clone())
            .unwrap_or_default();
        // 工作台不谈「这一个报价赚不赚」，只给成本面；毛利率留空（对不上具体单价）。
        wb.costs.push(LineMargin {
            item_code: code,
            item_name: name,
            cost,
            cost_source: source.to_string(),
            ..Default::default()
        });
    }

    // ---- 4) 顺口提示 ----
    // 只给「打了电话会当场被问到」的那几条，别堆成一屏警告。
    for r in &wb.recent {
        if r.expired && !r.status_label.contains("作废") {
            wb.warns.push(format!(
                "报价单 {} 已过有效期（{}），这价不能再直接报",
                r.no, r.valid_until
            ));
        }
    }
    for c in &wb.costs {
        if c.cost_source == "none" {
            wb.warns.push(format!(
                "物料 {} 没有成本数据（未入库也无参考成本），报多少都算不出毛利",
                c.item_code
            ));
        }
    }
    Ok(wb)
}

/// 信用检查：某客户**已确认**订单占用（订单总额 − 已收款）是否超额度。
/// 对标金蝶：草稿订单不占用信用（可自由编辑/废弃），确认起才形成承诺；
/// 返回 (累计占用, 信用额度, 是否超限)。
pub fn credit_check(
    db: &Db,
    customer_code: &str,
    period: Period,
) -> DbResult<(Money, Money, bool)> {
    let limit = customer_credit_limit(db, customer_code)?;
    let orders = crate::scm::so_list(db, period, None)?;
    let sums = so_payment_sums(db)?;
    let mut receivable = Money::ZERO;
    for o in orders.iter().filter(|o| {
        o.customer_code == customer_code
            && !matches!(
                o.status,
                crate::scm::SoStatus::Cancelled | crate::scm::SoStatus::Draft
            )
    }) {
        receivable += o.total_amount;
        receivable -= sums.get(&o.id).copied().unwrap_or(Money::ZERO);
    }
    let over = !limit.is_zero() && receivable > limit;
    Ok((receivable, limit, over))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::mem;

    /// 税率是小数，不是百分数。填 13 必须当场报错 —— 静默算成 1300% 的税额
    /// 会得到一张票面金额看着"挺合理"、却差一百倍的报价单。
    #[test]
    fn tax_rate_above_one_is_rejected() {
        assert!(check_tax_rate(m("0.13")).is_ok());
        assert!(check_tax_rate(m("0")).is_ok());
        assert!(check_tax_rate(m("1")).is_ok());
        let err = check_tax_rate(m("13")).unwrap_err().to_string();
        assert!(err.contains("0.13"), "错误提示要给出正确写法：{err}");
        assert!(err.contains("13"), "错误提示要回显填的值：{err}");
        assert!(check_tax_rate(m("-0.1")).is_err());
    }

    /// 报价单存盘这条链也要拦（不能只在界面上拦，API 直连一样能绕过去）。
    #[test]
    fn quota_save_rejects_percent_tax_rate() {
        let db = mem();
        let p = Period::new(2026, 2).unwrap();
        let mut q = Quotation {
            id: 0,
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: NaiveDate::from_ymd_opt(2026, 2, 3).unwrap(),
            customer_code: "C01".into(),
            customer_name: "客户A".into(),
            status: "draft".into(),
            lines: vec![QuotationLine {
                item_code: "140501".into(),
                qty: m("10"),
                unit_price: m("100"),
                tax_rate: m("13"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let err = quo_save(&db, &mut q).unwrap_err().to_string();
        assert!(err.contains("0.13"), "应提示填小数：{err}");
    }

    #[test]
    fn quotation_flow() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mut q = Quotation {
            id: 0,
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
            customer_code: "C01".into(),
            customer_name: "客户A".into(),
            item_code: "140501".into(),
            item_name: "成品".into(),
            qty: m("50"),
            unit_price: m("20"),
            status: "draft".into(),
            prepared_by: "张三".into(),
            memo: String::new(),
            ..Default::default()
        };
        let id = quo_save(&db, &mut q).unwrap();
        quo_approve(&db, id).unwrap();
        assert_eq!(quo_get(&db, id).unwrap().unwrap().status, "approved");
        assert_eq!(quo_list(&db, p).unwrap().len(), 1);
    }

    /// v62：报价单多行 + 税保真。两行、一行含税一行不含税，
    /// 验证行级价税分离、单据汇总、转订单逐行带税（不再清零）。
    #[test]
    fn quotation_multi_line_keeps_tax_through_to_order() {
        let db = mem();
        let p = Period::new(2026, 2).unwrap();
        let mut q = Quotation {
            id: 0,
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: NaiveDate::from_ymd_opt(2026, 2, 3).unwrap(),
            customer_code: "C09".into(),
            customer_name: "客户九".into(),
            status: "draft".into(),
            prepared_by: "李四".into(),
            round_to: m("0.01"),
            lines: vec![
                // 不含税：100 × 10 = 1000，税 13% = 130，合计 1130
                QuotationLine {
                    item_code: "140501".into(),
                    item_name: "成品".into(),
                    qty: m("10"),
                    unit_price: m("100"),
                    tax_rate: m("0.13"),
                    tax_incl: false,
                    ..Default::default()
                },
                // 含税：含税合计 226，税 = 226×0.13/1.13 = 26.00，不含税 200
                QuotationLine {
                    item_code: "140502".into(),
                    item_name: "半成品".into(),
                    qty: m("2"),
                    unit_price: m("113"),
                    tax_rate: m("0.13"),
                    tax_incl: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let id = quo_save(&db, &mut q).unwrap();
        // 行级金额
        assert_eq!(q.lines[0].amount, m("1000.00"));
        assert_eq!(q.lines[0].tax_amount, m("130.00"));
        assert_eq!(q.lines[0].total, m("1130.00"));
        assert_eq!(q.lines[1].amount, m("200.00"), "含税 226 拆出不含税 200");
        assert_eq!(q.lines[1].tax_amount, m("26.00"));
        assert_eq!(q.lines[1].total, m("226.00"));
        // 单据汇总
        assert_eq!(q.total_amount, m("1200.00"));
        assert_eq!(q.total_tax, m("156.00"));
        assert_eq!(q.total_incl, m("1356.00"));
        // 首行快照
        assert_eq!(q.item_code, "140501");

        // 落库读回一致（行数与金额都不丢）
        let got = quo_get(&db, id).unwrap().unwrap();
        assert_eq!(got.lines.len(), 2);
        assert_eq!(got.lines[1].item_code, "140502");
        assert!(got.lines[1].tax_incl, "含税标记要落库");
        assert_eq!(got.total_incl, m("1356.00"));

        // 审批 → 转订单：逐行带税，tax_rate/tax_amount 不再清零
        quo_approve(&db, id).unwrap();
        let so_id = quo_to_order(&db, id, "李四").unwrap();
        let so = crate::scm::so_get(&db, so_id).unwrap().unwrap();
        assert_eq!(so.lines.len(), 2, "转订单应逐行生成");
        let l0 = so.lines.iter().find(|l| l.item_code == "140501").unwrap();
        assert_eq!(l0.tax_rate, m("0.13"));
        assert_eq!(l0.tax_amount, m("130.00"));
        assert_eq!(l0.amount, m("1000.00"));
        let l1 = so.lines.iter().find(|l| l.item_code == "140502").unwrap();
        assert_eq!(l1.tax_amount, m("26.00"), "含税行的税额也要带进订单");
    }

    /// v62：报价单单据级取整（抹零）。1 元步长向下 → 价税合计抹到整元，差额并入税额。
    #[test]
    fn quotation_round_mode_folds_into_tax_and_stays_balanced() {
        let db = mem();
        let p = Period::new(2026, 3).unwrap();
        let mut q = Quotation {
            id: 0,
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: NaiveDate::from_ymd_opt(2026, 3, 8).unwrap(),
            customer_code: "C10".into(),
            customer_name: "客户十".into(),
            status: "draft".into(),
            round_mode: "down".into(),
            round_to: m("1"),
            lines: vec![QuotationLine {
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty: m("3"),
                unit_price: m("33.33"),
                tax_rate: m("0.13"),
                tax_incl: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        // 3×33.33=99.99，税 13% = 13.00（99.99×0.13=12.9987→13.00），合计 112.99
        // 向下取整到 1 元 → 112.00，差额 -0.99 并入税额
        quo_save(&db, &mut q).unwrap();
        assert_eq!(q.total_incl, m("112.00"), "价税合计抹到整元");
        // 恒等式：不含税 + 税额 == 价税合计
        assert_eq!(
            q.total_amount + q.total_tax,
            q.total_incl,
            "取整后 不含税+税额 必须仍等于价税合计"
        );
    }

    /// v1.8.134：报价行毛利探针 —— 成本取本期结存单价，低于成本 / 低于该客户历史最低价
    /// 分别亮红灯；没有成本数据（新账套、存货还没入库）时**不许**把行标红。
    #[test]
    fn quotation_line_margin_flags_below_cost_and_below_history() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        // 存货 140501：进 10 件 @100 → 结存单价 100
        crate::business::stock_insert(
            &db,
            &crate::business::StockMove {
                id: 0,
                period: p,
                biz_date: NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
                kind: crate::business::StockKind::Purchase,
                item: "140501".into(),
                warehouse: "主仓".into(),
                batch_no: String::new(),
                qty: m("10"),
                price: m("100"),
                amount: m("1000"),
                voucher_id: None,
                memo: String::new(),
            },
        )
        .unwrap();
        // 客户 C01 历史成交 90 元/件（已确认订单才算数）
        let mut so = crate::scm::SalesOrder::new(
            p,
            NaiveDate::from_ymd_opt(2026, 1, 8).unwrap(),
            "C01",
            "客户A",
            "张三",
        );
        so.no = crate::scm::so_next_no(&db, p).unwrap();
        so.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140501".into(),
            item_name: "成品".into(),
            qty_ordered: m("1"),
            qty_shipped: Money::ZERO,
            unit_price: m("90"),
            tax_rate: Money::ZERO,
            amount: m("90"),
            tax_amount: Money::ZERO,
            memo: String::new(),
        });
        let so_id = crate::scm::so_save(&db, &mut so).unwrap();
        crate::scm::so_set_status(&db, so_id, crate::scm::SoStatus::Confirmed).unwrap();

        let lines = vec![
            // 正常：报价 110 > 成本 100 > 历史最低 90
            QuotationLine {
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty: m("1"),
                unit_price: m("110"),
                ..Default::default()
            },
            // 低于成本（80 < 100），也低于历史最低（80 < 90）
            QuotationLine {
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty: m("1"),
                unit_price: m("80"),
                ..Default::default()
            },
            // 95：低于成本 100、高于历史最低 90 —— 只亮第一盏灯
            QuotationLine {
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty: m("1"),
                unit_price: m("95"),
                ..Default::default()
            },
            // 没有成本数据的存货：不许判 below_cost
            QuotationLine {
                item_code: "NOCOST".into(),
                item_name: "新存货".into(),
                qty: m("1"),
                unit_price: m("1"),
                ..Default::default()
            },
        ];
        let rows = line_margin(&db, "C01", p, &lines).unwrap();
        assert_eq!(rows.len(), 4);

        assert_eq!(rows[0].cost, m("100"), "成本取本期结存单价");
        assert_eq!(rows[0].cost_source, "stock");
        assert_eq!(rows[0].margin, m("10"));
        assert_eq!(rows[0].margin_rate, m("10.00"), "10/100 = 10%");
        assert!(!rows[0].below_cost);
        assert!(!rows[0].below_history);
        assert_eq!(rows[0].min_price, m("90"));

        assert_eq!(rows[1].margin, m("-20"));
        assert_eq!(rows[1].margin_rate, m("-20.00"));
        assert!(rows[1].below_cost, "80 低于成本 100");
        assert!(rows[1].below_history, "80 低于历史最低 90");

        assert!(rows[2].below_cost, "95 低于成本 100");
        assert!(!rows[2].below_history, "95 高于历史最低 90");

        assert_eq!(rows[3].cost_source, "none");
        assert_eq!(rows[3].cost, Money::ZERO);
        assert!(!rows[3].below_cost, "没有成本数据时不许把行标红");
        assert!(!rows[3].below_history, "没有历史成交时不许标红");

        // 空物料行也要占一位：否则前端按下标贴毛利会整列错位
        let with_blank = vec![
            QuotationLine {
                item_code: String::new(),
                ..Default::default()
            },
            QuotationLine {
                item_code: "140501".into(),
                qty: m("1"),
                unit_price: m("110"),
                ..Default::default()
            },
        ];
        let m2 = line_margin(&db, "C01", p, &with_blank).unwrap();
        assert_eq!(m2.len(), 2, "空行不能跳过，要占位");
        assert_eq!(m2[0].cost, Money::ZERO);
        assert_eq!(m2[1].cost, m("100"), "第二行必须还是 140501 的成本");
    }

    /// v62：生命周期 —— 草稿可改/可删；已审批不可改不可删、可作废；任意态可复制成新草稿。
    #[test]
    fn quotation_lifecycle_update_delete_cancel_copy() {
        let db = mem();
        let p = Period::new(2026, 4).unwrap();
        let mk = |db: &Db| -> i64 {
            let mut q = Quotation {
                id: 0,
                no: quo_next_no(db, p).unwrap(),
                period: p,
                date: NaiveDate::from_ymd_opt(2026, 4, 1).unwrap(),
                customer_code: "C11".into(),
                customer_name: "客户十一".into(),
                status: "draft".into(),
                round_to: m("0.01"),
                lines: vec![QuotationLine {
                    item_code: "140501".into(),
                    qty: m("1"),
                    unit_price: m("10"),
                    ..Default::default()
                }],
                ..Default::default()
            };
            quo_save(db, &mut q).unwrap()
        };
        // 草稿可改
        let id = mk(&db);
        let mut q = quo_get(&db, id).unwrap().unwrap();
        q.lines[0].unit_price = m("12");
        quo_update(&db, &mut q, "u").unwrap();
        assert_eq!(
            quo_get(&db, id).unwrap().unwrap().lines[0].unit_price,
            m("12")
        );
        // 草稿可删
        quo_delete(&db, id, "u").unwrap();
        assert!(quo_get(&db, id).unwrap().is_none());

        // 审批后不可改、不可删
        let id2 = mk(&db);
        quo_approve(&db, id2).unwrap();
        let mut q2 = quo_get(&db, id2).unwrap().unwrap();
        q2.lines[0].unit_price = m("13");
        assert!(quo_update(&db, &mut q2, "u").is_err(), "已审批不能改");
        assert!(quo_delete(&db, id2, "u").is_err(), "已审批不能删");
        // 已审批可作废
        quo_cancel(&db, id2, "客户取消", "u").unwrap();
        assert_eq!(quo_get(&db, id2).unwrap().unwrap().status, "cancelled");

        // 复制：从已作废单复制出新草稿，原单不动
        let new_id = quo_copy(&db, id2, "u").unwrap();
        let copied = quo_get(&db, new_id).unwrap().unwrap();
        assert_eq!(copied.status, "draft");
        assert_ne!(
            copied.no,
            quo_get(&db, id2).unwrap().unwrap().no,
            "复制要新单号"
        );
        assert_eq!(copied.lines.len(), 1);
        assert_eq!(
            quo_get(&db, id2).unwrap().unwrap().status,
            "cancelled",
            "原单仍是作废"
        );
    }

    #[test]
    fn shipment_payment_track() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mut so = crate::scm::SalesOrder::new(
            p,
            NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
            "C01",
            "客户A",
            "u",
        );
        so.no = crate::scm::so_next_no(&db, p).unwrap();
        so.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140501".into(),
            item_name: "成品".into(),
            qty_ordered: m("100"),
            qty_shipped: m("0"),
            unit_price: m("20"),
            tax_rate: m("0"),
            amount: m("2000"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        let so_id = crate::scm::so_save(&db, &mut so).unwrap();
        so_shipment_add(
            &db,
            so_id,
            p,
            NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
            m("70"),
            "",
        )
        .unwrap();
        so_return_add(
            &db,
            so_id,
            p,
            NaiveDate::from_ymd_opt(2026, 1, 12).unwrap(),
            m("10"),
            "拒收",
        )
        .unwrap();
        so_payment_add(
            &db,
            so_id,
            p,
            NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
            m("1200"),
            "",
        )
        .unwrap();
        assert_eq!(so_shipment_sum(&db, so_id).unwrap(), m("60"));
        assert_eq!(so_payment_sum(&db, so_id).unwrap(), m("1200"));
        let track = so_execution_track(&db, p).unwrap();
        assert_eq!(track[0].shipped_qty, m("60"));
        assert_eq!(track[0].rate, m("60"));
        let stats = sales_stats(&db, p).unwrap();
        assert_eq!(stats[0].amount, m("2000"));
    }

    /// 负库存守卫：默认只提醒（写审计），配成 strong 才拒绝出库。
    ///
    /// 回归背景：库存 10 件时 99999 件照常发货成功，流水里落一行
    /// `sale I01 -99999`，结存直接 -99895，接口返回 200、一个字都不提。
    /// 账上凭空多出几万件负库存，没人知道是哪一步错的。
    fn neg_stock_fixture(db: &Db) -> (i64, Period, NaiveDate) {
        let p = Period::new(2026, 1).unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        // 期初只有 10 件
        crate::business::stock_adjust_full(db, p, d, "NEG01", "", m("10"), m("1000"), "期初")
            .unwrap();
        let mut so = crate::scm::SalesOrder::new(p, d, "C01", "客户A", "u");
        so.no = crate::scm::so_next_no(db, p).unwrap();
        so.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "NEG01".into(),
            item_name: "试制件".into(),
            qty_ordered: m("99999"),
            qty_shipped: m("0"),
            unit_price: m("1"),
            tax_rate: m("0"),
            amount: m("99999"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        let id = crate::scm::so_save(db, &mut so).unwrap();
        crate::scm::so_set_status(db, id, crate::scm::SoStatus::Confirmed).unwrap();
        (id, p, d)
    }

    fn set_neg_stock(db: &Db, v: &str) {
        let mut o = db.options();
        o.negative_stock = v.to_string();
        db.set_options(&o).unwrap();
    }

    #[test]
    fn negative_stock_warns_by_default_but_lets_through() {
        let db = mem();
        let (so_id, p, d) = neg_stock_fixture(&db);
        // 默认（空串）= 只提醒：必须成功，但要有审计记录指出结存会变负
        assert_eq!(db.options().negative_stock, "");
        assert!(so_shipment_all(&db, so_id, p, d, m("99999"), "", "", "u").is_ok());
        let logs = db.recent_logs(20).unwrap();
        assert!(
            logs.iter().any(|l| l.action == "负库存"),
            "默认档必须留下「负库存」审计记录，否则这类错永远浮不上来"
        );
    }

    #[test]
    fn negative_stock_strong_rejects_shipment() {
        let db = mem();
        let (so_id, p, d) = neg_stock_fixture(&db);
        set_neg_stock(&db, "strong");
        let err = so_shipment_all(&db, so_id, p, d, m("99999"), "", "", "u")
            .unwrap_err()
            .to_string();
        assert!(err.contains("库存不足"), "错误要说清原因：{err}");
        assert!(err.contains("NEG01"), "要点名哪个物料：{err}");
        assert!(err.contains("强控"), "要说明是账套参数拦的：{err}");
        // 拒绝时不能留下发货行
        assert!(crate::scm::so_get(&db, so_id).unwrap().unwrap().lines[0]
            .qty_shipped
            .is_zero());
    }

    #[test]
    fn negative_stock_strong_allows_when_enough() {
        let db = mem();
        let (so_id, p, d) = neg_stock_fixture(&db);
        set_neg_stock(&db, "strong");
        // 刚好 10 件 = 结存，可以发（「刚好够」不能被判成不够）
        assert!(so_shipment_all(&db, so_id, p, d, m("10"), "", "", "u").is_ok());
    }

    #[test]
    fn so_shipment_sums_aggregates_across_orders() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let mk_so = |code: &str| {
            let mut so = crate::scm::SalesOrder::new(p, d, code, "客户", "u");
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty_ordered: m("100"),
                qty_shipped: m("0"),
                unit_price: m("20"),
                tax_rate: m("0"),
                amount: m("2000"),
                tax_amount: m("0"),
                memo: String::new(),
            });
            crate::scm::so_save(&db, &mut so).unwrap()
        };
        let so1 = mk_so("C01");
        let so2 = mk_so("C02");
        let _so3 = mk_so("C03");

        so_shipment_add(&db, so1, p, d, m("70"), "").unwrap();
        so_return_add(&db, so1, p, d, m("10"), "拒收").unwrap(); // 净 60
        so_shipment_add(&db, so2, p, d, m("30"), "").unwrap();

        let sums = so_shipment_sums(&db).unwrap();
        assert_eq!(sums.get(&so1).copied().unwrap(), m("60"));
        assert_eq!(sums.get(&so2).copied().unwrap(), m("30"));
        assert_eq!(sums.len(), 2); // so3 没发货，不该出现
    }

    #[test]
    fn so_receivable_lists_unsettled_orders_by_balance() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        // 一张已确认、收了 1200 还欠 800 的单
        let mut so1 = crate::scm::SalesOrder::new(
            p,
            NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
            "C01",
            "客户A",
            "u",
        );
        so1.no = crate::scm::so_next_no(&db, p).unwrap();
        so1.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140501".into(),
            item_name: "成品".into(),
            qty_ordered: m("100"),
            qty_shipped: m("0"),
            unit_price: m("20"),
            tax_rate: m("0"),
            amount: m("2000"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        let so1_id = crate::scm::so_save(&db, &mut so1).unwrap();
        crate::scm::so_set_status(&db, so1_id, crate::scm::SoStatus::Confirmed).unwrap();
        // C01 发过一次货（01-10）：账龄应从发货日起算，而不是订单日期 01-05。
        so_shipment_add(
            &db,
            so1_id,
            p,
            NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
            m("60"),
            "首批发货",
        )
        .unwrap();
        so_payment_add(
            &db,
            so1_id,
            p,
            NaiveDate::from_ymd_opt(2026, 1, 15).unwrap(),
            m("1200"),
            "",
        )
        .unwrap();

        // 一张已确认、一分没收的单（欠 500）
        let mut so2 = crate::scm::SalesOrder::new(
            p,
            NaiveDate::from_ymd_opt(2026, 1, 6).unwrap(),
            "C02",
            "客户B",
            "u",
        );
        so2.no = crate::scm::so_next_no(&db, p).unwrap();
        so2.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140502".into(),
            item_name: "配件".into(),
            qty_ordered: m("10"),
            qty_shipped: m("0"),
            unit_price: m("50"),
            tax_rate: m("0"),
            amount: m("500"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        let so2_id = crate::scm::so_save(&db, &mut so2).unwrap();
        crate::scm::so_set_status(&db, so2_id, crate::scm::SoStatus::Confirmed).unwrap();

        // 一张作废（不算）+ 一张草稿（不承诺、不算）
        let mut so3 = crate::scm::SalesOrder::new(
            p,
            NaiveDate::from_ymd_opt(2026, 1, 7).unwrap(),
            "C03",
            "客户C",
            "u",
        );
        so3.no = crate::scm::so_next_no(&db, p).unwrap();
        so3.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140503".into(),
            item_name: "废件".into(),
            qty_ordered: m("1"),
            qty_shipped: m("0"),
            unit_price: m("999"),
            tax_rate: m("0"),
            amount: m("999"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        let so3_id = crate::scm::so_save(&db, &mut so3).unwrap();
        crate::scm::so_set_status(&db, so3_id, crate::scm::SoStatus::Cancelled).unwrap();

        let mut so4 = crate::scm::SalesOrder::new(
            p,
            NaiveDate::from_ymd_opt(2026, 1, 8).unwrap(),
            "C04",
            "客户D",
            "u",
        );
        so4.no = crate::scm::so_next_no(&db, p).unwrap();
        so4.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140504".into(),
            item_name: "草稿件".into(),
            qty_ordered: m("1"),
            qty_shipped: m("0"),
            unit_price: m("888"),
            tax_rate: m("0"),
            amount: m("888"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        crate::scm::so_save(&db, &mut so4).unwrap(); // 留在 Draft

        // 一张已确认、但钱已经收齐的单（欠 0，不该出现在「谁还欠我钱」里）
        let mut so5 = crate::scm::SalesOrder::new(
            p,
            NaiveDate::from_ymd_opt(2026, 1, 9).unwrap(),
            "C05",
            "客户E",
            "u",
        );
        so5.no = crate::scm::so_next_no(&db, p).unwrap();
        so5.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140505".into(),
            item_name: "已结清件".into(),
            qty_ordered: m("10"),
            qty_shipped: m("0"),
            unit_price: m("30"),
            tax_rate: m("0"),
            amount: m("300"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        let so5_id = crate::scm::so_save(&db, &mut so5).unwrap();
        crate::scm::so_set_status(&db, so5_id, crate::scm::SoStatus::Confirmed).unwrap();
        so_payment_add(
            &db,
            so5_id,
            p,
            NaiveDate::from_ymd_opt(2026, 1, 20).unwrap(),
            m("300"),
            "",
        )
        .unwrap();

        // C01 账期 30 天：账期内的欠款不算逾期；C02 没设账期按 0 天（到期即逾期）
        let mut c01 = fincore::AuxEntity::new(fincore::AuxKind::Customer, "C01", "客户A");
        c01.set_prop(fincore::auxiliary::prop::PAY_DAYS, "30");
        crate::auxs::insert(&db, &c01).unwrap();

        // 固定「今天」= 2026-02-10：
        // C01 发货 01-10（隔 31 天，扣账期 30 → 逾期 1 天），ship_date 应为发货日；
        // C02 没发过货（按订单日期 01-06，隔 35 天，无账期 → 逾期 35 天），ship_date 空。
        let today = NaiveDate::from_ymd_opt(2026, 2, 10).unwrap();
        let rows = so_receivable_as_of(&db, today).unwrap();
        assert_eq!(rows.len(), 2, "只列已确认未结清的两张：{rows:?}");
        assert_eq!(rows[0].customer_code, "C01", "欠得多的排前面");
        assert_eq!(rows[0].total_amount, m("2000"));
        assert_eq!(rows[0].collected, m("1200"));
        assert_eq!(rows[0].balance, m("800"));
        assert_eq!(rows[0].status, "已确认");
        assert_eq!(rows[0].pay_days, 30);
        assert_eq!(rows[0].ship_date, "2026-01-10", "发过货就记发货日");
        assert_eq!(rows[0].overdue_days, 1, "31 天 − 账期 30 = 逾期 1 天");
        assert_eq!(rows[1].customer_code, "C02");
        assert_eq!(rows[1].balance, m("500"));
        assert_eq!(rows[1].pay_days, 0, "没设账期按 0 天");
        assert_eq!(rows[1].ship_date, "", "没发货不填发货日");
        assert_eq!(rows[1].overdue_days, 35, "35 天 − 账期 0 = 逾期 35 天");
    }

    #[test]
    fn so_receivable_does_not_flag_orders_within_pay_days() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        // 账期 30 天，订单日期是「今天」前 2 天 → 账龄 2 天 < 账期 30 → 不算逾期
        let mut c = fincore::AuxEntity::new(fincore::AuxKind::Customer, "C06", "客户F");
        c.set_prop(fincore::auxiliary::prop::PAY_DAYS, "30");
        crate::auxs::insert(&db, &c).unwrap();
        let mut so = crate::scm::SalesOrder::new(
            p,
            NaiveDate::from_ymd_opt(2026, 2, 8).unwrap(),
            "C06",
            "客户F",
            "u",
        );
        so.no = crate::scm::so_next_no(&db, p).unwrap();
        so.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140506".into(),
            item_name: "新品".into(),
            qty_ordered: m("5"),
            qty_shipped: m("0"),
            unit_price: m("20"),
            tax_rate: m("0"),
            amount: m("100"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        let so_id = crate::scm::so_save(&db, &mut so).unwrap();
        crate::scm::so_set_status(&db, so_id, crate::scm::SoStatus::Confirmed).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 2, 10).unwrap();
        let rows = so_receivable_as_of(&db, today).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pay_days, 30);
        assert_eq!(rows[0].overdue_days, 0, "账龄 2 天在账期 30 天内，不算逾期");
    }

    #[test]
    fn so_invoice_dates_maps_earliest_valid_invoice_per_order() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mk = |code: &str| -> i64 {
            let mut so = crate::scm::SalesOrder::new(
                p,
                NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
                code,
                "客户",
                "u",
            );
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty_ordered: m("1"),
                qty_shipped: m("0"),
                unit_price: m("100"),
                tax_rate: m("0"),
                amount: m("100"),
                tax_amount: m("0"),
                memo: String::new(),
            });
            let id = crate::scm::so_save(&db, &mut so).unwrap();
            crate::scm::so_set_status(&db, id, crate::scm::SoStatus::Confirmed).unwrap();
            id
        };
        let so1 = mk("C01");
        let so2 = mk("C02");
        let inv = |so_id: i64, date: &str, status: &str| -> i64 {
            let inv = crate::invoices::Invoice {
                id: 0,
                kind: "out".into(),
                code: String::new(),
                number: format!("INV-{so_id}-{date}"),
                date: date.into(),
                buyer: String::new(),
                seller: String::new(),
                amount_tax: m("0"),
                amount: m("0"),
                tax: m("0"),
                tax_rate: String::new(),
                status: status.into(),
                memo: String::new(),
                attach_id: 0,
                created_by: "t".into(),
                created_at: String::new(),
                parse: Default::default(),
                updated_at: String::new(),
            };
            let id = crate::invoices::insert(&db, &inv, "t").unwrap();
            crate::docflow::link_add(&db, "so", so_id, "invoice", id, "test").unwrap();
            id
        };
        inv(so1, "2026-01-25", "pending");
        inv(so1, "2026-01-15", "rejected"); // 作废的应被排除
        inv(so1, "2026-01-20", "verified");
        let map = so_invoice_dates(&db).unwrap();
        assert_eq!(map.get(&so1).map(String::as_str), Some("2026-01-20"));
        assert!(
            !map.contains_key(&so2),
            "没开过票的订单不该出现在开票日表里"
        );
    }

    #[test]
    fn so_uninvoiced_count_only_flags_shipped_orders_without_valid_invoice() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mk = |code: &str| -> i64 {
            let mut so = crate::scm::SalesOrder::new(
                p,
                NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
                code,
                "客户",
                "u",
            );
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty_ordered: m("1"),
                qty_shipped: m("0"),
                unit_price: m("100"),
                tax_rate: m("0"),
                amount: m("100"),
                tax_amount: m("0"),
                memo: String::new(),
            });
            let id = crate::scm::so_save(&db, &mut so).unwrap();
            crate::scm::so_set_status(&db, id, crate::scm::SoStatus::Confirmed).unwrap();
            id
        };
        let ship = |so_id: i64| {
            so_shipment_add(
                &db,
                so_id,
                p,
                NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
                m("1"),
                "发",
            )
            .unwrap();
        };
        let inv = |so_id: i64, date: &str, status: &str| {
            let inv = crate::invoices::Invoice {
                id: 0,
                kind: "out".into(),
                code: String::new(),
                number: format!("INV-{so_id}-{date}"),
                date: date.into(),
                buyer: String::new(),
                seller: String::new(),
                amount_tax: m("0"),
                amount: m("0"),
                tax: m("0"),
                tax_rate: String::new(),
                status: status.into(),
                memo: String::new(),
                attach_id: 0,
                created_by: "t".into(),
                created_at: String::new(),
                parse: Default::default(),
                updated_at: String::new(),
            };
            let id = crate::invoices::insert(&db, &inv, "t").unwrap();
            crate::docflow::link_add(&db, "so", so_id, "invoice", id, "test").unwrap();
            id
        };
        // so1：已发货、没开票 → 算待开发票
        let so1 = mk("C01");
        ship(so1);
        // so2：已发货、只有一张作废发票 → 仍算待开发票（得重开）
        let so2 = mk("C02");
        ship(so2);
        inv(so2, "2026-01-12", "rejected");
        // so3：已发货、有有效发票 → 不算
        let so3 = mk("C03");
        ship(so3);
        inv(so3, "2026-01-13", "verified");
        // so4：没发货 → 不算（还没到开票那一步）
        let _so4 = mk("C04");

        assert_eq!(
            so_uninvoiced_count(&db).unwrap(),
            2,
            "只有 so1 和 so2 待开发票"
        );
    }

    #[test]
    fn so_uninvoiced_oldest_ship_returns_earliest_among_uninvoiced() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mk = |code: &str| -> i64 {
            let mut so = crate::scm::SalesOrder::new(
                p,
                NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
                code,
                "客户",
                "u",
            );
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty_ordered: m("1"),
                qty_shipped: m("0"),
                unit_price: m("100"),
                tax_rate: m("0"),
                amount: m("100"),
                tax_amount: m("0"),
                memo: String::new(),
            });
            let id = crate::scm::so_save(&db, &mut so).unwrap();
            crate::scm::so_set_status(&db, id, crate::scm::SoStatus::Confirmed).unwrap();
            id
        };
        let ship = |so_id: i64, date: &str| {
            so_shipment_add(
                &db,
                so_id,
                p,
                NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
                m("1"),
                "发",
            )
            .unwrap();
        };
        // so1 1-10 发货、so2 1-08 发货，都没开票 → 最早发货是 1-08
        let so1 = mk("C01");
        ship(so1, "2026-01-10");
        let so2 = mk("C02");
        ship(so2, "2026-01-08");
        assert_eq!(
            so_uninvoiced_oldest_ship(&db).unwrap().as_deref(),
            Some("2026-01-08"),
            "应返回最早一批发货日期"
        );
        // 给 so2 补一张有效发票后，最早发货退回到 so1 的 1-10
        let inv = crate::invoices::Invoice {
            id: 0,
            kind: "out".into(),
            code: String::new(),
            number: "INV-C02".into(),
            date: "2026-01-20".into(),
            buyer: String::new(),
            seller: String::new(),
            amount_tax: m("0"),
            amount: m("0"),
            tax: m("0"),
            tax_rate: String::new(),
            status: "verified".into(),
            memo: String::new(),
            attach_id: 0,
            created_by: "t".into(),
            created_at: String::new(),
            parse: Default::default(),
            updated_at: String::new(),
        };
        let iid = crate::invoices::insert(&db, &inv, "t").unwrap();
        crate::docflow::link_add(&db, "so", so2, "invoice", iid, "test").unwrap();
        assert_eq!(
            so_uninvoiced_oldest_ship(&db).unwrap().as_deref(),
            Some("2026-01-10"),
            "so2 开票后最早发货退回 so1"
        );
        // 全开票后 → None
        let inv2 = crate::invoices::Invoice {
            number: "INV-C01".into(),
            ..inv.clone()
        };
        let iid2 = crate::invoices::insert(&db, &inv2, "t").unwrap();
        crate::docflow::link_add(&db, "so", so1, "invoice", iid2, "test").unwrap();
        assert_eq!(
            so_uninvoiced_oldest_ship(&db).unwrap(),
            None,
            "全开票后无待开发票订单"
        );
    }

    #[test]
    fn so_receivable_ages_from_invoice_when_configured() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mut opts = db.options();
        opts.ar_aging_start = "invoice".to_string();
        db.set_options(&opts).unwrap();

        let mk = |code: &str, date: NaiveDate| -> i64 {
            let mut so = crate::scm::SalesOrder::new(p, date, code, "客户", "u");
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty_ordered: m("10"),
                qty_shipped: m("0"),
                unit_price: m("10"),
                tax_rate: m("0"),
                amount: m("100"),
                tax_amount: m("0"),
                memo: String::new(),
            });
            let id = crate::scm::so_save(&db, &mut so).unwrap();
            crate::scm::so_set_status(&db, id, crate::scm::SoStatus::Confirmed).unwrap();
            id
        };
        // so1：有发货（01-10）也有开票（01-25）→ 从开票日 01-25 起算
        let so1 = mk("C01", NaiveDate::from_ymd_opt(2026, 1, 5).unwrap());
        so_shipment_add(
            &db,
            so1,
            p,
            NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
            m("6"),
            "发",
        )
        .unwrap();
        let inv = crate::invoices::Invoice {
            id: 0,
            kind: "out".into(),
            code: String::new(),
            number: "INV-1".into(),
            date: "2026-01-25".into(),
            buyer: String::new(),
            seller: String::new(),
            amount_tax: m("0"),
            amount: m("0"),
            tax: m("0"),
            tax_rate: String::new(),
            status: "verified".into(),
            memo: String::new(),
            attach_id: 0,
            created_by: "t".into(),
            created_at: String::new(),
            parse: Default::default(),
            updated_at: String::new(),
        };
        let inv_id = crate::invoices::insert(&db, &inv, "t").unwrap();
        crate::docflow::link_add(&db, "so", so1, "invoice", inv_id, "test").unwrap();

        // so2：有发货（01-12）但没开票 → 退回发货日 01-12 起算
        let so2 = mk("C02", NaiveDate::from_ymd_opt(2026, 1, 6).unwrap());
        so_shipment_add(
            &db,
            so2,
            p,
            NaiveDate::from_ymd_opt(2026, 1, 12).unwrap(),
            m("6"),
            "发",
        )
        .unwrap();

        // so3：既没发货也没开票 → 退回订单日 01-08 起算
        let _so3 = mk("C03", NaiveDate::from_ymd_opt(2026, 1, 8).unwrap());

        let today = NaiveDate::from_ymd_opt(2026, 2, 10).unwrap();
        let rows = so_receivable_as_of(&db, today).unwrap();
        let by_code = |code: &str| rows.iter().find(|r| r.customer_code == code).unwrap();
        let r1 = by_code("C01");
        assert_eq!(r1.aging_start, "2026-01-25");
        assert_eq!(r1.overdue_days, 16, "02-10 − 01-25 = 16 天（无账期）");
        let r2 = by_code("C02");
        assert_eq!(r2.aging_start, "2026-01-12");
        assert_eq!(r2.overdue_days, 29, "02-10 − 01-12 = 29 天");
        let r3 = by_code("C03");
        assert_eq!(r3.aging_start, "2026-01-08");
        assert_eq!(r3.overdue_days, 33, "02-10 − 01-08 = 33 天");
    }

    #[test]
    fn so_payment_sums_aggregates_multiple_payments() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mk = |code: &str, name: &str| -> i64 {
            let mut so = crate::scm::SalesOrder::new(
                p,
                NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
                code,
                name,
                "u",
            );
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty_ordered: m("1"),
                qty_shipped: m("0"),
                unit_price: m("100"),
                tax_rate: m("0"),
                amount: m("100"),
                tax_amount: m("0"),
                memo: String::new(),
            });
            crate::scm::so_save(&db, &mut so).unwrap()
        };
        let so1 = mk("C01", "客户A");
        let so2 = mk("C02", "客户B");
        let so3 = mk("C03", "客户C");
        let d = NaiveDate::from_ymd_opt(2026, 1, 15).unwrap();
        so_payment_add(&db, so1, p, d, m("1200"), "").unwrap();
        so_payment_add(&db, so1, p, d, m("300"), "").unwrap();
        so_payment_add(&db, so2, p, d, m("500"), "").unwrap();
        let sums = so_payment_sums(&db).unwrap();
        assert_eq!(sums.get(&so1).copied(), Some(m("1500")));
        assert_eq!(sums.get(&so2).copied(), Some(m("500")));
        assert_eq!(sums.get(&so3), None, "没收过款的单不进汇总表");
    }

    #[test]
    fn customer_item_price_history_returns_last_and_min() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mk = |code: &str, item: &str, price: &str, date: &str, status: crate::scm::SoStatus| {
            let mut so = crate::scm::SalesOrder::new(
                p,
                NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
                code,
                "客户",
                "u",
            );
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: item.into(),
                item_name: "成品".into(),
                qty_ordered: m("1"),
                qty_shipped: m("0"),
                unit_price: m(price),
                tax_rate: m("0"),
                amount: m(price),
                tax_amount: m("0"),
                memo: String::new(),
            });
            let id = crate::scm::so_save(&db, &mut so).unwrap();
            crate::scm::so_set_status(&db, id, status).unwrap();
            id
        };
        // C01 买 140501 的历史：1-05 价 100、1-20 价 80（最低）、1-25 价 90（上次成交）
        mk(
            "C01",
            "140501",
            "100",
            "2026-01-05",
            crate::scm::SoStatus::Confirmed,
        );
        mk(
            "C01",
            "140501",
            "80",
            "2026-01-20",
            crate::scm::SoStatus::Confirmed,
        );
        mk(
            "C01",
            "140501",
            "90",
            "2026-01-25",
            crate::scm::SoStatus::Confirmed,
        );
        // 草稿和作废的不算成交
        mk(
            "C01",
            "140501",
            "5",
            "2026-01-30",
            crate::scm::SoStatus::Draft,
        );
        mk(
            "C01",
            "140501",
            "5",
            "2026-01-31",
            crate::scm::SoStatus::Cancelled,
        );
        // 别的客户/别的物料不影响
        mk(
            "C02",
            "140501",
            "999",
            "2026-01-25",
            crate::scm::SoStatus::Confirmed,
        );
        mk(
            "C01",
            "140502",
            "999",
            "2026-01-25",
            crate::scm::SoStatus::Confirmed,
        );

        let (last, min) = customer_item_price_history(&db, "C01", "140501")
            .unwrap()
            .expect("应有成交历史");
        assert_eq!(last, m("90"), "上次成交价 = 最近一张已确认单");
        assert_eq!(min, m("80"), "历史最低价 = 所有已确认单里的最小单价");
        assert!(
            customer_item_price_history(&db, "C03", "140501")
                .unwrap()
                .is_none(),
            "没成交过的客户应返回 None"
        );
    }

    #[test]
    fn quo_print_memo_summarizes_the_locked_snapshot() {
        let q = Quotation {
            item_code: "140501".into(),
            item_name: "成品".into(),
            spec: "1250*250*3".into(),
            calc_qty: "7.02".into(),
            calc_unit: "㎡".into(),
            process: "硬质氧化".into(),
            memo: "加急".into(),
            ..Default::default()
        };
        let s = quo_print_memo(&q);
        assert!(s.contains("规格 1250*250*3"), "缺规格：{s}");
        assert!(s.contains("折合 7.02 ㎡"), "缺折合：{s}");
        assert!(s.contains("工艺 硬质氧化"), "缺工艺：{s}");
        assert!(s.contains("加急"), "缺原备注：{s}");
        // 空字段一律不进说明，全空就是空串（老单子/手填价）
        let empty = Quotation {
            item_code: "140501".into(),
            ..Default::default()
        };
        assert_eq!(quo_print_memo(&empty), "");
    }

    #[test]
    fn quote_workbench_gives_three_faces_in_one_call() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        // 往来单位 + 物料（客户名用于展示）
        //
        // 两张报价单：一张过期的（明细两行，一行是本物料），一张新报的
        let mut expired = Quotation {
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: "2026-01-05".parse().unwrap(),
            customer_code: "C01".into(),
            customer_name: "客户甲".into(),
            status: "approved".into(),
            valid_until: "2026-01-20".into(),
            lines: vec![
                QuotationLine {
                    item_code: "140501".into(),
                    item_name: "成品".into(),
                    spec: "1250*250*3".into(),
                    qty: m("300"),
                    unit_price: m("0.28"),
                    tax_rate: m("0.13"),
                    ..Default::default()
                },
                QuotationLine {
                    item_code: "140502".into(),
                    item_name: "别的东西".into(),
                    qty: m("10"),
                    unit_price: m("99"),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let eid = quo_save(&db, &mut expired).unwrap();
        let mut fresh = Quotation {
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: "2026-01-25".parse().unwrap(),
            customer_code: "C01".into(),
            customer_name: "客户甲".into(),
            status: "draft".into(),
            valid_until: "".into(),
            lines: vec![QuotationLine {
                item_code: "140501".into(),
                item_name: "成品".into(),
                spec: "1250*250*3".into(),
                qty: m("500"),
                unit_price: m("0.30"),
                tax_rate: m("0.13"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let fid = quo_save(&db, &mut fresh).unwrap();

        // 历史成交：老订单卖过 0.26 / 0.31
        let mk_so = |price: &str, date: &str, dump: bool| {
            let mut so = crate::scm::SalesOrder::new(
                p,
                NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
                "C01",
                "客户甲",
                "u",
            );
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty_ordered: m("100"),
                qty_shipped: m("0"),
                unit_price: m(price),
                tax_rate: m("0"),
                amount: m(price),
                tax_amount: m("0"),
                memo: String::new(),
            });
            let id = crate::scm::so_save(&db, &mut so).unwrap();
            // 草稿单停在 Draft（不该被当成成交）；其余推进到 Confirmed
            if !dump {
                crate::scm::so_set_status(&db, id, crate::scm::SoStatus::Confirmed).unwrap();
            }
        };
        mk_so("0.26", "2026-01-10", false);
        mk_so("0.31", "2026-01-20", false);
        // 草稿单 + 作废单各一张，价高得离谱：如果被算进成交，最低/最高价会明显走样
        mk_so("9.99", "2026-01-22", true);
        {
            let mut so = crate::scm::SalesOrder::new(
                p,
                NaiveDate::parse_from_str("2026-01-23", "%Y-%m-%d").unwrap(),
                "C01",
                "客户甲",
                "u",
            );
            so.no = crate::scm::so_next_no(&db, p).unwrap();
            so.lines.push(crate::scm::SoLine {
                id: 0,
                so_id: 0,
                item_code: "140501".into(),
                item_name: "成品".into(),
                qty_ordered: m("1"),
                qty_shipped: m("0"),
                unit_price: m("88.88"),
                tax_rate: m("0"),
                amount: m("88.88"),
                tax_amount: m("0"),
                memo: String::new(),
            });
            let id = crate::scm::so_save(&db, &mut so).unwrap();
            crate::scm::so_set_status(&db, id, crate::scm::SoStatus::Cancelled).unwrap();
        }

        let wb = quote_workbench(&db, p, "C01", "", 20).unwrap();
        assert_eq!(wb.customer_name, "客户甲", "客户名要带出来");
        assert_eq!(wb.recent.len(), 2, "两张报价都要在");
        assert!(
            wb.recent.iter().all(|r| r.customer_name == "客户甲"),
            "每条最近报价也要带客户名（只剩编码，接电话时认不出是谁）：{wb:?}"
        );
        assert_eq!(wb.recent[0].id, fid, "按日期倒序：新报在前");
        assert_eq!(wb.recent[1].id, eid);
        assert_eq!(wb.recent[1].line_count, 2, "过期那张是两行明细");
        assert!(wb.recent[1].expired, "2026-01-20 已过期");
        assert!(!wb.recent[0].expired, "没写有效期 = 长期有效，不算过期");
        assert!(
            wb.recent[1].unit_price == m("0.28"),
            "要取明细里那一行的价，不是主表快照"
        );

        // 历史成交
        let d = wb
            .deals
            .iter()
            .find(|d| d.item_code == "140501")
            .expect("应有成交历史");
        assert_eq!(d.times, 2, "草稿单和作废单都不算成交");
        assert_eq!(d.min_price, m("0.26"));
        assert_eq!(
            d.max_price,
            m("0.31"),
            "草稿单 9.99 / 作废单 88.88 若被算进来，最高价会离谱"
        );
        assert_eq!(
            d.last_date, "2026-01-20",
            "最近一次成交日期（草稿/作废的日期不能顶上来）"
        );

        // 成本面：按物料去重，本物料在
        assert!(
            wb.costs.iter().any(|c| c.item_code == "140501"),
            "成本面要含最近报价里出现过的物料"
        );

        // 只问一个物料：把别的物料挡住
        let wb2 = quote_workbench(&db, p, "C01", "140501", 20).unwrap();
        assert_eq!(wb2.recent.len(), 2, "两张单都含 140501");
        assert!(
            wb2.deals.iter().all(|d| d.item_code == "140501"),
            "点名物料后成交只出该物料"
        );
        let wb3 = quote_workbench(&db, p, "C01", "140999", 20).unwrap();
        assert!(wb3.recent.is_empty(), "没报过的物料不该出现在工作台");

        // 没筛客户：全账套最近报价，客户名字段留空
        let wb4 = quote_workbench(&db, p, "", "", 20).unwrap();
        assert_eq!(wb4.customer_name, "", "没筛客户时不该显示某个客户名");
        assert!(wb4.recent.len() >= 2);
    }

    /// 老数据兜底：v62 之前的报价单没有明细行，工作台不能把它们漏掉。
    #[test]
    fn quote_workbench_falls_back_to_head_snapshot_for_old_quotes() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        // 直接按「无明细」形态存一张（quo_save 会给空明细的单补首行兜底，
        // 所以这里手动插主表，模拟 v62 之前的存量数据）
        db.conn()
            .execute(
                "INSERT INTO quotation(no,period,date,customer_code,customer_name,\
                 item_code,item_name,qty,unit_price,status,prepared_by,memo,\
                 total_amount,total_tax,total_incl,valid_until,round_mode,round_to) \
                 VALUES('BJ202601-777',?1,'2026-01-08','C01','客户甲','140501','成品',\
                 '10','0.28','approved','','','2.80','0','2.80','','','0.01')",
                rusqlite::params![p.ymm()],
            )
            .unwrap();
        let wb = quote_workbench(&db, p, "C01", "", 20).unwrap();
        assert_eq!(wb.recent.len(), 1, "无明细的存量单也要出现在工作台：{wb:?}");
        let r = &wb.recent[0];
        assert_eq!(r.item_code, "140501");
        assert_eq!(r.unit_price, m("0.28"));
        assert_eq!(r.line_count, 1, "无明细按 1 行算");
        assert_eq!(r.date, "2026-01-08");
    }

    /// 成本拿不到时要说清「算不出毛利」，而不是悄悄按 0 算成 100% 毛利。
    #[test]
    fn quote_workbench_warns_when_cost_is_unknown() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let mut q = Quotation {
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: "2026-01-05".parse().unwrap(),
            customer_code: "C01".into(),
            customer_name: "客户甲".into(),
            lines: vec![QuotationLine {
                item_code: "NOPE01".into(),
                item_name: "没入过库的新货".into(),
                qty: m("1"),
                unit_price: m("10"),
                ..Default::default()
            }],
            ..Default::default()
        };
        quo_save(&db, &mut q).unwrap();
        let wb = quote_workbench(&db, p, "C01", "", 20).unwrap();
        let c = wb
            .costs
            .iter()
            .find(|c| c.item_code == "NOPE01")
            .expect("成本面要含这个物料");
        assert_eq!(c.cost_source, "none", "没数据要老实标 none");
        assert!(
            wb.warns
                .iter()
                .any(|w| w.contains("NOPE01") && w.contains("算不出毛利")),
            "要提示算不出毛利，别让人误以为毛利 100%：{:?}",
            wb.warns
        );
    }

    #[test]
    fn quotation_reconcile_flags_price_drift() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        // 报价单 1：0.28 一件 × 300 → 转订单后被改成 0.31
        let mut q1 = Quotation {
            id: 0,
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
            customer_code: "C01".into(),
            customer_name: "客户甲".into(),
            item_code: "MB01".into(),
            item_name: "铝件".into(),
            qty: m("300"),
            unit_price: m("0.28"),
            status: "draft".into(),
            prepared_by: "张三".into(),
            memo: String::new(),
            ..Default::default()
        };
        let q1_id = quo_save(&db, &mut q1).unwrap();
        quo_approve(&db, q1_id).unwrap();
        let so_id = quo_to_order(&db, q1_id, "张三").unwrap();
        let mut so = crate::scm::so_get(&db, so_id).unwrap().unwrap();
        so.lines[0].unit_price = m("0.31");
        so.lines[0].amount = (so.lines[0].qty_ordered * so.lines[0].unit_price).round2();
        crate::scm::so_save(&db, &mut so).unwrap();

        // 报价单 2：已审批但还没转订单
        let mut q2 = Quotation {
            id: 0,
            no: quo_next_no(&db, p).unwrap(),
            period: p,
            date: NaiveDate::from_ymd_opt(2026, 1, 6).unwrap(),
            customer_code: "C02".into(),
            customer_name: "客户乙".into(),
            item_code: "MB02".into(),
            item_name: "钢件".into(),
            qty: m("100"),
            unit_price: m("0.50"),
            status: "approved".into(),
            prepared_by: "张三".into(),
            memo: String::new(),
            ..Default::default()
        };
        quo_save(&db, &mut q2).unwrap();

        let rows = quo_reconcile(&db, p).unwrap();
        assert_eq!(rows.len(), 2);
        // 新单在前
        let r2 = &rows[0];
        assert_eq!(r2.quo_no, q2.no);
        assert_eq!(r2.so_id, 0);
        assert!(r2.diff.is_zero() && r2.diff_amount.is_zero());
        let r1 = &rows[1];
        assert_eq!(r1.quo_no, q1.no);
        assert_eq!(r1.so_id, so_id);
        assert_eq!(r1.quo_price, m("0.28"));
        assert_eq!(r1.so_price, m("0.31"));
        assert_eq!(r1.diff, m("0.03"));
        assert_eq!(r1.quo_amount, m("84.00"));
        assert_eq!(r1.so_amount, m("93.00"));
        assert_eq!(r1.diff_amount, m("9.00"));
    }

    /// 款到发货闸门：累计口径、含税口径、三档参数。
    ///
    /// 造一张 10 件 / 单价 100 / 税率 13% 的订单（含税 1130），
    /// 用来验证「已收多少」与「已确认多少收入（含税）」的比较。
    fn prepay_fixture(db: &Db) -> (i64, Period, NaiveDate) {
        let p = Period::new(2026, 1).unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        let mut so = crate::scm::SalesOrder::new(p, d, "C01", "客户A", "u");
        so.no = crate::scm::so_next_no(db, p).unwrap();
        so.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140501".into(),
            item_name: "成品".into(),
            qty_ordered: m("10"),
            qty_shipped: m("0"),
            unit_price: m("100"),
            tax_rate: m("0.13"),
            amount: m("1000"),
            tax_amount: m("130"),
            memo: String::new(),
        });
        let id = crate::scm::so_save(db, &mut so).unwrap();
        crate::scm::so_set_status(db, id, crate::scm::SoStatus::Confirmed).unwrap();
        (id, p, d)
    }

    fn set_gate(db: &Db, v: &str) {
        let mut o = db.options();
        o.prepay_gate = v.to_string();
        db.set_options(&o).unwrap();
    }

    #[test]
    fn prepay_gate_off_by_default_lets_everything_through() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        // 一分钱没收，默认（空串）也该放行
        assert_eq!(db.options().prepay_gate, "");
        let (rid, _) = so_shipment_all(&db, so_id, p, d, m("4"), "", "", "u").unwrap();
        assert!(rid > 0);
        // 显式 off 同样放行
        set_gate(&db, "off");
        let r = so_shipment_all(&db, so_id, p, d, m("4"), "", "", "u");
        assert!(
            r.is_ok(),
            "第二次发货应放行，实际: {:?}",
            r.err().map(|e| e.to_string())
        );
    }

    #[test]
    fn prepay_gate_strong_blocks_shipment_until_paid() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        set_gate(&db, "strong");
        // 4 件 = 含税 452，一分没收 → 拒绝
        let err = so_shipment_all(&db, so_id, p, d, m("4"), "", "", "u").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("收款不足"), "错误信息应说清原因：{msg}");
        assert!(msg.contains("452"), "应报出本次要确认的含税金额：{msg}");
        // 拒绝时**不该**留下任何写入：既没发货行，也没凭证
        assert!(so_shipment_sum(&db, so_id).unwrap().is_zero());
        // 收 452 → 够发了
        so_payment_add(&db, so_id, p, d, m("452"), "预付").unwrap();
        let (rid, ivid) = so_shipment_all(&db, so_id, p, d, m("4"), "", "", "u").unwrap();
        assert!(rid > 0);
        assert!(ivid.is_some(), "收款够了就该正常确认收入");
    }

    #[test]
    fn prepay_gate_is_cumulative_not_per_shipment() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        set_gate(&db, "strong");
        // 先收 226（= 2 件的含税），发 2 件 —— 单次比也是够的
        so_payment_add(&db, so_id, p, d, m("226"), "预付1").unwrap();
        so_shipment_all(&db, so_id, p, d, m("2"), "", "", "u").unwrap();
        // 再发 2 件：单次看只要 226，已收 226 —— 按单次比会放行；
        // 但累计已确认 452、已收 226，缺口 226，必须拦
        let err = so_shipment_all(&db, so_id, p, d, m("2"), "", "", "u").unwrap_err();
        assert!(err.to_string().contains("收款不足"), "{err}");
        assert_eq!(
            so_shipment_sum(&db, so_id).unwrap(),
            m("2"),
            "被拦下的不该记发货"
        );
    }

    #[test]
    fn prepay_gate_warn_logs_but_lets_through() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        set_gate(&db, "warn");
        let (rid, _) = so_shipment_all(&db, so_id, p, d, m("4"), "", "", "u").unwrap();
        assert!(rid > 0, "warn 档必须放行");
        let logs = db.recent_logs(20).unwrap();
        assert!(
            logs.iter()
                .any(|l| l.action == "款到发货提醒" && l.detail.contains("收款不足")),
            "warn 档要留一条审计日志，实际：{:?}",
            logs.iter().map(|l| &l.action).collect::<Vec<_>>()
        );
    }

    #[test]
    fn prepay_gate_compares_tax_inclusive_amounts() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        set_gate(&db, "strong");
        // 不含税要 4 件 = 400，含税 452。只收 400 时按不含税比会放行，
        // 按含税比必须拦——收款额是客户实付的含税钱。
        so_payment_add(&db, so_id, p, d, m("400"), "预付").unwrap();
        let err = so_shipment_all(&db, so_id, p, d, m("4"), "", "", "u").unwrap_err();
        assert!(
            err.to_string().contains("452"),
            "应按含税 452 报缺口：{err}"
        );
    }

    #[test]
    fn prepay_gate_ignores_order_without_amount() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 1, 5).unwrap();
        // 金额为零的订单（赠品/样品）没有「收多少钱」的概念，不能拦
        let mut so = crate::scm::SalesOrder::new(p, d, "C01", "客户A", "u");
        so.no = crate::scm::so_next_no(&db, p).unwrap();
        so.lines.push(crate::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: "140501".into(),
            item_name: "样品".into(),
            qty_ordered: m("2"),
            qty_shipped: m("0"),
            unit_price: m("0"),
            tax_rate: m("0"),
            amount: m("0"),
            tax_amount: m("0"),
            memo: String::new(),
        });
        let id = crate::scm::so_save(&db, &mut so).unwrap();
        crate::scm::so_set_status(&db, id, crate::scm::SoStatus::Confirmed).unwrap();
        set_gate(&db, "strong");
        assert!(so_shipment_all(&db, id, p, d, m("2"), "", "", "u").is_ok());
    }

    #[test]
    fn prepay_gate_check_on_plain_shipment_path_too() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        set_gate(&db, "strong");
        // 桌面端走的是 so_shipment_add（纯流水、不出凭证），闸门同样要生效，
        // 否则「换个入口就能绕过风控」
        assert!(so_shipment_add(&db, so_id, p, d, m("4"), "").is_err());
        so_payment_add(&db, so_id, p, d, m("452"), "预付").unwrap();
        assert!(so_shipment_add(&db, so_id, p, d, m("4"), "").is_ok());
    }

    /// 三条通知 3+3+4，先发 2 件：只该占掉第一条的 2/3，剩下两条一动不动。
    /// 老实现会把第一条整条置 shipped，通知与实际出库从此脱钩。
    #[test]
    fn notice_allocation_claims_partially_instead_of_whole_notice() {
        let db = mem();
        let (so_id, _p, d) = prepay_fixture(&db);
        let n1 = notice_create(&db, so_id, m("3"), d, "", "u").unwrap();
        let n2 = notice_create(&db, so_id, m("3"), d, "", "u").unwrap();
        let n3 = notice_create(&db, so_id, m("4"), d, "", "u").unwrap();

        let got = notice_fulfill_on_shipment(&db, so_id, m("2")).unwrap();
        assert_eq!(got, m("2"), "2 件全被通知认领");

        let rows = notice_list(&db).unwrap();
        let by_id = |id: i64| rows.iter().find(|n| n.id == id).unwrap().clone();
        let a = by_id(n1);
        assert_eq!(a.qty_done, m("2"), "第一条只占 2 件，不该整条完成");
        assert_eq!(a.status, "pending", "没占满就必须还是待发");
        assert_eq!(by_id(n2).qty_done, m("0"));
        assert_eq!(by_id(n2).status, "pending");
        assert_eq!(by_id(n3).status, "pending");
    }

    /// 继续发：占满第一条 → 置 shipped 并滚到第二条；跨通知的一次发货要拆开占用
    #[test]
    fn notice_allocation_rolls_forward_across_notices() {
        let db = mem();
        let (so_id, _p, d) = prepay_fixture(&db);
        let n1 = notice_create(&db, so_id, m("3"), d, "", "u").unwrap();
        let n2 = notice_create(&db, so_id, m("3"), d, "", "u").unwrap();
        let n3 = notice_create(&db, so_id, m("4"), d, "", "u").unwrap();

        notice_fulfill_on_shipment(&db, so_id, m("2")).unwrap();
        // 再发 3 件：补满第一条 1 件，第二条吃 2 件
        let got = notice_fulfill_on_shipment(&db, so_id, m("3")).unwrap();
        assert_eq!(got, m("3"));

        let rows = notice_list(&db).unwrap();
        let by_id = |id: i64| rows.iter().find(|n| n.id == id).unwrap().clone();
        assert_eq!(by_id(n1).qty_done, m("3"));
        assert_eq!(by_id(n1).status, "shipped", "占满了才置已发");
        assert_eq!(by_id(n2).qty_done, m("2"));
        assert_eq!(by_id(n2).status, "pending");
        assert_eq!(by_id(n3).qty_done, m("0"));

        // 发满剩下 5 件：第二条补 1、第三条吃 4
        assert_eq!(
            notice_fulfill_on_shipment(&db, so_id, m("5")).unwrap(),
            m("5")
        );
        let rows = notice_list(&db).unwrap();
        let by_id = |id: i64| rows.iter().find(|n| n.id == id).unwrap().clone();
        assert_eq!(by_id(n2).status, "shipped");
        assert_eq!(by_id(n3).status, "shipped");
        // 全部占满后再发，没有通知可认领，返回 0 而不是报错
        assert_eq!(
            notice_fulfill_on_shipment(&db, so_id, m("1")).unwrap(),
            Money::ZERO
        );
    }

    /// 出库与通知占用必须同事务：仓库不存在导致出库失败时，通知一件都不能被占
    #[test]
    fn notice_allocation_rolls_back_with_failed_shipment() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        let n1 = notice_create(&db, so_id, m("3"), d, "", "u").unwrap();

        // 「不存在的仓」会让 stock_sale_in 报错，整笔事务回滚
        let err = so_shipment_all(&db, so_id, p, d, m("2"), "", "不存在的仓", "u");
        assert!(err.is_err(), "仓库不存在应当失败：{err:?}");

        let rows = notice_list(&db).unwrap();
        let a = rows.iter().find(|n| n.id == n1).unwrap();
        assert_eq!(a.qty_done, m("0"), "出库失败时通知不能被占用");
        assert_eq!(a.status, "pending");
        // 发货流水同样不能留下
        assert_eq!(so_shipment_sum(&db, so_id).unwrap(), Money::ZERO);
    }

    /// 桌面端走纯流水入口（so_shipment_add）发货时，通知同样要按数量占用。
    /// 不占的话桌面端发完货、通知还一条条挂在待发列表里，仓管会重复备货。
    #[test]
    fn notice_allocation_runs_on_plain_shipment_path() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        let n1 = notice_create(&db, so_id, m("10"), d, "", "u").unwrap();
        so_shipment_add(&db, so_id, p, d, m("3"), "桌面端发货").unwrap();
        let rows = notice_list(&db).unwrap();
        let a = rows.iter().find(|n| n.id == n1).unwrap();
        assert_eq!(a.qty_done, m("3"), "纯流水入口也要占用通知");
        assert_eq!(a.status, "pending", "10 件只发 3，不能置已发");
    }

    /// 走完整发货链路（so_shipment_all）时通知也会被占用，而不是只有直调函数生效
    #[test]
    fn notice_allocation_runs_inside_shipment_transaction() {
        let db = mem();
        let (so_id, p, d) = prepay_fixture(&db);
        let n1 = notice_create(&db, so_id, m("10"), d, "", "u").unwrap();
        so_shipment_all(&db, so_id, p, d, m("4"), "", "", "u").unwrap();
        let rows = notice_list(&db).unwrap();
        let a = rows.iter().find(|n| n.id == n1).unwrap();
        assert_eq!(a.qty_done, m("4"), "全链路发货要占用通知");
        assert_eq!(a.status, "pending", "10 件只发了 4，不能置已发");
    }

    #[test]
    fn credit_check_basic() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        // 未设额度 → 不超限
        let (recv, limit, over) = credit_check(&db, "C01", p).unwrap();
        assert_eq!(limit, m("0"));
        assert_eq!(recv, m("0"));
        assert!(!over);
    }
}
