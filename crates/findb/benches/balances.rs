use criterion::{black_box, criterion_group, criterion_main, Criterion};
use fincore::{BookOptions, Period};
use findb::balances::{BalanceQuery, BalanceSnapshot};
use findb::Db;

fn bench_opts() -> BookOptions {
    BookOptions {
        start_period: Period::new(2026, 1).unwrap(),
        enable_audit: false,
        require_cashier: false,
        ..Default::default()
    }
}

fn bench_db() -> Db {
    Db::in_memory(&bench_opts()).unwrap()
}

/// 灌 `n` 张已记账凭证（每月一张，每张 2 行），全部落在科目 1001 上。
///
/// 直接写 SQL 而不是走 `vouchers::save`：bench 要的是「查询有多快」，
/// 造数走完整业务链只会把 bench 自己的启动时间拉长。
fn seed_vouchers(db: &Db, n: i64) {
    let tx = db.write_tx().unwrap();
    for i in 0..n {
        let ymm = 202601 + (i % 12);
        tx.execute(
            "INSERT INTO voucher(period,date,word,no,status,prepared_by,created_at)
             VALUES(?1,'2026-01-15','记',?2,'posted','bench','2026-01-15 00:00:00')",
            rusqlite::params![ymm, i + 1],
        )
        .unwrap();
        let vid = tx.last_insert_rowid();
        for (line, dr, cr) in [(1, "100.00", "0.00"), (2, "0.00", "100.00")] {
            tx.execute(
                "INSERT INTO voucher_entry(voucher_id,line,account_code,summary,debit,credit,period)
                 VALUES(?1,?2,'1001','bench',?3,?4,?5)",
                rusqlite::params![vid, line, dr, cr, ymm],
            )
            .unwrap();
        }
    }
    tx.commit().unwrap();
}

/// 加载余额快照（全账套，无科目范围限制）
fn load_snapshot(c: &mut Criterion) {
    c.bench_function("balance_snapshot_load", |b| {
        b.iter(|| {
            let db = bench_db();
            let q = BalanceQuery::period(Period::new(2026, 12).unwrap());
            let snap = BalanceSnapshot::load(black_box(&db), black_box(&q)).unwrap();
            black_box(snap);
        })
    });
}

/// for_account：前缀预聚合查表（O(log R)）
fn for_account(c: &mut Criterion) {
    let db = bench_db();
    let q = BalanceQuery::period(Period::new(2026, 12).unwrap());
    let snap = BalanceSnapshot::load(&db, &q).unwrap();
    c.bench_function("balance_for_account", |b| {
        b.iter(|| {
            let row = snap.for_account(black_box("1001"), black_box(None));
            black_box(row);
        })
    });
}

/// 科目明细（期初 + 期间明细）：v60 复合索引服务的核心查询。
///
/// 这条 bench 是 `idx_entry_acct_period(account_code, period)` 的守门人：
/// 索引一旦被删掉、或查询又改回 JOIN 的 `v.period`（结果一样、只是不走索引），
/// 只有靠基准对比才看得出来 —— 功能测试全绿，用户侧表现是「用久了变慢」。
fn account_detail(c: &mut Criterion) {
    let db = bench_db();
    seed_vouchers(&db, 600); // 600 张凭证 = 1200 行分录，跨 12 个期间
    c.bench_function("account_detail_600凭证", |b| {
        use fincore::Period;
        let from = Period::new(2026, 1).unwrap();
        let to = Period::new(2026, 12).unwrap();
        b.iter(|| {
            let r = findb::balances::account_detail(black_box(&db), black_box("1001"), from, to)
                .unwrap();
            black_box(r);
        })
    });
}

criterion_group!(balances, load_snapshot, for_account, account_detail);
criterion_main!(balances);
