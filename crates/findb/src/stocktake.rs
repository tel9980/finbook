//! 存货盘点（对标金蝶库存盘点）：盘点单按仓库**快照账面** + 录入实盘 → 应用时
//! 生成 其他入库 / 其他出库 流水，并按「差异 × 标准价」生成盘盈盘亏凭证
//! （借/贷 1901 待处理财产损溢）。金额口径 = 计价配置的标准价：未配置标准价时
//! 只调库存流水、不出凭证（响应里说明）。v1：草稿可删；**已应用盘点单不可删**
//! （冲回请做反向盘点单）；已应用单的凭证删除后单据仍保持 applied（流水已生效）。

use chrono::NaiveDate;
use fincore::{Entry, Money, Period, Voucher, VoucherSource};
use rusqlite::OptionalExtension;

use crate::{Db, DbResult};

fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 盘点单
#[derive(Clone, Debug, serde::Serialize)]
pub struct StockCount {
    pub id: i64,
    pub no: String,
    pub period: Period,
    pub date: NaiveDate,
    /// 空 = 全部仓库合计
    pub warehouse: String,
    pub memo: String,
    /// draft=草稿 / applied=已应用（流水与凭证已生成）
    pub status: String,
    pub voucher_id: Option<i64>,
    pub applied_at: String,
    pub created_by: String,
    pub created_at: String,
    /// 明细（list/get 填充）
    #[serde(default)]
    pub lines: Vec<StockCountLine>,
}

/// 盘点明细行
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct StockCountLine {
    pub id: i64,
    pub count_id: i64,
    pub item: String,
    /// 批次号（空 = 整仓口径，v25 批次盘点）
    pub batch_no: String,
    pub book_qty: Money,
    pub count_qty: Money,
    pub memo: String,
}

impl StockCountLine {
    /// 差异 = 实盘 − 账面（正=盘盈，负=盘亏）
    pub fn diff(&self) -> Money {
        self.count_qty - self.book_qty
    }
}

const C_COLS: &str =
    "id,no,period,date,warehouse,memo,status,voucher_id,applied_at,created_by,created_at";
const L_COLS: &str = "id,count_id,item,batch_no,book_qty,count_qty,memo";

fn map_count(r: &rusqlite::Row) -> rusqlite::Result<StockCount> {
    let d: String = r.get(3)?;
    Ok(StockCount {
        id: r.get(0)?,
        no: r.get(1)?,
        period: Period::from_ymm(r.get(2)?),
        date: NaiveDate::parse_from_str(&d, "%Y-%m-%d")
            .unwrap_or_else(|_| NaiveDate::from_ymd_opt(1977, 1, 1).unwrap()),
        warehouse: r.get(4)?,
        memo: r.get(5)?,
        status: r.get(6)?,
        voucher_id: r.get(7)?,
        applied_at: r.get(8)?,
        created_by: r.get(9)?,
        created_at: r.get(10)?,
        lines: Vec::new(),
    })
}

fn map_line(r: &rusqlite::Row) -> rusqlite::Result<StockCountLine> {
    Ok(StockCountLine {
        id: r.get(0)?,
        count_id: r.get(1)?,
        item: r.get(2)?,
        batch_no: r.get(3)?,
        book_qty: Money::parse_or_zero(&r.get::<_, String>(4)?),
        count_qty: Money::parse_or_zero(&r.get::<_, String>(5)?),
        memo: r.get(6)?,
    })
}

/// 某存货在指定仓库的账面数量（warehouse 空 = 全部仓库合计）
fn book_qty(db: &Db, item: &str, warehouse: &str) -> DbResult<Money> {
    let rows = crate::inventory2::warehouse_stock(db, item)?;
    if warehouse.is_empty() {
        Ok(rows.iter().map(|w| w.qty).sum())
    } else {
        Ok(rows
            .iter()
            .find(|w| w.warehouse == warehouse)
            .map(|w| w.qty)
            .unwrap_or(Money::ZERO))
    }
}

/// 某存货+批次在指定仓库的账面数量（warehouse 空 = 全部仓库合计）。
/// 出负入正的净额即余额——逐行取文本再汇总（与 batch_balance 同模式，避免 SUM 类型亲和问题）。
fn batch_book_qty(db: &Db, item: &str, batch_no: &str, warehouse: &str) -> DbResult<Money> {
    let mut st = db.conn().prepare(
        "SELECT qty FROM stock_move WHERE item=?1 AND batch_no=?2 AND (?3='' OR warehouse=?3)",
    )?;
    let rows = st
        .query_map(rusqlite::params![item, batch_no, warehouse], |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.iter().map(|s| Money::parse_or_zero(s)).sum())
}

/// 盘点单列表（含明细）
pub fn count_list(db: &Db) -> DbResult<Vec<StockCount>> {
    let mut st = db.conn().prepare(&format!(
        "SELECT {C_COLS} FROM inv_count ORDER BY date DESC, id DESC"
    ))?;
    let mut items = st
        .query_map([], map_count)?
        .collect::<Result<Vec<_>, _>>()?;
    for c in &mut items {
        c.lines = count_lines(db, c.id)?;
    }
    Ok(items)
}

fn count_lines(db: &Db, count_id: i64) -> DbResult<Vec<StockCountLine>> {
    let mut st = db.conn().prepare(&format!(
        "SELECT {L_COLS} FROM inv_count_line WHERE count_id=?1 ORDER BY id"
    ))?;
    let rows = st
        .query_map([count_id], map_line)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// 新建盘点单：服务端按仓库快照每个存货的账面数量（快照与写入同一时刻点读取）。
/// 返回 (id, 单号)。
pub fn count_create(
    db: &Db,
    period: Period,
    date: NaiveDate,
    warehouse: &str,
    memo: &str,
    lines: &[(String, String, Money, String)],
    who: &str,
) -> DbResult<(i64, String)> {
    if lines.is_empty() {
        return Err(fincore::FinError::msg("盘点单至少一行存货").into());
    }
    // 仓库要分两件事看：
    // - **快照口径**沿用原样：「空 = 全部仓库合计」（前端仓库框一直是这么提示的）
    // - **落库口径**必须是真实编码：空串写进 `stock_move.warehouse` 之后，
    //   「分仓结存」会把它显示成一个叫「默认仓」的假仓库，与真正的「01 主仓」
    //   分成两行；盘点单自己存的 warehouse 也是空串，事后说不清盘的是哪个仓。
    let snapshot_wh = warehouse;
    let warehouse = &crate::warehouse::resolve(db, warehouse)?;
    // 实盘数量不能是负数：盘点是「数出来有多少」，数出来最少是 0。
    // 负数不是盘点结果，是录错了（或把盘亏数量理解成了「要减多少」）。
    // 放过去会直接造出负库存，而盘点是最容易绕过其它守卫的入口。
    for (item, _, count_qty, _) in lines {
        if count_qty.is_negative() {
            return Err(fincore::FinError::msg(format!(
                "存货 {item} 的实盘数量填了负数 {count_qty}。\
                 盘点填的是「实际数出多少」，最少是 0；\
                 要盘亏请填实际数量（例如账面 10、实盘 8 → 填 8）"
            ))
            .into());
        }
    }
    // 先快照账面（事务外读，随后写入同一事务——时点一致）；批次行按流水净额快照
    let snaps: Vec<(String, String, Money, Money, String)> = lines
        .iter()
        .map(|(item, batch_no, count_qty, lmemo)| {
            let book = if batch_no.trim().is_empty() {
                book_qty(db, item, snapshot_wh)?
            } else {
                batch_book_qty(db, item, batch_no.trim(), snapshot_wh)?
            };
            Ok((
                item.clone(),
                batch_no.trim().to_string(),
                book,
                *count_qty,
                lmemo.clone(),
            ))
        })
        .collect::<DbResult<Vec<_>>>()?;
    let no = format!(
        "PD{}{}",
        date.format("%y%m%d"),
        chrono::Local::now().format("%H%M%S")
    );
    let tx = db.write_tx()?;
    tx.execute(
        "INSERT INTO inv_count(no,period,date,warehouse,memo,status,created_by,created_at)
         VALUES(?1,?2,?3,?4,?5,'draft',?6,?7)",
        rusqlite::params![
            no,
            period.ymm(),
            date.format("%Y-%m-%d").to_string(),
            warehouse,
            memo,
            who,
            now()
        ],
    )?;
    let id = tx.last_insert_rowid();
    for (item, batch_no, book, count_qty, lmemo) in &snaps {
        tx.execute(
            "INSERT INTO inv_count_line(count_id,item,batch_no,book_qty,count_qty,memo)
             VALUES(?1,?2,?3,?4,?5,?6)",
            rusqlite::params![
                id,
                item,
                batch_no,
                crate::money_param(*book),
                crate::money_param(*count_qty),
                lmemo
            ],
        )?;
    }
    tx.commit()?;
    Ok((id, no))
}

/// 删除盘点单：仅草稿可删（已应用的流水与凭证已生效，冲回请做反向盘点）
pub fn count_delete(db: &Db, id: i64) -> DbResult<()> {
    let doc = count_get(db, id)?.ok_or_else(|| fincore::FinError::not_found("盘点单"))?;
    if doc.status != "draft" {
        return Err(
            fincore::FinError::state("已应用的盘点单不可删除（如需冲回请做反向盘点单）").into(),
        );
    }
    let tx = db.write_tx()?;
    tx.execute("DELETE FROM inv_count_line WHERE count_id=?1", [id])?;
    tx.execute("DELETE FROM inv_count WHERE id=?1", [id])?;
    tx.commit()?;
    Ok(())
}

pub fn count_get(db: &Db, id: i64) -> DbResult<Option<StockCount>> {
    let mut st = db
        .conn()
        .prepare(&format!("SELECT {C_COLS} FROM inv_count WHERE id=?1"))?;
    let mut doc = st.query_row([id], map_count).optional()?;
    if let Some(c) = doc.as_mut() {
        c.lines = count_lines(db, c.id)?;
    }
    Ok(doc)
}

struct DiffRow {
    item: String,
    /// 批次号（空 = 整仓口径）
    batch_no: String,
    diff: Money,
    /// 差异 × 单价（见 `count_cost`）
    value: Money,
}

/// 盘点用的单价：先看计价配置里的标准价，没配就退回该存货的真实单位成本。
///
/// 曾经只用 `item_standard_cost`，没配标准价就取 0 —— 于是盘亏 2 件时「数量从
/// 100 变 98、金额一分没减」，存货还是按 100 件的钱挂在账上，存货与总账从这一刻
/// 起永远差一笔，而且盘点单上还写着「未配置标准价，仅调整库存流水」，看上去像
/// 是正常行为。实际单位成本本来就能算出来（移动加权/参考成本），没有理由不用。
fn count_cost(db: &Db, item: &str, period: Period) -> Money {
    let std = crate::business::item_standard_cost(db, item).unwrap_or(Money::ZERO);
    if std.is_positive() {
        return std;
    }
    crate::sales::item_unit_cost(db, item, period)
        .map(|(c, _)| c)
        .unwrap_or(Money::ZERO)
}

/// 应用盘点单：逐差异行生成 其他入库/其他出库 流水；价值（差异×标准价）≠0 时
/// 同事务生成盘盈盘亏凭证（借/贷 1901，存货腿逐行带 item 辅助与数量/单价）。
/// 返回 (id, 凭证 id?, 价值合计)。并发防重：仅 draft 可应用（条件更新）。
pub fn count_apply(db: &Db, id: i64, who: &str) -> DbResult<(i64, Option<i64>, Money)> {
    let doc = count_get(db, id)?.ok_or_else(|| fincore::FinError::not_found("盘点单"))?;
    if doc.status != "draft" {
        return Err(fincore::FinError::state("盘点单已应用").into());
    }
    if doc.lines.is_empty() {
        return Err(fincore::FinError::msg("盘点单没有明细行").into());
    }
    let rows: Vec<DiffRow> = doc
        .lines
        .iter()
        .filter(|l| !l.diff().is_zero())
        .map(|l| {
            let std = count_cost(db, &l.item, doc.period);
            DiffRow {
                item: l.item.clone(),
                batch_no: l.batch_no.clone(),
                diff: l.diff(),
                value: (l.diff().abs() * std).round2(),
            }
        })
        .collect();
    if rows.is_empty() {
        return Err(fincore::FinError::msg("实盘与账面一致，无需应用").into());
    }
    let gain: Money = rows
        .iter()
        .filter(|r| r.diff.is_positive())
        .map(|r| r.value)
        .sum();
    let loss: Money = rows
        .iter()
        .filter(|r| r.diff.is_negative())
        .map(|r| r.value)
        .sum();

    // 盘盈盘亏凭证腿（价值≠0 才出；金额口径=标准价，与计价配置一致时无口径差）
    let memo = format!("盘点盈亏 {}", doc.no);
    let mut legs: Vec<Entry> = Vec::new();
    let mut ln: i32 = 1;
    for r in rows.iter().filter(|r| r.diff.is_positive()) {
        legs.push(crate::scm2::estimate_item_entry_qty(
            db, &r.item, r.value, r.diff, &memo, ln, true,
        ));
        ln += 1;
    }
    if !gain.is_zero() {
        legs.push(Entry {
            credit: gain,
            ..Entry::new(ln, "1901", &memo)
        });
        ln += 1;
    }
    if !loss.is_zero() {
        legs.push(Entry {
            debit: loss,
            ..Entry::new(ln, "1901", &memo)
        });
        ln += 1;
    }
    for r in rows.iter().filter(|r| r.diff.is_negative()) {
        // 数量只填绝对值：方向由借贷方表达（借方=盘盈、贷方=盘亏），
        // 与 `validate_entry` 的全仓口径一致；填负数会触发「数量不该为负」的提醒。
        legs.push(crate::scm2::estimate_item_entry_qty(
            db,
            &r.item,
            r.value,
            r.diff.abs(),
            &memo,
            ln,
            false,
        ));
        ln += 1;
    }

    let tx = db.write_tx()?;
    // 本次写出的流水 id，稍后要回填 voucher_id
    let mut move_ids: Vec<i64> = Vec::new();
    // 库存流水：盘盈=其他入库(qty 正) / 盘亏=其他出库(qty 负，出库行数量为负的全仓约定)
    for r in &rows {
        let kind = if r.diff.is_positive() {
            crate::business::StockKind::OtherIn
        } else {
            crate::business::StockKind::OtherOut
        };
        // 单价=标准价，金额必须跟着落库。
        //
        // 曾经这里写 `amount: Money::ZERO`，注释说「由计价引擎按 qty×price 入账」——
        // 但计价引擎（`stock_summary`）**只回写 `StockKind::Sale` 行的 amount**，
        // 盘盈盘亏是 other_in / other_out，永远等不到回写。结果是数量减了、金额
        // 一分没动：`存货核算↔总账对账`（stock_move.amount 汇总 vs 存货辅助余额）
        // 立刻报差异，而凭证是照「差异×标准价」出的，账面上两边明明都对。
        // 金额口径与凭证腿一致：出库为负（全仓「入库正、出库负」的约定），
        // 所以直接用带符号的 diff × std，不做 abs。
        let std = count_cost(db, &r.item, doc.period);
        let amount = (r.diff * std).round2();
        let mid = crate::business::stock_insert_of(
            &tx,
            &crate::business::StockMove {
                id: 0,
                period: doc.period,
                biz_date: doc.date,
                kind,
                item: r.item.clone(),
                warehouse: doc.warehouse.clone(),
                batch_no: r.batch_no.clone(),
                qty: r.diff,
                price: std,
                amount,
                voucher_id: None,
                memo: format!("盘点 {}", doc.no),
            },
        )?;
        move_ids.push(mid);
        // 盘盈行带批次 → 批次不存在则建档（主仓 = 单据仓库；批次全仓唯一，OR IGNORE 防重）
        if !r.batch_no.is_empty() && r.diff.is_positive() {
            tx.execute(
                "INSERT OR IGNORE INTO stock_batch(item,batch_no,warehouse,memo,created_by,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                rusqlite::params![
                    r.item,
                    r.batch_no,
                    doc.warehouse,
                    format!("盘点盘盈 {}", doc.no),
                    who,
                    now()
                ],
            )?;
        }
    }
    // 盘盈盘亏凭证（总价值>0 才出）
    let total_value = gain + loss;
    let vid = if total_value.is_positive() {
        let no = crate::vouchers::next_no_of(&tx, doc.period, "记")?;
        let mut v = Voucher::new(doc.period, doc.date, "记", no);
        v.prepared_by = who.to_string();
        v.source = VoucherSource::Business;
        v.memo = memo.clone();
        for leg in legs {
            v.push_entry(leg);
        }
        v.renumber();
        Some(crate::vouchers::save_in(&tx, &mut v)?)
    } else {
        None
    };
    // 回填流水 → 凭证的指针。
    //
    // 不填的话，「业务单据尚未生成凭证」这项检查（`stock_move.voucher_id IS NULL`）
    // 会把刚出过凭证的盘点单一律算成没出凭证，报表上永远挂着「尚有 N 笔未生成凭证」。
    // 同一账套里 landedcost 早就这么做了，其它业务模块（领料/完工/发货）也一起补上。
    if let Some(vid) = vid {
        crate::business::stock_link_voucher(&tx, &move_ids, vid)?;
    }
    let n = tx.execute(
        "UPDATE inv_count SET status='applied', voucher_id=?2, applied_at=?3
         WHERE id=?1 AND status='draft'",
        rusqlite::params![id, vid, now()],
    )?;
    if n == 0 {
        return Err(fincore::FinError::state("盘点单状态已变化（可能已被应用）").into());
    }
    tx.commit()?;
    Ok((id, vid, total_value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::mem;

    fn m(s: &str) -> Money {
        Money::parse(s).unwrap()
    }
    fn d(y: i32, mo: u32, dd: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, mo, dd).unwrap()
    }

    fn seed_stock(db: &Db, item: &str, qty: Money, price: Money) {
        crate::business::stock_insert(
            db,
            &crate::business::StockMove {
                id: 0,
                period: Period::new(2026, 1).unwrap(),
                biz_date: d(2026, 1, 2),
                kind: crate::business::StockKind::Purchase,
                item: item.to_string(),
                warehouse: String::new(),
                batch_no: String::new(),
                qty,
                price,
                amount: (qty * price).round2(),
                voucher_id: None,
                memo: "期初入库".to_string(),
            },
        )
        .unwrap();
    }

    /// 实盘数量填负数必须拒。
    ///
    /// 回归背景：实盘数量直接当差异算，负数会被当成「再减一批」，
    /// 落成 `other_out qty=-150`，账面 95 直接盘成 -50 —— 盘点是最容易
    /// 绕过负库存守卫的入口（强控开着也拦不住）。盘点填的是「数出多少」，
    /// 数出来最少是 0，负数一定是录错了。
    #[test]
    fn count_create_rejects_negative_counted_qty() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        seed_stock(&db, "P001", m("20"), m("10"));
        let e = count_create(
            &db,
            p,
            d(2026, 1, 10),
            "01",
            "负数盘点",
            &[("P001".to_string(), String::new(), m("-50"), String::new())],
            "测试员",
        )
        .unwrap_err();
        let msg = format!("{e:?}");
        assert!(msg.contains("实盘数量填了负数"), "实际 {msg}");
        assert!(msg.contains("P001"), "要点名是哪个物料，实际 {msg}");
    }

    /// 盘点单的仓库要落成真实编码，不能把空串写进流水。
    #[test]
    fn count_create_resolves_blank_warehouse_on_stock_moves() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        seed_stock(&db, "P002", m("20"), m("10"));
        let (id, _) = count_create(
            &db,
            p,
            d(2026, 1, 10),
            "",
            "空仓盘点",
            &[("P002".to_string(), String::new(), m("15"), String::new())],
            "测试员",
        )
        .unwrap();
        count_apply(&db, id, "测试员").unwrap();
        let wh: String = db
            .conn()
            .query_row(
                "SELECT warehouse FROM stock_move WHERE item='P002' AND kind='other_out'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!wh.trim().is_empty(), "盘点流水仓库不能是空串，实际 {wh:?}");
        assert!(
            crate::warehouse::list(&db)
                .unwrap()
                .iter()
                .any(|w| w.code == wh),
            "落库仓库 {wh:?} 必须是仓库档案里真实存在的编码"
        );
    }

    /// 盘点流水的 amount 必须跟着差异落库（曾经恒为 0）。
    ///
    /// 回归背景：`count_apply` 写流水时 `amount: Money::ZERO`，注释说「由计价引擎
    /// 按 qty×price 入账」，但计价引擎（`stock_summary`）只回写 `StockKind::Sale`
    /// 行，盘盈盘亏是 other_in / other_out，永远等不到回写。结果是数量减了、
    /// 金额一分没动，「存货核算↔总账对账」立刻报差异 —— 而凭证是照
    /// 「差异×标准价」出的，两边账面上明明都对，用户根本查不出是谁错了。
    #[test]
    fn count_apply_writes_amount_on_stock_moves() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        seed_stock(&db, "P010", m("20"), m("10"));
        crate::business::item_cost_method_set(&db, "P010", Some("moving_average"), m("10"))
            .unwrap();
        let (id, _) = count_create(
            &db,
            p,
            d(2026, 1, 10),
            "",
            "盘亏落金额",
            &[("P010".to_string(), String::new(), m("15"), String::new())],
            "u",
        )
        .unwrap();
        count_apply(&db, id, "u").unwrap();
        // 出库行：qty=-5、amount 必须是 -50（入正出负），不能是 0
        let (qty, amount): (String, String) = db
            .conn()
            .query_row(
                "SELECT qty, amount FROM stock_move WHERE item='P010' AND kind='other_out'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            Money::parse_or_zero(&qty),
            m("-5"),
            "数量应为 -5，实际 {qty}"
        );
        assert_eq!(
            Money::parse_or_zero(&amount),
            m("-50"),
            "流水金额必须跟着差异落库（入正出负），实际 {amount}"
        );
    }

    /// 盘盈也要落正金额，且分录数量要用真实差异数量（不是 1）。
    #[test]
    fn count_apply_gain_writes_amount_and_real_qty() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        seed_stock(&db, "P011", m("20"), m("10"));
        crate::business::item_cost_method_set(&db, "P011", Some("moving_average"), m("10"))
            .unwrap();
        let (id, _) = count_create(
            &db,
            p,
            d(2026, 1, 10),
            "",
            "盘盈落金额",
            &[("P011".to_string(), String::new(), m("26"), String::new())],
            "u",
        )
        .unwrap();
        let (_, vid, value) = count_apply(&db, id, "u").unwrap();
        assert_eq!(value, m("60"), "盘盈价值 = 6×10");
        let amount: String = db
            .conn()
            .query_row(
                "SELECT amount FROM stock_move WHERE item='P011' AND kind='other_in'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            Money::parse_or_zero(&amount),
            m("60"),
            "盘盈流水金额应为 60"
        );
        // 凭证的存货腿数量应是真实的 6 件，不是 1 件
        let v = crate::vouchers::get(&db, vid.unwrap()).unwrap().unwrap();
        let item_leg = v
            .entries
            .iter()
            .find(|e| e.aux.item.as_deref() == Some("P011"))
            .expect("应有存货腿");
        assert_eq!(
            item_leg.qty,
            Some(m("6")),
            "存货腿数量应是真实差异 6 件，实际 {:?}",
            item_leg.qty
        );
    }

    /// 存货档案里配了「存货科目」就记到那个科目，不能一律回退材料科目。
    ///
    /// 回归背景：账套只有一个 `biz_accounts.material`（默认 140301 原材料），
    /// 盘亏产成品也记 140301 —— 存货科目余额表上 140301 凭空多一笔、140501 没减。
    /// 辅助核算按 item 汇总所以对账表对得上，**科目明细账却是错的**。
    #[test]
    fn count_apply_uses_item_inv_account_when_configured() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        seed_stock(&db, "P012", m("20"), m("10"));
        crate::business::item_cost_method_set(&db, "P012", Some("moving_average"), m("10"))
            .unwrap();
        // 建存货档案并配存货科目 = 1405（库存商品）
        let mut ent = fincore::AuxEntity::new(fincore::AuxKind::Item, "P012", "产成品P012");
        ent.props
            .insert("inv_account".to_string(), "140501".to_string());
        crate::auxs::insert(&db, &ent).unwrap();
        let (id, _) = count_create(
            &db,
            p,
            d(2026, 1, 10),
            "",
            "盘亏产成品",
            &[("P012".to_string(), String::new(), m("18"), String::new())],
            "u",
        )
        .unwrap();
        let (_, vid, _) = count_apply(&db, id, "u").unwrap();
        let v = crate::vouchers::get(&db, vid.unwrap()).unwrap().unwrap();
        let item_leg = v
            .entries
            .iter()
            .find(|e| e.aux.item.as_deref() == Some("P012"))
            .expect("应有存货腿");
        assert_eq!(
            item_leg.account_code, "140501",
            "配了存货科目就得记 140501，不能回退材料科目"
        );
    }

    #[test]
    fn count_cost_falls_back_to_real_unit_cost() {
        // 没配标准价、但账上有真实单位成本时，盘亏必须按真实成本减金额，
        // 否则「数量减了、钱没减」，存货永远挂在盘亏前的金额上。
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        let item = "CC1";
        crate::business::stock_insert(
            &db,
            &crate::business::StockMove {
                id: 0,
                period: p,
                biz_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
                kind: crate::business::StockKind::Purchase,
                item: item.to_string(),
                warehouse: "01".to_string(),
                batch_no: String::new(),
                qty: Money::parse("100").unwrap(),
                price: Money::parse("50").unwrap(),
                amount: Money::parse("5000").unwrap(),
                voucher_id: None,
                memo: String::new(),
            },
        )
        .unwrap();
        assert_eq!(count_cost(&db, item, p), Money::parse("50").unwrap());

        // 配了标准价就以标准价为准（重估场景）
        crate::business::item_cost_method_set(&db, item, None, Money::parse("56").unwrap())
            .unwrap();
        assert_eq!(count_cost(&db, item, p), Money::parse("56").unwrap());
    }

    #[test]
    fn count_apply_loss_gain_and_guards() {
        let db = mem();
        let p = Period::new(2026, 1).unwrap();
        // P001 期初20，标准价10
        seed_stock(&db, "P001", m("20"), m("10"));
        crate::business::item_cost_method_set(&db, "P001", Some("moving_average"), m("10"))
            .unwrap();

        // 盘亏：实盘15 → 差异-5 × 标准价10 = 50 → 借1901 / 贷存货(140301 回退材料科目)
        let (id, no) = count_create(
            &db,
            p,
            d(2026, 1, 10),
            "",
            "一月盘点",
            &[("P001".to_string(), String::new(), m("15"), String::new())],
            "u",
        )
        .unwrap();
        assert!(!no.is_empty());
        let doc = count_get(&db, id).unwrap().unwrap();
        assert_eq!(doc.lines[0].book_qty, m("20"), "账面应快照为20");
        let (id2, vid, value) = count_apply(&db, id, "u").unwrap();
        assert_eq!(id2, id);
        assert_eq!(value, m("50"), "盘亏价值 = 5×10");
        let vid = vid.expect("价值>0 应出凭证");
        let v = crate::vouchers::get(&db, vid).unwrap().unwrap();
        assert_eq!(v.entries[0].account_code, "1901");
        assert_eq!(v.entries[0].debit, m("50"));
        assert_eq!(v.entries[1].account_code, "140301", "存货腿回退材料科目");
        assert_eq!(v.entries[1].credit, m("50"));
        assert_eq!(v.entries[1].aux.item.as_deref(), Some("P001"));
        assert!(v.entries[1].qty.is_some());
        // 库存流水已调：20 − 5 = 15
        let stock: Money = crate::inventory2::warehouse_stock(&db, "P001")
            .unwrap()
            .iter()
            .map(|w| w.qty)
            .sum();
        assert_eq!(stock, m("15"), "应用后账面应为15");
        // 盘点生成的流水必须挂到那张盘点凭证上，否则「业务单据尚未生成凭证」
        // 永远报漏账。（期初 seed 出来那条流水本来就是 None，不能一起算。）
        let linked: Option<i64> = db
            .conn()
            .query_row(
                "SELECT voucher_id FROM stock_move WHERE kind='other_out'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(linked, Some(vid), "盘点流水应已回填 voucher_id");
        // 已应用不可删
        assert!(count_delete(&db, id).is_err(), "已应用不可删");
        // 重复应用拒绝
        assert!(count_apply(&db, id, "u").is_err(), "重复应用应拒绝");

        // 盘盈：实盘25（基准15）→ +10×10=100 → 借存货 / 贷1901
        let (id3, _) = count_create(
            &db,
            p,
            d(2026, 1, 12),
            "",
            "复盘",
            &[("P001".to_string(), String::new(), m("25"), String::new())],
            "u",
        )
        .unwrap();
        let (_, vid3, value3) = count_apply(&db, id3, "u").unwrap();
        assert_eq!(value3, m("100"));
        let v = crate::vouchers::get(&db, vid3.unwrap()).unwrap().unwrap();
        assert_eq!(v.entries[0].account_code, "140301");
        assert_eq!(v.entries[0].debit, m("100"));
        assert_eq!(v.entries[1].account_code, "1901");
        assert_eq!(v.entries[1].credit, m("100"));

        // 无差异 → 拒绝；草稿可删
        let (id4, _) = count_create(
            &db,
            p,
            d(2026, 1, 13),
            "",
            "无差异",
            &[("P001".to_string(), String::new(), m("25"), String::new())],
            "u",
        )
        .unwrap();
        assert!(count_apply(&db, id4, "u").is_err(), "无差异应拒绝");
        count_delete(&db, id4).unwrap();

        // 未配置标准价：只调流水、不出凭证（价值0）
        let (id5, _) = count_create(
            &db,
            p,
            d(2026, 1, 14),
            "",
            "无标准价",
            &[("NO_COST".to_string(), String::new(), m("3"), String::new())],
            "u",
        )
        .unwrap();
        let (_, vid5, value5) = count_apply(&db, id5, "u").unwrap();
        assert!(vid5.is_none(), "未配置标准价不出凭证");
        assert!(value5.is_zero());
    }
}
