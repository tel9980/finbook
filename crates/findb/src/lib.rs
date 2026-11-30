//! # findb —— FinBook 持久化层
//!
//! 一个账套 = 一个 `.fbk` 文件（SQLite）。备份就是复制文件，恢复就是覆盖文件。
//!
//! 提供能力：
//! - [`Db::create`] 新建账套并灌入内置科目表、现金流量项目、常用摘要
//! - 科目、辅助档案、凭证、用户的增删改查
//! - 余额与账簿的实时聚合（[`balances::BalanceSnapshot`]）
//! - 期末结账 / 反结账
//! - 备份恢复、操作日志

pub mod accounts;
pub mod advanced;
pub mod arap_recon;
pub mod assets;
pub mod attach;
pub mod automation;
pub mod auxs;
pub mod balances;
pub mod bank;
pub mod batch;
pub mod brief;
pub mod business;
pub mod claim;
pub mod consign;
pub mod consolidate;
pub mod customers;
pub mod docflow;
pub mod exports;
pub mod fixture;
pub mod funds;
pub mod imports;
pub mod inventory2;
pub mod invoice_import;
pub mod invoices;
pub mod landedcost;
pub mod manufacturing;
pub mod meter;
pub mod mgmt;
pub mod month_close;
pub mod offset;
pub mod opening_book;
pub mod opening_check;
pub mod outsource;
pub mod periods;
pub mod piecepay;
pub mod printform;
pub mod processfee;
pub mod procurement;
pub mod profit_sheet;
pub mod receipt;
pub mod reports;
pub mod rework;
pub mod sales;
pub mod schema;
pub mod scm;
pub mod scm2;
pub mod security;
pub mod settle;
pub mod statement;
pub mod stdcost;
pub mod stock;
pub mod stocktake;
pub mod summaries;
pub mod taxdecl;
pub mod taxprecheck;
pub mod template;
pub mod transfer;
pub mod users;
pub mod verdict;
pub mod vouchers;
pub mod warehouse;
pub mod workbench;
pub mod workflow;

use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use fincore::chart::{
    default_accounts, default_settle_types, default_summaries, default_voucher_words,
};
use fincore::report::cashflow::{default_cash_flow_items, CashFlowDirection, CashFlowGroup};
use fincore::user::{AuditLog, User};
use fincore::{BookOptions, FinError};
use rusqlite::Connection;

pub use balances::BalanceSnapshot;

/// 账套文件默认扩展名
pub const BOOK_EXT: &str = "fbk";

/// 上次成功 `ANALYZE` 的时间（`YYYY-MM-DD HH:MM:SS`），用于「到点才跑」。
/// 放在 `meta` 里跟着账套文件走，备份/恢复后不会重复跑。
pub const META_LAST_ANALYZE: &str = "last_analyze_at";
/// 上次自动备份时间（`YYYY-MM-DD HH:MM:SS`）。跟着账套文件走：备份/恢复到别的机器后
/// 不会因为「本机没记录」而立刻重跑一次。
pub const META_LAST_AUTO_BACKUP: &str = "last_auto_backup_at";
/// 上次裁剪审计日志时间（同上）
pub const META_LAST_AUDIT_TRIM: &str = "last_audit_trim_at";

/// 数据库错误
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("SQLite 错误：{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("序列化错误：{0}")]
    Json(#[from] serde_json::Error),
    #[error("Excel 错误：{0}")]
    Xlsx(#[from] rust_xlsxwriter::XlsxError),
    #[error("{0}")]
    Fin(#[from] FinError),
}

impl From<DbError> for FinError {
    fn from(e: DbError) -> Self {
        FinError::db(e.to_string())
    }
}

/// 结果别名
pub type DbResult<T> = Result<T, DbError>;

/// 单据类列表的一屏上限。
///
/// 抄表、对账单、银行流水、加工单、落地成本、勾对批次这六类单据会随使用
/// 无限增长，而界面一屏最多看几十行。上限放在这里统一，是为了让每个列表
/// 接口用同一个数字，而不是各写各的 500 / 1000 / 2000——同一个人在不同
/// 页面看到「到底有几张单」对不上，比慢一点难查得多。
pub const LIST_MAX: i64 = 1000;

/// 把调用方给的 limit 收敛到 `[1, LIST_MAX]`；`None` 表示确实要整本账
/// （只有汇总、对账这类"少一环就错"的地方才该传 None）。
pub fn clamp_limit(limit: Option<i64>) -> Option<i64> {
    limit.map(|n| n.clamp(1, LIST_MAX))
}

/// 能借出一个 `&Connection` 的对象：`Db` 本身，以及调用方已开启的
/// `rusqlite::Transaction`。
///
/// 仓储函数把参数声明成 `&impl AsConn` 后，既有调用点传 `&Db` 照常编译，
/// 新的事务内调用传 `&tx` 也能编译——读、写因此可以放进同一个事务而不必
/// 复制一份 SQL。
pub trait AsConn {
    fn conn_ref(&self) -> &rusqlite::Connection;
}

impl AsConn for Db {
    fn conn_ref(&self) -> &rusqlite::Connection {
        &self.conn
    }
}

impl AsConn for rusqlite::Transaction<'_> {
    fn conn_ref(&self) -> &rusqlite::Connection {
        self
    }
}

/// 余额快照的进程内缓存（见 `balances::BalanceSnapshot::load_shared`）。
///
/// 键里已经带了「内容代际号」，所以不需要在写入时主动清理：任何一次写入都会
/// 让旧键不再被命中，最坏情况只是多留了几份过期快照。因此这里只需要一个上限，
/// 超出就整体清空——比维护 LRU 简单得多，而且清空的代价只是下一批查询变回原速。
///
/// ## 为什么可以跨连接共用
///
/// 桌面版一个进程一条连接，缓存天然属于它自己。网页版原来是**每请求新开一条
/// 连接**，于是缓存随请求一起消失，等同一个报表页要重算 30 次快照——实测同一
/// 负载 12.93ms/请求，共用连接后 1.04ms/请求（12.4 倍）。所以网页版改成按账套
/// 共用一份 `SharedCache`，并自行决定什么时候扔掉。
///
/// 判「有没有别的人写过」靠 [`Db::foreign_gen`]：它不是本连接的写行数，而是
/// **别的连接/进程改动过这个文件的次数**（`PRAGMA data_version` 的累计）。
/// 这样「自己写」不必清缓存（自己写的键本来就变了），而「别人写」一定会让
/// 旧快照全部作废——不会给用户看到上一次的口径。
#[derive(Default)]
pub(crate) struct SnapCache {
    map: std::collections::HashMap<String, std::sync::Arc<crate::balances::BalanceSnapshot>>,
}

/// 缓存条数上限。一个报表页最多用 3~4 份快照，32 条足够覆盖
/// 「来回切几个期间看数」的桌面端用法。
const SNAP_CACHE_CAP: usize = 32;

/// 可跨连接共用的缓存池（网页端按账套一份，见 `SnapCache` 的说明）。
///
/// 网页端每个请求新开一条连接，连接级的缓存随请求一起消失。要跨请求复用，
/// 就必须有一个「进程级」的新鲜度判据，否则会读到上一次请求算出来的旧口径。
///
/// 判据用 `PRAGMA data_version`，但有个坑（实测确认，别凭印象改）：
///
/// - 它**是连接本地计数器**。刚打开的连接一律返回 2，不反映打开之前发生过什么。
/// - 只有「一直开着」的连接才看得到别人提交带来的增量：别人每提交一次事务 +1，
///   同一事务里写 5 行也只 +1。
/// - 回滚不涨；自己写自己的连接不涨。
///
/// 所以这里专门养一条常驻的只读 `watch` 连接当单调计数器，`gen` 就是它当前的
/// `data_version`。任何一次别的连接的提交都会让它变大 → 整池作废；本进程自己
/// 走同一条 watch 连接之外的连接写入同样会被看到（那也是「别的连接」）。
///
/// 共用的是缓存而不是连接：每个请求照旧新开连接，只是取数前去池子里看看有没有
/// 现成的，因此不需要给连接加锁，也不会把并发读写串行化。
pub struct SharedCache {
    /// 常驻只读连接，唯一的用途是读 `data_version` 当代际号。
    watch: std::sync::Mutex<Connection>,
    /// 上次刷新时 `watch.data_version` 的值。
    gen: std::sync::Mutex<i64>,
    snap: std::sync::Mutex<SnapCache>,
    chart: std::sync::Mutex<Option<(i64, fincore::account::Chart)>>,
}

impl SharedCache {
    /// 建缓存池。`watch` 应指向同一个账套文件，且只用于读代际号。
    pub fn new(watch: Connection) -> DbResult<Self> {
        schema::apply_pragmas(&watch)?;
        let gen = data_version_of(&watch);
        Ok(Self {
            watch: std::sync::Mutex::new(watch),
            gen: std::sync::Mutex::new(gen),
            snap: Default::default(),
            chart: Default::default(),
        })
    }

    /// 当前的全局代际号（别的连接/进程每提交一次事务就 +1）。
    ///
    /// 读 `PRAGMA data_version` 是读连接头里的一个计数器，不碰数据页、不进 WAL，
    /// 实测纳秒级，比一次真实查询便宜几个数量级，所以每次取缓存都比一次没关系。
    fn current_gen(&self) -> i64 {
        let w = self.watch.lock().unwrap_or_else(|e| e.into_inner());
        data_version_of(&w)
    }
}

/// 读一条连接的 `data_version`。失败按 0——缓存最多变旧一次，不影响数据。
fn data_version_of(conn: &Connection) -> i64 {
    conn.query_row("PRAGMA data_version", [], |r| r.get(0))
        .unwrap_or(0)
}

/// 账套数据库连接
pub struct Db {
    conn: Connection,
    path: PathBuf,
    /// 本连接自己的缓存。桌面版用它；网页版把连接换成共用的那条之后，
    /// 这份缓存就只有「本连接在上一次别人写入之后算出来的东西」，
    /// 跨请求真正生效的是 [`Db::shared`] 里那一份。
    snap_cache: std::sync::Mutex<SnapCache>,
    /// 科目表缓存：(内容代际号, 科目表)。
    ///
    /// 科目表在一个请求里会被取几十次（每条分录补齐辅助核算、每次余额查询、
    /// 每张报表），而它只在「改科目」时变。代际号变了就重取，不需要在
    /// 任何写入口埋钩子。
    chart_cache: std::sync::Mutex<Option<(i64, fincore::account::Chart)>>,
    /// 跨连接共用的缓存池。`Some` 时优先用它（网页端按账套挂一份）；
    /// `None` 时只用本连接自己的那份（桌面版、测试）。
    ///
    /// 注意这里共用的是**缓存**，不是连接：每个请求照旧新开一条连接，
    /// 只是取数前去共用的池子里看看有没有现成的。所以不需要给连接加锁，
    /// 也不会把并发读写串行化。
    shared: Option<std::sync::Arc<SharedCache>>,
}

impl Db {
    /// 打开已有账套（并按需执行 schema 迁移）
    pub fn open<P: AsRef<Path>>(path: P) -> DbResult<Self> {
        let db = Self::open_no_migrate(path)?;
        schema::init(&db.conn)?;
        Ok(db)
    }

    /// 打开已有账套并设置连接级 PRAGMA，但**不跑 schema 迁移**。
    ///
    /// 仅供已确认该文件完成迁移的调用方使用——Web 层账套注册表在首次
    /// [`Db::open`] 成功后记住该状态，之后每个请求省掉 `tables_complete`
    /// 的全表检查（该检查要为几十张表各跑一次 `sqlite_master` 查询）。
    /// 账套文件被替换后必须重新走 [`Db::open`]（恢复账套路径会注销账套，
    /// 顺带清掉这个标记）。未确认的新旧账套一律用 [`Db::open`]。
    pub fn open_no_migrate<P: AsRef<Path>>(path: P) -> DbResult<Self> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            return Err(FinError::msg(format!("账套文件不存在：{}", path.display())).into());
        }
        let conn = Connection::open(&path)?;
        schema::apply_pragmas(&conn)?;
        Ok(Self {
            conn,
            path,
            snap_cache: Default::default(),
            chart_cache: Default::default(),
            shared: None,
        })
    }

    /// 把 WAL 中的已提交页写回主数据库文件并截断 WAL。
    ///
    /// 调用时机：账套备份前、账套注销前、服务器停止前。配合
    /// `apply_pragmas` 里的 `wal_autocheckpoint`，可保证长期运行下
    /// WAL 文件不会无限膨胀，备份体积更小、恢复更快。
    pub fn checkpoint_wal(&self) -> DbResult<()> {
        self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }

    /// 新建账套。若文件已存在则报错，避免误覆盖。
    pub fn create<P: AsRef<Path>>(path: P, opts: &BookOptions) -> DbResult<Self> {
        Self::create_with(path, opts, true)
    }

    /// 新建账套但不内置管理员账号。
    ///
    /// 用于 Web 服务端「首次登录即管理员」的初始化流程：账套建好后用户表为空，
    /// 第一个成功登录的账号会被自动创建为系统管理员。
    /// 建账前把参数一次校完：结构（`BookOptions::validate`）+ 业务默认科目。
    ///
    /// ## 为什么建账也要校
    ///
    /// v1.8.27 把参数校验收敛到了 `set_options`（唯一落库入口），但**建账不走它**：
    /// `create_with` 直接把 `opts` 写进 meta。于是「新建/导入账套时把 biz_accounts
    /// 填成 1122（非末级）、budget_control 拼成 warning」这类错误账套能**建成功**，
    /// 要等到第一次在参数页点保存才报错 —— 那时业务已经在跑，用户只会觉得
    /// 「保存按钮有时候不灵」，而真正的问题是三天前建账时填错的。
    ///
    /// ## 为什么能在这儿查科目
    ///
    /// 建账时账套里还什么都没有，但紧接着 `seed_builtin` 就会灌 `default_accounts()`。
    /// 拿这份内置表建一个临时 `Chart` 去查，等价于查建完之后的账套，且不需要先落盘。
    pub fn validate_options_for_new_book(opts: &BookOptions) -> Vec<String> {
        let mut problems = opts.validate();
        let chart = fincore::Chart::with_accounts(
            fincore::CodeScheme(opts.code_scheme.clone()),
            fincore::chart::default_accounts(),
        );
        problems.extend(crate::accounts::check_biz_accounts(
            &chart,
            &opts.biz_accounts,
        ));
        problems
    }

    pub fn create_no_admin<P: AsRef<Path>>(path: P, opts: &BookOptions) -> DbResult<Self> {
        Self::create_with(path, opts, false)
    }

    fn create_with<P: AsRef<Path>>(
        path: P,
        opts: &BookOptions,
        seed_admin: bool,
    ) -> DbResult<Self> {
        let path = path.as_ref().to_path_buf();
        if path.exists() {
            return Err(FinError::msg(format!("文件已存在，未覆盖：{}", path.display())).into());
        }
        // 先校参数再建文件：宁可建不出来，也不要建出一个「要用三天才发现设置填错」的账套
        let problems = Self::validate_options_for_new_book(opts);
        if !problems.is_empty() {
            return Err(
                FinError::Validate(format!("账套参数不合法：{}", problems.join("；"))).into(),
            );
        }
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir).map_err(|e| FinError::io(e.to_string()))?;
            }
        }
        let conn = Connection::open(&path)?;
        schema::init(&conn)?;
        let db = Self {
            conn,
            path,
            snap_cache: Default::default(),
            chart_cache: Default::default(),
            shared: None,
        };
        db.seed_builtin(opts, seed_admin)?;
        Ok(db)
    }

    /// 打开内存数据库（测试 / 演示用）
    pub fn in_memory(opts: &BookOptions) -> DbResult<Self> {
        Self::in_memory_with(opts, true)
    }

    /// 打开内存数据库但不内置管理员（Web 初始化流程测试用）
    pub fn in_memory_no_admin(opts: &BookOptions) -> DbResult<Self> {
        Self::in_memory_with(opts, false)
    }

    fn in_memory_with(opts: &BookOptions, seed_admin: bool) -> DbResult<Self> {
        // 与 create_with 同一条规矩：内存账套也是账套，夹具里的参数写错要当场报
        let problems = Self::validate_options_for_new_book(opts);
        if !problems.is_empty() {
            return Err(
                FinError::Validate(format!("账套参数不合法：{}", problems.join("；"))).into(),
            );
        }
        let conn = Connection::open_in_memory()?;
        schema::init(&conn)?;
        let db = Self {
            conn,
            path: PathBuf::from(":memory:"),
            snap_cache: Default::default(),
            chart_cache: Default::default(),
            shared: None,
        };
        db.seed_builtin(opts, seed_admin)?;
        Ok(db)
    }

    /// 灌入内置基础资料
    ///
    /// `seed_admin=false` 时跳过内置管理员账号，留给上层走「首次登录即管理员」流程。
    fn seed_builtin(&self, opts: &BookOptions, seed_admin: bool) -> DbResult<()> {
        for a in default_accounts() {
            accounts::insert(self, &a)?;
        }
        {
            let mut stmt = self.conn.prepare(
                "INSERT OR REPLACE INTO cash_flow_item(code,name,grp,dir,disabled) VALUES(?1,?2,?3,?4,0)",
            )?;
            for it in default_cash_flow_items() {
                let grp = match it.group {
                    CashFlowGroup::Operating => "operating",
                    CashFlowGroup::Investing => "investing",
                    CashFlowGroup::Financing => "financing",
                };
                let dir = match it.dir {
                    CashFlowDirection::In => "in",
                    CashFlowDirection::Out => "out",
                };
                stmt.execute(rusqlite::params![it.code, it.name, grp, dir])?;
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("INSERT OR IGNORE INTO summary(text,use_count) VALUES(?1,0)")?;
            for s in default_summaries() {
                stmt.execute(rusqlite::params![s])?;
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("INSERT OR IGNORE INTO settle_type(name,sort) VALUES(?1,?2)")?;
            for (i, s) in default_settle_types().iter().enumerate() {
                stmt.execute(rusqlite::params![s, i as i64])?;
            }
        }
        if seed_admin {
            // 只内置一个管理员账号：首次登录即管理员，其余账号由管理员在
            // 「安全中心 → 用户管理」里开通（可设角色、口令与数据范围）。
            let mut u = User::new("admin", "系统管理员", fincore::Role::Admin);
            u.set_password("admin123");
            u.must_change_pwd = true;
            users::insert(self, &u)?;
        }
        reports::ensure_defaults(self)?;
        self.set_options(opts)?;
        Ok(())
    }

    #[inline]
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// 开启写事务（BEGIN IMMEDIATE）。多表写入一律用它。
    ///
    /// 不要再用 `conn().transaction()` / `unchecked_transaction()`：两者默认
    /// DEFERRED，事务里先读后写时 SQLite 要到真正写入那一刻才去拿写锁，WAL 下
    /// 若期间快照已被别的事务改动，会直接返回 SQLITE_BUSY_SNAPSHOT —— 而
    /// busy_timeout 对这个错误码不会重试，只读请求也跟着失败。
    ///
    /// rusqlite 0.32 的 `transaction_with_behavior` 要 `&mut self`，而账套连接一律以
    /// `&Db` 流转，故走 `Transaction::new_unchecked`：它只借 `&Connection`，自己发
    /// `BEGIN IMMEDIATE`，drop 时回滚。嵌套开启仍会由 SQLite 报错，与原先
    /// `unchecked_transaction()` 的运行时行为一致。
    pub fn write_tx(&self) -> DbResult<rusqlite::Transaction<'_>> {
        Ok(rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    }
    /// 挂上跨请求共用的缓存池（网页端按账套一份）。
    ///
    /// 挂上之后，快照/科目表缓存优先走池子，本连接那份退化成「池子缺席时的兜底」。
    /// 每个请求照旧新开连接——共用的是缓存不是连接，所以不需要锁连接。
    pub fn with_shared(mut self, shared: std::sync::Arc<SharedCache>) -> Self {
        self.shared = Some(shared);
        self
    }

    /// 共用的缓存池（没挂就是 `None`，桌面版和测试都是这种）
    pub fn shared(&self) -> Option<&std::sync::Arc<SharedCache>> {
        self.shared.as_ref()
    }

    /// 取一份缓存的余额快照（键见 `BalanceSnapshot::cache_key`）。
    ///
    /// 挂了共用池时：先比一次代际号，池子过期就整个清空，再从池子取。
    /// 这样「别的请求写过」一定会被看见，不会把上一次的口径当成本次结果。
    pub(crate) fn snap_cache_get(
        &self,
        key: &str,
    ) -> Option<std::sync::Arc<crate::balances::BalanceSnapshot>> {
        if let Some(sh) = self.shared.as_ref() {
            let gen = sh.current_gen();
            {
                // 中毒锁不影响正确性：缓存只是加速，拿不到就重算
                let mut g = sh.gen.lock().unwrap_or_else(|e| e.into_inner());
                if *g != gen {
                    *g = gen;
                    sh.snap
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .map
                        .clear();
                    sh.chart.lock().unwrap_or_else(|e| e.into_inner()).take();
                }
            }
            let c = sh.snap.lock().unwrap_or_else(|e| e.into_inner());
            return c.map.get(key).cloned();
        }
        let c = self.snap_cache.lock().unwrap_or_else(|e| e.into_inner());
        c.map.get(key).cloned()
    }

    pub(crate) fn snap_cache_put(
        &self,
        key: String,
        snap: std::sync::Arc<crate::balances::BalanceSnapshot>,
    ) {
        if let Some(sh) = self.shared.as_ref() {
            let mut c = sh.snap.lock().unwrap_or_else(|e| e.into_inner());
            if c.map.len() >= SNAP_CACHE_CAP {
                c.map.clear();
            }
            c.map.insert(key, snap);
            return;
        }
        let mut c = self.snap_cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.map.len() >= SNAP_CACHE_CAP {
            c.map.clear();
        }
        c.map.insert(key, snap);
    }

    /// 科目表缓存（见 `chart_cache` 字段的说明）
    pub(crate) fn chart_cache_get(&self) -> Option<fincore::account::Chart> {
        let gen = self.content_gen();
        if let Some(sh) = self.shared.as_ref() {
            let c = sh.chart.lock().unwrap_or_else(|e| e.into_inner());
            return match c.as_ref() {
                Some((g, ch)) if *g == gen => Some(ch.clone()),
                _ => None,
            };
        }
        let c = self.chart_cache.lock().unwrap_or_else(|e| e.into_inner());
        match c.as_ref() {
            Some((g, ch)) if *g == gen => Some(ch.clone()),
            _ => None,
        }
    }

    pub(crate) fn chart_cache_put(&self, chart: &fincore::account::Chart) {
        let gen = self.content_gen();
        if let Some(sh) = self.shared.as_ref() {
            let mut c = sh.chart.lock().unwrap_or_else(|e| e.into_inner());
            *c = Some((gen, chart.clone()));
            return;
        }
        let mut c = self.chart_cache.lock().unwrap_or_else(|e| e.into_inner());
        *c = Some((gen, chart.clone()));
    }

    /// 缓存用的「内容代际号」。
    ///
    /// 没挂共用池时等于本连接的累计写行数——本进程所有写入都走这条连接，
    /// 写完再读自然拿到新值（桌面版的用法）。
    ///
    /// 挂了共用池时必须换成「全局」口径：`total_changes()` 只记本连接的写，
    /// 而池子被所有请求共用，别的请求写了它是看不见的。此时用池子那条常驻
    /// watch 连接的 `data_version`（见 [`SharedCache`] 的说明）。
    fn content_gen(&self) -> i64 {
        match self.shared.as_ref() {
            Some(sh) => sh.current_gen(),
            None => self.conn.total_changes() as i64,
        }
    }

    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    // ---------------- meta ----------------
    pub fn meta_get(&self, key: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key=?1",
                rusqlite::params![key],
                |r| r.get(0),
            )
            .ok()
    }
    pub fn meta_set(&self, key: &str, value: &str) -> DbResult<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",
            rusqlite::params![key, value],
        )?;
        Ok(())
    }

    /// 账套参数
    pub fn options(&self) -> BookOptions {
        options_of(&self.conn)
    }
    /// 写账套参数。
    ///
    /// **落库前一律校验**：桌面端、网页端、建账向导三条路径都经过这里，校验放在
    /// 界面里迟早会被某条路径漏掉。结构性问题（级长越界、空编码）由
    /// [`BookOptions::validate`] 挡；「业务默认科目必须存在且是末级」要查库，
    /// 由 [`crate::accounts::check_biz_accounts`] 挡 —— 后者不挡的话，填了个一级
    /// 科目也不会报错，直到某天点「发货」才失败，那时单据已经开出去了。
    pub fn set_options(&self, o: &BookOptions) -> DbResult<()> {
        let mut problems = o.validate();
        if let Ok(chart) = crate::accounts::chart(self) {
            problems.extend(crate::accounts::check_biz_accounts(&chart, &o.biz_accounts));
        }
        if !problems.is_empty() {
            return Err(fincore::FinError::Validate(problems.join("；")).into());
        }
        let s = serde_json::to_string(o)?;
        self.meta_set("options", &s)
    }

    /// 读取存在 meta 里的 JSON 配置（失败时返回 None）
    pub fn meta_json<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        self.meta_get(key)
            .and_then(|s| serde_json::from_str::<T>(&s).ok())
    }
    /// 写入 JSON 配置到 meta
    pub fn meta_set_json<T: serde::Serialize>(&self, key: &str, v: &T) -> DbResult<()> {
        let s = serde_json::to_string(v)?;
        self.meta_set(key, &s)
    }

    /// 可用凭证字
    pub fn voucher_words(&self) -> Vec<String> {
        let w = self.options().voucher_words;
        if w.is_empty() {
            default_voucher_words()
        } else {
            w
        }
    }

    // ---------------- 备份与维护 ----------------

    /// 备份账套（`VACUUM INTO` 产出的是已整理过的紧凑副本，可在软件运行时热备）
    pub fn backup<P: AsRef<Path>>(&self, to: P) -> DbResult<()> {
        let to = to.as_ref();
        if let Some(dir) = to.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir).map_err(|e| FinError::io(e.to_string()))?;
            }
        }
        let p = to.to_string_lossy().replace('\'', "''");
        self.conn
            .execute_batch(&format!("VACUUM INTO '{p}'"))
            .map_err(DbError::Sqlite)?;
        Ok(())
    }

    /// 自动备份：写入 `dir` 下以 `auto_` 开头、带时间戳的文件，
    /// 并只保留最近 `keep` 份（轮转删除最旧的），返回实际生成的文件路径。
    ///
    /// 命名 `auto_YYYYMMDD_HHMMSSmmm.fbk`。用于**桌面端**——账套与备份都在同一个
    /// 私有目录里，目录名本身就是账套身份，文件名不必再带一次。
    /// Web 端请用 [`Db::backup_auto_for_book`]：那里的 `backups/` 是所有账套共享的。
    pub fn backup_auto<P: AsRef<Path>>(&self, dir: P, keep: usize) -> DbResult<PathBuf> {
        self.backup_auto_named(dir.as_ref(), None, keep)
    }

    /// 自动备份（Web 端用）：文件名带账套 key，且轮转只删**这个账套**的旧备份。
    ///
    /// 命名 `auto_YYYYMMDD_HHMMSSmmm_{key}.fbk`。两个理由都不是洁癖：
    /// ① `backups/` 是全局共享目录，界面按文件名认领账套（见
    ///    [`backup_name_key`]），不带 key 的自动备份写进去之后**一条也列不出来**，
    ///    等于白备份；② 轮转若不按 key 过滤，A 账套每备份一次就删掉 B 账套一份
    ///    历史 —— 越活跃的账套，把别人删得越干净。
    pub fn backup_auto_for_book<P: AsRef<Path>>(
        &self,
        dir: P,
        key: &str,
        keep: usize,
    ) -> DbResult<PathBuf> {
        self.backup_auto_named(dir.as_ref(), Some(key), keep)
    }

    fn backup_auto_named(&self, dir: &Path, key: Option<&str>, keep: usize) -> DbResult<PathBuf> {
        std::fs::create_dir_all(dir).map_err(|e| FinError::io(e.to_string()))?;
        // 毫秒级时间戳极少冲突；真撞上（时钟回拨、同一毫秒内连点）就等一毫秒重取，
        // **不能**在名字末尾追加序号：那会把「auto_时间_key」的形状破坏掉，
        // 界面就认不出这份备份属于谁了。
        let mut path = None;
        for _ in 0..50 {
            let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S%3f").to_string();
            let stem = match key {
                Some(k) => format!("auto_{stamp}_{k}"),
                None => format!("auto_{stamp}"),
            };
            let p = dir.join(format!("{stem}.{BOOK_EXT}"));
            if !p.exists() {
                path = Some(p);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let Some(path) = path else {
            return Err(FinError::state("自动备份命名冲突，请检查系统时间是否被回拨").into());
        };
        self.backup(&path)?;
        match key {
            Some(k) => prune_auto_backups_of(dir, k, keep)?,
            None => prune_auto_backups(dir, keep)?,
        }
        Ok(path)
    }

    /// 整理数据库（回收空闲页 + 刷新查询计划统计）
    ///
    /// `VACUUM` 会重建整库，之后 `sqlite_stat1` 里的行数就过期了，
    /// 必须紧跟一次 `ANALYZE`，否则优化器仍按整理前的基数选索引。
    pub fn vacuum_and_analyze(&self) -> DbResult<()> {
        self.vacuum()?;
        self.analyze()?;
        Ok(())
    }

    /// 整理数据库文件（回收删除产生的空闲页）
    pub fn vacuum(&self) -> DbResult<()> {
        self.conn.execute_batch("VACUUM")?;
        Ok(())
    }

    /// 刷新查询计划统计（`ANALYZE`）
    ///
    /// SQLite 的优化器靠 `sqlite_stat1` 里的行数/分布选索引；不跑 `ANALYZE`
    /// 这张表就永远是空的，优化器只能按「每表 1000 行、索引等值选择率 1/10」
    /// 这类硬编码默认值拍脑袋。空表时无所谓，账套跑两年、分录上几十万行之后，
    /// 选错索引就是看不见的性能悬崖 —— 而且**表现为「用久了就变慢」**，
    /// 最容易被误判成硬件问题。
    ///
    /// 调用时机：迁移完成后（刚加完索引，统计最旧）、`vacuum()` 之后
    /// （回收空闲页后行数分布变了）、以及定时任务里定期跑。
    /// 中等账套耗时几十毫秒级，不必放进请求路径。
    pub fn analyze(&self) -> DbResult<()> {
        self.conn.execute_batch("ANALYZE")?;
        Ok(())
    }

    /// 距上次 `ANALYZE` 是否已超过 `hours` 小时（或从未跑过）。
    ///
    /// 时间戳记在 `meta.last_analyze_at`（`YYYY-MM-DD HH:MM:SS`），跟着账套文件走，
    /// 所以备份/恢复到另一台机器后不会重复跑。
    /// 解析不了的旧值一律当作「从没跑过」——统计本来就可能是空的，宁可多跑一次。
    pub fn analyze_is_due(&self, hours: i64) -> bool {
        self.meta_is_due(META_LAST_ANALYZE, hours)
    }

    /// 「某个维护动作距上次跑了多久」的通用判定：时间戳记在 `meta[key]`。
    ///
    /// 读不到、或格式坏 → 一律当作**从没跑过**。这些动作都是幂等的维护动作
    /// （刷新统计 / 备份 / 裁剪日志），多跑一次只是多花一点时间，少跑一次才是问题。
    fn meta_is_due(&self, key: &str, hours: i64) -> bool {
        let Some(last) = self.meta_get(key) else {
            return true;
        };
        let Ok(t) = chrono::NaiveDateTime::parse_from_str(&last, "%Y-%m-%d %H:%M:%S") else {
            return true;
        };
        let elapsed = chrono::Local::now().naive_local().signed_duration_since(t);
        elapsed.num_hours() >= hours
    }

    /// 记录某个维护动作刚跑过（时间戳格式与 `meta_is_due` 配对，勿单独改）。
    fn meta_mark_run(&self, key: &str) -> DbResult<()> {
        self.meta_set(
            key,
            &chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        )
    }

    /// 距上次**自动备份**是否已超过 `hours` 小时（或从未跑过）。
    pub fn auto_backup_is_due(&self, hours: i64) -> bool {
        self.meta_is_due(META_LAST_AUTO_BACKUP, hours)
    }

    /// 到点才做一次自动备份，返回新备份的路径（没到期返回 `None`）。
    ///
    /// 为什么要 Web 端定时备份：桌面版一直有「点一下就备份」的按钮，Web 端却只有
    /// 手动入口 —— 而 Web 端恰恰是多人用、跑在服务器上、没人盯着的那个场景。
    /// 备份文件与手工备份同目录（`backups/auto_*_{key}.fbk`），轮转只删**本账套**的
    /// `auto_` 前缀文件，既不碰用户手工起的名字，也不删别的账套的备份。
    pub fn auto_backup_if_due<P: AsRef<Path>>(
        &self,
        dir: P,
        key: &str,
        keep: usize,
        hours: i64,
    ) -> DbResult<Option<PathBuf>> {
        if !self.auto_backup_is_due(hours) {
            return Ok(None);
        }
        let path = self.backup_auto_for_book(dir, key, keep)?;
        self.meta_mark_run(META_LAST_AUTO_BACKUP)?;
        Ok(Some(path))
    }

    /// 距上次**裁剪审计日志**是否已超过 `hours` 小时（或从未跑过）。
    pub fn audit_trim_is_due(&self, hours: i64) -> bool {
        self.meta_is_due(META_LAST_AUDIT_TRIM, hours)
    }

    /// 到点才裁剪审计日志，返回删掉的条数（没到期返回 0）。
    ///
    /// `audit_trim` 早就写好了，但全仓一直没人调用 —— 也就是说审计日志只增不减。
    /// 一个每天几百笔的小厂账套，跑两年就是几十万行，`recent_logs` 的分页和
    /// 备份体积都会被它拖累。裁剪本身仍受 `audit_trim` 的「最少保留 200 条」
    /// 与「裁剪动作写审计」两条约束。
    pub fn audit_trim_if_due(&self, keep: i64, hours: i64) -> DbResult<usize> {
        if !self.audit_trim_is_due(hours) {
            return Ok(0);
        }
        let n = crate::security::audit_trim(self, keep)?;
        self.meta_mark_run(META_LAST_AUDIT_TRIM)?;
        Ok(n)
    }

    /// 到点才跑 `ANALYZE`，返回是否真的跑了。
    ///
    /// 为什么需要「定时」而不是只在迁移后跑一次：全新账套建库时表都是空的，
    /// `ANALYZE` 采不到样本；账套跑两年、分录几十万行之后，`sqlite_stat1` 里
    /// 还是建库那天的基数，优化器按旧基数选索引 —— 外部表现就是
    /// **「这软件用久了就变慢」**，而 `EXPLAIN` 一看仍然「在用索引」。
    pub fn analyze_if_due(&self, hours: i64) -> DbResult<bool> {
        if !self.analyze_is_due(hours) {
            return Ok(false);
        }
        self.analyze()?;
        self.meta_mark_run(META_LAST_ANALYZE)?;
        Ok(true)
    }

    /// 完整性检查
    pub fn integrity_check(&self) -> DbResult<Vec<String>> {
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 统计信息：（凭证数, 分录数, 科目数）
    pub fn stats(&self) -> DbResult<(i64, i64, i64)> {
        let v: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM voucher", [], |r| r.get(0))?;
        let e: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM voucher_entry", [], |r| r.get(0))?;
        let a: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM account", [], |r| r.get(0))?;
        Ok((v, e, a))
    }

    // ---------------- 日志 ----------------
    pub fn log(&self, user: &str, module: &str, action: &str, detail: &str) -> DbResult<()> {
        log_on(&self.conn, user, module, action, detail)
    }

    pub fn recent_logs(&self, limit: i64) -> DbResult<Vec<AuditLog>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,ts,user,module,action,detail FROM audit_log ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![limit], map_log)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn search_logs(&self, keyword: &str, limit: i64) -> DbResult<Vec<AuditLog>> {
        let kw = format!("%{}%", escape_like(keyword));
        let mut stmt = self.conn.prepare(
            "SELECT id,ts,user,module,action,detail FROM audit_log
             WHERE user LIKE ?1 ESCAPE '\\' OR module LIKE ?1 ESCAPE '\\'
               OR action LIKE ?1 ESCAPE '\\' OR detail LIKE ?1 ESCAPE '\\'
             ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![kw, limit], map_log)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 清空全部业务数据，保留基础资料（用于重新建账 / 演示重置）
    pub fn clear_vouchers(&self) -> DbResult<()> {
        let tx = self.write_tx()?;
        // 业务单据里的 voucher_id 是普通整数列（没有外键级联），删凭证不会自动清理。
        // 不置空的话，清空业务数据后工资、报销、盘点、票据、借款等仍指向不存在的
        // 凭证号；之后再新建凭证复用该 id 时，这些单据会“认错”新凭证。
        // landed_cost.voucher_id 是 NOT NULL DEFAULT 0，用 0 表示未挂凭证。
        tx.execute_batch(
            "UPDATE fixed_asset       SET voucher_id=NULL;
             UPDATE asset_depreciation SET voucher_id=NULL;
             UPDATE stock_move        SET voucher_id=NULL;
             UPDATE payroll           SET voucher_id=NULL, paid_voucher_id=NULL, social_voucher_id=NULL;
             UPDATE expense_claim     SET voucher_id=NULL;
             UPDATE landed_cost       SET voucher_id=0;
             UPDATE cash_count        SET voucher_id=NULL;
             UPDATE advance           SET paid_voucher_id=NULL, settle_voucher_id=NULL;
             UPDATE receipt_doc       SET voucher_id=NULL;
             UPDATE fund_transfer     SET voucher_id=NULL;
             UPDATE arap_offset       SET voucher_id=NULL;
             UPDATE inv_count         SET voucher_id=NULL;
             UPDATE bill              SET voucher_id=NULL;
             UPDATE loan              SET voucher_id=NULL, settle_voucher_id=NULL;
             -- 先解除记账状态，否则「已记账凭证不可删」的 DB 触发器会拦下清库。
             -- 清库本就是重建账套，解除状态与整体 DELETE 同属一个事务，不留中间态。
             UPDATE voucher SET status='draft';
             DELETE FROM voucher_entry;
             DELETE FROM voucher;
             DELETE FROM begin_balance;
             DELETE FROM period_state;",
        )?;
        tx.commit()?;
        Ok(())
    }
}

impl std::ops::Deref for Db {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

fn map_log(r: &rusqlite::Row) -> rusqlite::Result<AuditLog> {
    Ok(AuditLog {
        id: r.get(0)?,
        ts: r.get(1)?,
        user: r.get(2)?,
        module: r.get(3)?,
        action: r.get(4)?,
        detail: r.get(5)?,
    })
}

/// 在给定连接上写操作日志（[`Db::log`] 的事务内版本：`Transaction` 可 Deref 为
/// `Connection`，多表写入时与业务 SQL 共用同一事务，避免"业务已落库、日志没写上"的半成品）。
pub fn log_on(
    conn: &rusqlite::Connection,
    user: &str,
    module: &str,
    action: &str,
    detail: &str,
) -> DbResult<()> {
    conn.execute(
        "INSERT INTO audit_log(ts,user,module,action,detail) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            user,
            module,
            action,
            detail
        ],
    )?;
    Ok(())
}

/// 从行中读取金额（金额以 TEXT 存储）
pub fn read_money(row: &rusqlite::Row, idx: usize) -> rusqlite::Result<fincore::Money> {
    let s: String = row.get(idx)?;
    Ok(fincore::Money::parse_or_zero(&s))
}

/// 从行中读取可空金额
pub fn read_money_opt(row: &rusqlite::Row, idx: usize) -> rusqlite::Result<Option<fincore::Money>> {
    let s: Option<String> = row.get(idx)?;
    Ok(s.map(|x| fincore::Money::parse_or_zero(&x)))
}

/// 从行中读取可空日期
pub fn read_date_opt(row: &rusqlite::Row, idx: usize) -> rusqlite::Result<Option<NaiveDate>> {
    let s: Option<String> = row.get(idx)?;
    match s {
        None => Ok(None),
        Some(s) => Ok(NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok()),
    }
}

/// 金额写入参数：统一两位小数的十进制字符串
/// 读取账套里的一段 JSON 配置
pub fn options_json<T: serde::de::DeserializeOwned>(db: &Db, key: &str) -> Option<T> {
    db.meta_json::<T>(key)
}

/// 从备份文件名解析出它属于哪个账套（`None` 代表认不出来）。
///
/// 认的两种形状，时间戳都是「8 位日期 + `_` + 6 或 9 位时间 + `_` + key」：
/// - `<stamp>_<key>.fbk` —— 手工备份（见 Web 端 `create_backup`）；
/// - `auto_<stamp>_<key>.fbk` —— 自动备份。
///
/// 唯一一处「解析文件名」的实现放在这里，Web 端的列表/恢复/删除三处都调它。
/// 之所以不能图省事写成 `name.ends_with("_{key}.fbk")`：key 本身允许下划线，
/// 那样 `alice_202610` 的备份会被 key=`202610` 的账套认领 —— 跨租户读数据。
pub fn backup_name_key(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(&format!(".{BOOK_EXT}"))?;
    let stem = stem.strip_prefix("auto_").unwrap_or(stem);
    let bytes = stem.as_bytes();
    if bytes.len() < 16 {
        return None;
    }
    let digits = |s: &[u8]| s.iter().all(|b| b.is_ascii_digit());
    if !(digits(&bytes[..8]) && bytes[8] == b'_') {
        return None;
    }
    let rest = &stem[9..];
    let pos = rest.find('_')?;
    let time = &rest[..pos];
    if !(time.len() == 6 || time.len() == 9) || !digits(time.as_bytes()) {
        return None;
    }
    Some(&rest[pos + 1..])
}

/// 自动备份轮转：删除目录下 `auto_*.fbk` 中按修改时间排序最旧的，
/// 只保留最近 `keep` 份。`keep == 0` 表示不清理任何文件。
///
/// 只匹配 `auto_` 前缀的自动备份，绝不误删用户手工命名的备份。
pub fn prune_auto_backups(dir: &Path, keep: usize) -> DbResult<()> {
    prune_auto_by(dir, keep, |_| true)
}

/// 同上，但只轮转**属于 `key` 这个账套**的自动备份。
///
/// Web 端必须用这个：`backups/` 是所有账套共享的目录，按全局份数轮转会变成
/// 「谁备份得勤，谁把别人删得干净」。
pub fn prune_auto_backups_of(dir: &Path, key: &str, keep: usize) -> DbResult<()> {
    prune_auto_by(dir, keep, |name| backup_name_key(name) == Some(key))
}

fn prune_auto_by<F: Fn(&str) -> bool>(dir: &Path, keep: usize, want: F) -> DbResult<()> {
    if keep == 0 {
        return Ok(());
    }
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| FinError::io(e.to_string()))? {
        let entry = entry.map_err(|e| FinError::io(e.to_string()))?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("auto_") || !name.ends_with(&format!(".{BOOK_EXT}")) {
            continue;
        }
        if !want(&name) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(mt) = meta.modified() {
                files.push((mt, path));
            }
        }
    }
    if files.len() <= keep {
        return Ok(());
    }
    files.sort_by_key(|f| f.0); // 最旧的在前
    let excess = files.len() - keep;
    for (_, p) in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(p); // 删除失败不致命，只留下孤儿文件
    }
    Ok(())
}

/// 写入一段 JSON 配置到账套
pub fn set_options_json<T: serde::Serialize>(db: &Db, key: &str, v: &T) -> DbResult<()> {
    db.meta_set_json(key, v)
}

/// 读取账套参数。只依赖连接，因此可以在已开启的事务内调用
/// （`Db::options` 只是它的一层委托）。
pub fn options_of(conn: &rusqlite::Connection) -> fincore::BookOptions {
    conn.query_row("SELECT value FROM meta WHERE key='options'", [], |r| {
        r.get::<_, String>(0)
    })
    .ok()
    .and_then(|s| serde_json::from_str(&s).ok())
    .unwrap_or_default()
}

#[inline]
pub fn money_param(m: fincore::Money) -> String {
    m.fmt_plain()
}

/// 单据号前缀（账套参数 `doc_prefixes` 可自定义；空/未配置用内置默认）。
/// 键：po / so / req / quo / prod（采购订单/销售订单/请购/报价/生产订单）。
pub fn doc_prefix(db: &Db, kind: &str, default: &str) -> String {
    db.options()
        .doc_prefixes
        .get(kind)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// 按前缀取下一个序号（范围查询版，索引友好）。
///
/// 历史实现 `WHERE no LIKE '前缀%'` + `MAX(CAST(SUBSTR(no,N) AS INTEGER))` 会让
/// SQLite 无法使用 `no` 上的 UNIQUE 索引，退化成全表扫 + 临时排序：批量导入
/// N 张单据时每次取号 O(N)、整批 O(N²)（5000 单实测 105s）。这里把 WHERE 改成
/// `no >= 前缀 AND no < 上界` 直接吃索引。
/// 上界取「前缀末字符 +1」（'9'→':' 仍大于 '9'，SQLite 按码点比字符串），
/// 覆盖所有以 prefix 开头的字符串。
/// 语义与 MAX 版一致：无匹配/后缀非数字均按 0 处理，返回 next = max+1。
pub(crate) fn next_seq_by_prefix(
    conn: &rusqlite::Connection,
    table: &str,
    prefix: &str,
    suffix_start: usize,
    period: Option<i32>,
) -> DbResult<i64> {
    next_seq_by_prefix_col(conn, table, "no", prefix, suffix_start, period)
}

/// 同 `next_seq_by_prefix`，但单号列名可指定（`stock_batch` 用 `batch_no`）。
pub(crate) fn next_seq_by_prefix_col(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    prefix: &str,
    suffix_start: usize,
    period: Option<i32>,
) -> DbResult<i64> {
    let mut upper = prefix.to_string();
    if let Some(last) = upper.pop() {
        upper.push(char::from_u32(last as u32 + 1).unwrap_or('\u{10FFFF}'));
    }
    let period_clause = if period.is_some() {
        " AND period=?4"
    } else {
        ""
    };
    // 为什么是「范围过滤 + 数值 MAX」而不是「ORDER BY no DESC LIMIT 1」：
    // 后者看着更快，但拿的是**字典序**最大。两个坑：①后缀脏（`-ABC`、手改的号）
    // 排在数字后面，会被当成 0，号从头重发；②超过 999 之后 `{n:03}` 变成 4 位，
    // '1000' 字典序小于 '999'，取到的仍是 999，下一个号就撞了。
    // CAST 成整数取 MAX 与历史上的 `MAX(CAST(SUBSTR(no,N) AS INTEGER))` 完全同义，
    // 而 WHERE 换成范围后能吃 `no` 上的 UNIQUE 索引，不再全表扫（这才是原来的病根）。
    // 注意：CAST 的是**单号序号**，不是金额——金额一律 TEXT 存储、Rust 侧 Decimal 累加。
    let sql = format!(
        "SELECT MAX(CAST(SUBSTR({column}, ?3) AS INTEGER)) FROM {table} \
         WHERE {column} >= ?1 AND {column} < ?2{period_clause}"
    );
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = vec![
        Box::new(prefix.to_string()),
        Box::new(upper),
        Box::new(suffix_start as i64 + 1), // SQLite 的 SUBSTR 从 1 开始
    ];
    if let Some(p) = period {
        params.push(Box::new(p));
    }
    let params_ref: Vec<&dyn rusqlite::types::ToSql> = params.iter().map(|b| b.as_ref()).collect();
    let max: Option<i64> = conn.query_row(&sql, params_ref.as_slice(), |r| r.get(0))?;
    Ok(max.unwrap_or(0) + 1)
}

/// 取下一个单号，**并保证不与已有单号撞号**（索引友好 + 撞号顺延）。
///
/// 这是「COUNT(*) 取号」的正确替代品。COUNT 版有两个病：
///
/// 1. **O(n²)**：`WHERE no LIKE '前缀%'` 用不上索引，每次取号全表扫。
/// 2. **删单后撞号**：COUNT 少了 1，`count+1` 就会重新发出一个**已经存在**的号，
///    撞上 `no ... UNIQUE` 抛「保存失败」——用户看到的是报错，而不是自动跳号。
///    有顺延循环的几个（催款单/返工单/工序检验）早就绕开了，没有的这 5 个
///    （请购/报价/盘点/资产盘点/批次）一直是个坑。
///
/// 做法：先用范围查询取真·最大号（吃索引），再逐个验空；不空就 +1 继续。
/// 顺延上限 1000 次——真到这个量级说明数据本身有问题，宁可报错也不死循环。
///
/// `format` 负责把序号拼成单号（各表位数/分隔符不同），撞号检查用拼好的整串。
pub(crate) fn next_no_by_prefix(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    prefix: &str,
    suffix_start: usize,
    period: Option<i32>,
    format: impl Fn(i64) -> String,
) -> DbResult<String> {
    let start = next_seq_by_prefix_col(conn, table, column, prefix, suffix_start, period)?;
    for n in start..start + 1000 {
        let cand = format(n);
        let taken: i64 = conn.query_row(
            &std::format!("SELECT COUNT(*) FROM {table} WHERE {column}=?1"),
            rusqlite::params![&cand],
            |r| r.get(0),
        )?;
        if taken == 0 {
            return Ok(cand);
        }
    }
    Err(FinError::msg(std::format!(
        "{table} 的 {column} 连续 1000 个候选号都被占用（前缀 {prefix}），请检查数据"
    ))
    .into())
}

/// 给报表 SQL 追加数据范围条件（科目区间 + 仅本人填制的凭证）。
///
/// 调用方需保证 SQL 中分录表别名是 `e`、凭证表别名是 `v`，且 `params`
/// 已按现有占位符顺序放好参数（占位符编号按 `params.len()+1` 递增）。
pub(crate) fn push_report_scope(
    sql: &mut String,
    params: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    scope: &fincore::user::DataScope,
    username: &str,
) {
    let lo = scope.account_from.trim();
    if !lo.is_empty() {
        params.push(Box::new(lo.to_string()));
        sql.push_str(&format!(" AND e.account_code >= ?{}", params.len()));
    }
    let hi = scope.account_to.trim();
    if !hi.is_empty() {
        params.push(Box::new(hi.to_string()));
        sql.push_str(&format!(" AND e.account_code <= ?{}", params.len()));
    }
    if scope.own_voucher_only {
        params.push(Box::new(username.to_string()));
        sql.push_str(&format!(" AND v.prepared_by = ?{}", params.len()));
    }
}

/// 数量 / 单价 / 汇率 / 费率落库用：保留满精度。
///
/// 与 `money_param` 的区别是它不量化到 2 位。凡是被 `costing` 之类引擎按
/// QTY_DP(6) 以上口径参与的字段，写入都必须走这里，否则读回来已经丢了尾数。
#[inline]
pub fn exact_param(m: fincore::Money) -> String {
    m.fmt_exact()
}

/// SHA-256 十六进制摘要（小写，64 字符）。
///
/// 附件去重与银行流水内容指纹共用这一份实现：两处都只需要「同一串字节得到同一串
/// 文本」的稳定性，不用于任何安全用途（不防篡改、不做签名）。
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// LIKE 转义：把 `\`、`%`、`_` 逐个加 `\` 前缀，配合 `ESCAPE '\'` 使用。
///
/// 调用方统一用 `format!("%{}%", escape_like(kw))` 构造含通配符的查询参数，
/// 避免用户输入的 `%_\\` 被当成通配符（LIKE 注入导致越权/漏数）。
#[inline]
pub fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\\' || c == '%' || c == '_' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 测试用账套参数（所有测试夹具的唯一来源）
    ///
    /// 为什么要有这个函数：审核环节的生产默认值是**开**（`BookOptions::enable_audit`，
    /// 三权分离），但 findb 下有 8 处各自为政的本地夹具（`mem()`、以及
    /// advanced/automation/bank/funds/mgmt/settle 里的 `tmpdb()`），它们都直接用
    /// `BookOptions::default()`。默认值一翻，这 8 处会各自炸一遍，还得逐个加
    /// `enable_audit = false` —— 8 份重复代码，以后必然漂移。
    ///
    /// 统一到这里，并在此处写清**为什么测试要关两道闸门、生产默认都要开**：
    /// - 生产开（审核）：默认关等于「谁录的单谁就能记」，制单/审核/记账三权分离形同虚设。
    /// - 生产开（出纳签字）：现金/银行是内控风险最高的一块，默认关等于新建账套
    ///   一出生就在默认绕过出纳 —— 谁都不必做任何决定，就已经在绕了。
    /// - 测试关：这些用例的主题是结转、调汇、报表、核销、口径断言，不是两道闸门
    ///   本身。给每个补两步「审核 + 签字」只会淹没真正要测的东西，还会让失败报错
    ///   离病因十万八千里。
    /// - 两个默认值分别由 `vouchers::tests::audit_default_blocks_direct_post` 与
    ///   `vouchers::tests::cashier_gate_*` 盯住，finweb 侧由
    ///   `audit_default_on_for_new_books` 与 `require_cashier_gates_post_and_scopes_to_funds`
    ///   盯住。**夹具关掉不等于默认关掉。**
    ///
    /// ⚠️ 这两行**必须显式写出来**，不能靠 `..Default::default()` 继承。
    /// 实测过：require_cashier 的默认值从 false 改成 true 的那天，本文件下面这行
    /// 继承让 57 条单测集体变红，报错全是指向「凭证记账逻辑」。
    /// check-ci.js 会检查本函数是否把两道闸门都显式列出。
    pub(crate) fn test_opts() -> BookOptions {
        BookOptions {
            start_period: fincore::Period::new(2026, 1).unwrap(),
            enable_audit: false,
            require_cashier: false,
            ..Default::default()
        }
    }

    /// 测试用账套：内存库
    pub(crate) fn mem() -> Db {
        Db::in_memory(&test_opts()).unwrap()
    }

    /// 测试用账套：不内置管理员，用于「首次登录即管理员」流程测试
    pub(crate) fn mem_no_admin() -> Db {
        Db::in_memory_no_admin(&test_opts()).unwrap()
    }

    /// 测试用**文件**账套：跨连接共用缓存必须走真实文件。
    /// 内存库是 `:memory:` 私有的，第二条连接根本看不到它。
    pub(crate) fn filedb(name: &str) -> (Db, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("finbook_shared_{name}.fbk"));
        for e in ["fbk", "fbk-wal", "fbk-shm"] {
            let _ = std::fs::remove_file(
                std::env::temp_dir().join(format!("finbook_shared_{name}.{e}")),
            );
        }
        let db = Db::create(&path, &test_opts()).unwrap();
        (db, path)
    }

    /// 取号的**核心约定**：删单之后绝不能把已存在的号再发一次。
    ///
    /// 这条守的是用户能直接撞见的现象：录 3 张请购单（001/002/003），删掉 002，
    /// 再录一张 —— 老实现 `COUNT(*)+1` 算出 3，重新发出 `QG202601-003`，
    /// 撞 `purchase_req.no UNIQUE`，用户看到的是「保存失败」，而不是自动跳到 004。
    /// 同款坑在报价单/盘点单/资产盘点/批次五个取号点上都有。
    ///
    /// 现在统一走 `next_no_by_prefix`：先范围查询取真·最大号（吃索引），
    /// 再逐个验空、不空就顺延。
    #[test]
    fn next_no_skips_gaps_left_by_deleted_docs() {
        let db = mem();
        let p = fincore::Period::new(2026, 1).unwrap();
        let prefix = format!("QG{:04}{:02}", 2026, 1);
        // 造 001/002/003，然后删掉中间的 002
        for n in 1..=3 {
            db.conn()
                .execute(
                    "INSERT INTO purchase_req(no,period,date,item_code) VALUES(?1,?2,?3,'140301')",
                    rusqlite::params![format!("{prefix}-{n:03}"), p.ymm(), "2026-01-05"],
                )
                .unwrap();
        }
        db.conn()
            .execute(
                "DELETE FROM purchase_req WHERE no=?1",
                rusqlite::params![format!("{prefix}-002")],
            )
            .unwrap();
        // COUNT 只剩 2 → 老实现会发 003（已存在）；现在必须发 004
        let no = procurement::pr_next_no(&db, p).unwrap();
        assert_eq!(
            no,
            format!("{prefix}-004"),
            "删单后必须跳号，不能重发已存在的号"
        );
        // 顺延出来的号要能真的存进去（这才是「用户点保存能成功」的实证）
        let mut r = procurement::PurchaseReq {
            id: 0,
            no: no.clone(),
            period: p,
            date: NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
            item_code: "140301".into(),
            item_name: "原料".into(),
            qty: fincore::Money::parse_or_zero("10"),
            status: "draft".into(),
            requester: "张三".into(),
            memo: String::new(),
        };
        assert!(
            procurement::pr_save(&db, &mut r).is_ok(),
            "跳号取到的号必须能落库"
        );
        assert_eq!(
            procurement::pr_next_no(&db, p).unwrap(),
            format!("{prefix}-005")
        );
    }

    /// 顺延不能只跳一格：中间被占满时要继续往后找。
    ///
    /// 场景是「批量删 + 批量补录」：001..010 删掉 003..010（COUNT=2），
    /// 老实现发 003（空位，碰巧对），但补上 003 之后老实现会一直发 003 撞号。
    /// 新实现每次都从真·最大号出发逐个验空。
    #[test]
    fn next_no_walks_past_a_run_of_occupied_numbers() {
        let db = mem();
        let p = fincore::Period::new(2026, 1).unwrap();
        let prefix = format!("BJ{:04}{:02}", 2026, 1);
        for n in 1..=10 {
            db.conn()
                .execute(
                    "INSERT INTO quotation(no,period,date,item_code) VALUES(?1,?2,?3,'140501')",
                    rusqlite::params![format!("{prefix}-{n:03}"), p.ymm(), "2026-01-05"],
                )
                .unwrap();
        }
        for n in 3..=10 {
            db.conn()
                .execute(
                    "DELETE FROM quotation WHERE no=?1",
                    rusqlite::params![format!("{prefix}-{n:03}")],
                )
                .unwrap();
        }
        // 只剩 001/002，003..010 是真空位 → 下一个是 003
        assert_eq!(sales::quo_next_no(&db, p).unwrap(), format!("{prefix}-003"));
        // 把 003 补上，下一条必须跳到 004（不能撞）
        db.conn()
            .execute(
                "INSERT INTO quotation(no,period,date,item_code) VALUES(?1,?2,?3,'140501')",
                rusqlite::params![format!("{prefix}-003"), p.ymm(), "2026-01-05"],
            )
            .unwrap();
        assert_eq!(sales::quo_next_no(&db, p).unwrap(), format!("{prefix}-004"));
    }

    /// 范围查询取号必须与原 `MAX(CAST(SUBSTR(...)))` 语义完全一致。
    ///
    /// 改写取号是为了吃索引（LIKE 全表扫 → 范围扫），但**语义不能变**：
    /// 前缀不匹配的不算、后缀非数字的忽略、跨期间互不干扰。
    /// 这几条只要有一样漂了，用户就会看到号从头开始或者跳一大截。
    #[test]
    fn next_seq_by_prefix_matches_max_semantics() {
        let db = mem();
        let conn = db.conn();
        // 空表 → 1
        assert_eq!(
            next_seq_by_prefix(conn, "asset_count", "ZCPD202601", 11, None).unwrap(),
            1
        );
        // 三个正常号
        for n in [1, 2, 7] {
            conn.execute(
                "INSERT INTO asset_count(no,period,date) VALUES(?1,202601,'2026-01-05')",
                rusqlite::params![format!("ZCPD202601-{n:03}")],
            )
            .unwrap();
        }
        // 后缀非数字：原 MAX 版忽略它（CAST 成 0），这里也必须忽略
        conn.execute(
            "INSERT INTO asset_count(no,period,date) VALUES('ZCPD202601-ABC',202601,'2026-01-05')",
            [],
        )
        .unwrap();
        // 别的前缀：不能串进来
        conn.execute(
            "INSERT INTO asset_count(no,period,date) VALUES('ZCPD202699-042',202699,'2026-12-05')",
            [],
        )
        .unwrap();
        assert_eq!(
            next_seq_by_prefix(conn, "asset_count", "ZCPD202601", 11, None).unwrap(),
            8,
            "应取本前缀下最大数字 007 再 +1；'ZCPD202601-ABC' 与 ZCPD202699 段都不能算进来"
        );
        // 期间过滤：前缀相同但期间不匹配的行必须被排除。
        // 若取号漏了期间条件，就会看到 202601 那条的 005，多跳一格。
        conn.execute(
            "INSERT INTO asset_count(no,period,date) VALUES('ZCPD202602-005',202601,'2026-01-05')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO asset_count(no,period,date) VALUES('ZCPD202602-003',202602,'2026-02-05')",
            [],
        )
        .unwrap();
        assert_eq!(
            next_seq_by_prefix(conn, "asset_count", "ZCPD202602", 11, Some(202602)).unwrap(),
            4,
            "限定 202602 期间时只该看到 -003；-005 那条期间是 202601，不能算"
        );
        assert_eq!(
            next_seq_by_prefix(conn, "asset_count", "ZCPD202602", 11, None).unwrap(),
            6,
            "不限定期间时两条都算，取 -005 再 +1"
        );
    }

    /// 撞号顺延的兜底分支：候选号被占时必须往后找，不能直接发出去。
    ///
    /// 触发路径是「取最大号时被期间过滤挡住、但单号唯一性跨期间」：
    /// 202602 期间最大号是 003，算出候选 004；可 004 这个号已被一条
    /// **期间写成 202601** 的行占着（导入历史数据时期间填错就会这样）。
    /// 若不验空，直接把 004 发出去，落库时撞 UNIQUE —— 又回到「保存失败」。
    ///
    /// 生产调用点目前都传 `period=None`（前缀里已含年月，天然按期间隔离），
    /// 所以这条分支是**兜底**：防脏数据，也防将来真有按期间取号的调用方。
    #[test]
    fn next_no_by_prefix_skips_candidate_taken_in_another_period() {
        let db = mem();
        let conn = db.conn();
        let prefix = "ZCPD202602";
        for (no, period) in [
            ("ZCPD202602-001", 202602),
            ("ZCPD202602-002", 202602),
            ("ZCPD202602-003", 202602),
            // 脏数据：号是 202602 段的，期间却填成 202601
            ("ZCPD202602-004", 202601),
        ] {
            conn.execute(
                "INSERT INTO asset_count(no,period,date) VALUES(?1,?2,'2026-02-05')",
                rusqlite::params![no, period],
            )
            .unwrap();
        }
        // 限定 202602：MAX 只看到 003 → 候选 004，但 004 已被占 → 必须顺延到 005
        let no = next_no_by_prefix(conn, "asset_count", "no", prefix, 11, Some(202602), |n| {
            format!("{prefix}-{n:03}")
        })
        .unwrap();
        assert_eq!(
            no, "ZCPD202602-005",
            "候选号被别的期间占着时必须顺延，不能撞号"
        );
        // 不限定期间时 MAX 已看到 004，直接给 005，同样是 005
        let no = next_no_by_prefix(conn, "asset_count", "no", prefix, 11, None, |n| {
            format!("{prefix}-{n:03}")
        })
        .unwrap();
        assert_eq!(no, "ZCPD202602-005");
    }

    #[test]
    fn create_and_seed() {
        let db = mem();
        let (v, e, a) = db.stats().unwrap();
        assert_eq!((v, e), (0, 0));
        assert!(a > 100, "内置科目表应有一百多个科目，实际 {a}");
        assert_eq!(db.options().base_currency, "CNY");
        assert!(users::get(&db, "admin").unwrap().is_some());
    }

    /// 建账与导入账套也要过同一套参数校验。
    ///
    /// 这条守的是「**建出一个三天后才发现设置填错的账套**」：v1.8.27 把校验收进
    /// `Db::set_options`，但建账走的是 `create_with`，那条路当时没校 —— 于是
    /// 默认科目写成 `1122`（非末级）、预算控制拼成 `warning`，账套照样建得出来，
    /// 要等到第一次在参数页点保存才报错，那时业务已经在跑了。
    #[test]
    fn create_rejects_invalid_options() {
        let dir = std::env::temp_dir().join(format!("fb_badbook_{}", std::process::id()));
        let _ = std::fs::remove_file(&dir);

        let mut o = BookOptions::default();
        o.biz_accounts.ar = "1122".to_string(); // 非末级
        let err = match Db::create_no_admin(&dir, &o) {
            Ok(_) => panic!("非末级应收科目应当拒绝建账"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("1122"), "要指出是哪个科目：{err}");
        assert!(err.contains("末级"), "要讲清错在哪：{err}");
        assert!(!dir.exists(), "校验失败不应留下半个账套文件");

        o.biz_accounts.ar = "112201".to_string();
        o.budget_control = "warning".to_string(); // 拼错
        let err = match Db::create_no_admin(&dir, &o) {
            Ok(_) => panic!("拼错的预算控制应当拒绝建账"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("warning"), "要把填错的值带出来：{err}");

        // 改对之后必须能建成，别把好人也拦了
        o.budget_control = "warn".to_string();
        let db = Db::create_no_admin(&dir, &o).expect("合法参数应当建账成功");
        assert_eq!(db.options().budget_control, "warn");
        drop(db);
        let _ = std::fs::remove_file(&dir);
        // 路径没有扩展名，WAL/SHM 就是在原路径后面加后缀
        let mut wal = dir.clone().into_os_string();
        wal.push("-wal");
        let _ = std::fs::remove_file(wal);
        let mut shm = dir.clone().into_os_string();
        shm.push("-shm");
        let _ = std::fs::remove_file(shm);
    }

    /// 内存账套（测试夹具）也要过同一套参数校验。
    ///
    /// `create_with` 那条有 `create_rejects_invalid_options` 守着，但
    /// `in_memory_with` 里那段校验是逐字复制过来的 —— 复制过来的校验最容易
    /// 在后来的重构里被单独改掉一处，而它的用途恰恰是最广的：**所有测试**都
    /// 用内存账套建账，夹具参数写错时当场报错才好排查；放进内容库时静默
    /// 生成一个参数有问题的账套，会发现得比建账那条路更晚。
    #[test]
    fn in_memory_rejects_invalid_options() {
        let mut o = BookOptions::default();
        o.biz_accounts.ar = "1122".to_string(); // 非末级
        let err = match Db::in_memory(&o) {
            Ok(_) => panic!("非末级应收科目的内存账套也应当拒绝"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("1122"), "要指出是哪个科目：{err}");
        assert!(err.contains("末级"), "要讲清错在哪：{err}");
        // 必须由**建账前的**那道校验挡住，而不是建到一半由 `seed_builtin`
        // 结尾的 `set_options` 顺手报出来。两者报的都是同一批问题，但后者
        // 意味着「内置科目已经灌进库、事务却要回滚」，文案也少了这层前缀。
        // 不加这条断言的话，把前置校验整段删掉测试照样绿 —— v1.8.129 的
        // 变异 206 就是这么被「放过」的。
        assert!(
            err.contains("账套参数不合法："),
            "应当由建账前的前置校验报错，而不是建到一半由 set_options 兜出来：{err}"
        );

        // 改对之后必须能建出来，别把正常用例一起拦死
        o.biz_accounts.ar = "112201".to_string();
        let db = Db::in_memory(&o).expect("合法参数的内存账套应当建得出来");
        assert_eq!(db.options().biz_accounts.ar, "112201");
    }

    /// 汇率与数量/单价必须满精度落库。Money 的 Display 会截到 2 位，
    /// 所以这些字段只能走 exact_param。
    #[test]
    fn fx_rate_and_qty_roundtrip_full_precision() {
        use fincore::Money;
        let db = mem();
        let p = fincore::Period::new(2026, 1).unwrap();

        automation::fx_set(&db, p, "USD", Money::parse("7.2345").unwrap()).unwrap();
        let raw: String = db
            .conn()
            .query_row(
                "SELECT rate FROM fx_rate WHERE period=?1 AND currency=?2",
                rusqlite::params![p.ymm(), "USD"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(raw, "7.2345", "汇率落库被截断为 {raw}");
        let back = automation::fx_get(&db, p, "USD").unwrap().unwrap();
        assert_eq!(back.rate, Money::parse("7.2345").unwrap());

        let mv = business::StockMove {
            id: 0,
            period: p,
            biz_date: chrono::NaiveDate::from_ymd_opt(2026, 1, 5).unwrap(),
            kind: business::StockKind::Purchase,
            item: "A001".to_string(),
            warehouse: "W1".to_string(),
            batch_no: String::new(),
            qty: Money::parse("0.123456").unwrap(),
            price: Money::parse("9.876543").unwrap(),
            amount: Money::parse("1.22").unwrap(),
            voucher_id: None,
            memo: String::new(),
        };
        let id = business::stock_insert(&db, &mv).unwrap();
        let (q, pr): (String, String) = db
            .conn()
            .query_row("SELECT qty, price FROM stock_move WHERE id=?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(q, "0.123456", "数量落库被截断为 {q}");
        assert_eq!(pr, "9.876543", "单价落库被截断为 {pr}");
    }

    /// schema 已是最新版本时，重新打开账套走免写事务的快速路径，且数据完好。
    #[test]
    fn reopen_book_keeps_data_on_fast_path() {
        let dir = std::env::temp_dir().join(format!("finbook_test_reopen_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book.fbk");

        let p = fincore::Period::new(2026, 1).unwrap();
        {
            let db = Db::create(&path, &BookOptions::default()).unwrap();
            assert_eq!(schema::version(db.conn()), schema::SCHEMA_VERSION);
            automation::fx_set(&db, p, "EUR", fincore::Money::parse("7.8543").unwrap()).unwrap();
        }
        // 二次打开：版本已最新，init 应跳过 DDL，且已有数据可读回
        let db = Db::open(&path).unwrap();
        let rate = automation::fx_get(&db, p, "EUR").unwrap().unwrap().rate;
        assert_eq!(rate, fincore::Money::parse("7.8543").unwrap());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 版本号已是最新、但 DDL 里某张表缺失时，重新打开必须把它补建出来。
    /// 历史上 `invoice` / `prod_cost` 就是只加 DDL 没升 SCHEMA_VERSION，
    /// 快速路径若只看版本号，这两张表对老账套就永远回不来了。
    #[test]
    fn reopen_recreates_table_missing_at_current_version() {
        let dir = std::env::temp_dir().join(format!("finbook_test_repair_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("b2.fbk");

        {
            let db = Db::create(&path, &BookOptions::default()).unwrap();
            db.conn()
                .execute_batch("DROP TABLE invoice;")
                .expect("删表失败");
            assert_eq!(schema::version(db.conn()), schema::SCHEMA_VERSION);
        }
        let db = Db::open(&path).unwrap();
        let n: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='invoice'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "invoice 表应在重开时被补建");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `write_tx` 必须真的发 `BEGIN IMMEDIATE`：持有它之后，另一连接应立即抢不到
    /// 写锁。退回 DEFERRED 时 BEGIN 本身不拿锁，第二个连接就会成功，此测试失败。
    #[test]
    fn write_tx_holds_write_lock_from_begin() {
        let dir =
            std::env::temp_dir().join(format!("finbook_test_immediate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("b4.fbk");
        {
            let _ = Db::create(&path, &BookOptions::default()).unwrap();
        }
        let holder = Db::open(&path).unwrap();
        let other = Db::open(&path).unwrap();
        other
            .conn()
            .execute_batch("PRAGMA busy_timeout = 50;")
            .unwrap();

        let tx = holder.write_tx().expect("开写事务失败");
        let locked = other.conn().execute_batch("BEGIN IMMEDIATE;");
        assert!(
            locked.is_err(),
            "write_tx 只开了 DEFERRED 事务：另一连接仍能拿到写锁"
        );
        drop(tx);
        other
            .conn()
            .execute_batch("BEGIN IMMEDIATE; COMMIT;")
            .expect("事务释放后应能拿到写锁");
        drop(other);
        drop(holder);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 快速路径的实际收益：一个连接正持有写事务时，另一个连接仍应立即打开账套，
    /// 而不是等 busy_timeout 超时。旧实现每次 open 都跑 BEGIN IMMEDIATE + DDL，
    /// 纯读请求也会去抢写锁，Web 端并发下就是成片 500。
    #[test]
    fn open_is_not_blocked_by_another_write_tx() {
        let dir = std::env::temp_dir().join(format!("finbook_test_conc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("b3.fbk");
        {
            let _ = Db::create(&path, &BookOptions::default()).unwrap();
        }
        let writer = Db::open(&path).unwrap();
        writer
            .conn()
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("开写事务失败");
        let t = std::time::Instant::now();
        let reader = Db::open(&path);
        assert!(
            reader.is_ok() && t.elapsed() < std::time::Duration::from_secs(2),
            "只读打开被写事务挡住（耗时 {:?}）",
            t.elapsed()
        );
        writer.conn().execute_batch("COMMIT;").unwrap();
        drop(writer);
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn options_roundtrip() {
        let db = mem();
        let mut o = BookOptions::default();
        o.company = "某某科技有限公司".to_string();
        o.start_period = fincore::Period::new(2026, 3).unwrap();
        db.set_options(&o).unwrap();
        assert_eq!(db.options().company, "某某科技有限公司");
        assert_eq!(
            db.options().start_period,
            fincore::Period::new(2026, 3).unwrap()
        );
    }

    #[test]
    fn log_records() {
        let db = mem();
        db.log("admin", "凭证", "新增", "记-0001").unwrap();
        let logs = db.recent_logs(10).unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].user, "admin");
        assert_eq!(db.search_logs("记-0001", 10).unwrap().len(), 1);
        assert!(db.search_logs("不存在的关键字", 10).unwrap().is_empty());
    }

    #[test]
    fn integrity() {
        let db = mem();
        let r = db.integrity_check().unwrap();
        assert_eq!(r, vec!["ok".to_string()]);
    }

    #[test]
    fn backup_auto_with_retention() {
        let db = mem();
        let dir = std::env::temp_dir().join(format!("finbook_test_backup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 故意放一个手工命名的备份，验证轮转不会误删它
        let manual = dir.join("user_backup.fbk");
        std::fs::write(&manual, b"manual").unwrap();

        // 生成 5 份自动备份，保留 3 份
        for _ in 0..5 {
            db.backup_auto(&dir, 3).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20)); // 保证时间戳/修改时间不同
        }
        let autos: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("auto_"))
            .collect();
        assert_eq!(autos.len(), 3, "自动备份应只保留最近 3 份：{autos:?}");
        assert!(
            std::fs::read_dir(&dir).unwrap().any(|e| {
                e.ok()
                    .map(|x| x.file_name().to_string_lossy() == "user_backup.fbk")
                    .unwrap_or(false)
            }),
            "手工备份不应被轮转删除"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 备份文件名解析：手工备份与自动备份两种形状都要认，且不能跨账套串号。
    ///
    /// 回归背景：`backups/` 是所有账套共享的目录。曾用 `name.ends_with("_{key}.fbk")`
    /// 判断归属，key 本身允许下划线，于是 key=`202610` 的账套能认领
    /// `alice_202610` 的备份 —— 点「恢复」就把别人的账套装进自己名下。
    #[test]
    fn backup_name_key_parses_both_shapes_and_never_bleeds_across_books() {
        assert_eq!(backup_name_key("20261022_120000_alice.fbk"), Some("alice"));
        assert_eq!(
            backup_name_key("20261022_120000123_alice.fbk"),
            Some("alice"),
            "毫秒级时间戳（v1.8.7 起）也必须认"
        );
        assert_eq!(
            backup_name_key("auto_20261022_120000123_alice.fbk"),
            Some("alice"),
            "自动备份的 auto_ 前缀要能剥掉"
        );
        assert_eq!(
            backup_name_key("auto_20261022_120000_alice_202610.fbk"),
            Some("alice_202610"),
            "带下划线的 key 必须整段返回"
        );
        // 形状不符一律不认（宁可少列一份，也不能张冠李戴）
        assert_eq!(backup_name_key("not-a-backup.fbk"), None);
        assert_eq!(
            backup_name_key("2026102_120000_alice.fbk"),
            None,
            "日期必须 8 位"
        );
        assert_eq!(
            backup_name_key("20261022_12000_alice.fbk"),
            None,
            "时间必须 6 或 9 位"
        );
        assert_eq!(backup_name_key("20261022_120000_alice.fbk2"), None);
        assert_eq!(backup_name_key("20261022_120000.fbk"), None, "没有 key 段");
    }

    /// Web 端自动备份：文件名必须带账套 key，轮转只删本账套的旧份。
    ///
    /// 两个后果都不是理论上的：不带 key → 界面按文件名认领账套，这份备份
    /// **一条也列不出来**（等于白备份）；轮转不按 key 过滤 → A 账套每备份一次
    /// 就删掉 B 账套一份，越活跃的账套把别人删得越干净。
    #[test]
    fn backup_auto_for_book_names_include_key_and_prune_only_own_files() {
        let db = mem();
        let dir =
            std::env::temp_dir().join(format!("finbook_test_backup_key_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 另一个账套的自动备份：它绝不能被本账套的轮转删掉
        let other = dir.join("auto_20260101_000000alice_other.fbk");
        std::fs::write(&other, b"other").unwrap();

        let mut made = 0;
        for _ in 0..4 {
            let p = db.backup_auto_for_book(&dir, "alice", 2).unwrap();
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            assert_eq!(
                backup_name_key(&name),
                Some("alice"),
                "自动备份名必须能被界面认出属于 alice：{name}"
            );
            made += 1;
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(made, 4);

        let own: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| backup_name_key(n) == Some("alice"))
            .collect();
        assert_eq!(own.len(), 2, "本账套只保留 2 份：{own:?}");
        assert!(other.exists(), "别的账套的自动备份不能被本账套的轮转删掉");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 时间戳撞车时不能靠「追加序号」消解：那会破坏 `auto_时间_key` 的形状。
    ///
    /// 这里验证同一毫秒内连调两次也仍然产出两个**形状合法**的文件名
    /// （内部会等到下一毫秒重取，而不是退化成 `auto_..._alice_1.fbk`）。
    #[test]
    fn backup_auto_for_book_keeps_name_shape_on_stamp_collision() {
        let db = mem();
        let dir = std::env::temp_dir().join(format!(
            "finbook_test_backup_collide_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = db.backup_auto_for_book(&dir, "alice", 0).unwrap();
        let b = db.backup_auto_for_book(&dir, "alice", 0).unwrap();
        assert_ne!(a, b, "两次备份必须是两个文件");
        for p in [&a, &b] {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            assert_eq!(
                backup_name_key(&name),
                Some("alice"),
                "撞车后名字仍要能认出账套：{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 审计日志裁剪「到期才跑」：没到期必须一次都不跑，到期必须真的裁并打时间戳。
    ///
    /// 回归背景：`security::audit_trim` 早就写好了，但全仓零调用 —— 审计日志只增
    /// 不减，一个日活几百笔的小厂账套跑两年就是几十万行，`recent_logs` 的分页和
    /// 备份体积都被它拖累。这条测试确保它真的被接上了，而不是又写了个没人调的 API。
    #[test]
    fn audit_trim_if_due_respects_window_and_actually_trims() {
        let db = mem();
        for i in 0..600 {
            db.log("u1", "测试", "灌数据", &format!("第 {i} 条"))
                .unwrap();
        }
        let before = db.recent_logs(5000).unwrap().len();
        assert_eq!(before, 600, "前置条件：应该正好 600 条");

        // 第一次调用：从没跑过 → 必须真裁，且只留 300 条
        let n = db.audit_trim_if_due(300, 24).unwrap();
        assert_eq!(n, 300, "应删掉 300 条（600 - 300）");
        let left = db.recent_logs(5000).unwrap().len();
        assert!(
            left <= 301,
            "裁剪后应只剩 300 条左右（含裁剪自身写的审计），实际 {left}"
        );
        assert!(!db.audit_trim_is_due(24), "刚跑完不能立刻再跑");

        // 同一个窗口内再调：不裁、返回 0
        assert_eq!(db.audit_trim_if_due(300, 24).unwrap(), 0, "没到期不该再裁");
    }

    /// 自动备份「到期才跑」：第一次必有、同一窗口内第二次必须没有。
    ///
    /// 这条防的是「定时器每分钟都备份一次」——60s 的轮询循环里如果不判到期，
    /// 一天就是 1440 份备份，`backups/` 会先把磁盘写满再被轮转删掉。
    #[test]
    fn auto_backup_if_due_runs_once_per_window() {
        let db = mem();
        let dir =
            std::env::temp_dir().join(format!("finbook_test_auto_due_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let first = db.auto_backup_if_due(&dir, "alice", 3, 6).unwrap();
        let p = first.expect("从没跑过，第一次必须备份");
        assert!(p.exists(), "备份文件应该真的落在磁盘上：{}", p.display());
        assert!(!db.auto_backup_is_due(6), "刚备份完不能立刻再备份");

        let second = db.auto_backup_if_due(&dir, "alice", 3, 6).unwrap();
        assert!(second.is_none(), "同一窗口内不该重复备份");

        // 窗口设为 0 小时 → 立刻到期，必须再备份一次
        let third = db.auto_backup_if_due(&dir, "alice", 3, 0).unwrap();
        assert!(third.is_some(), "窗口为 0 时应立即再备份");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_vouchers_clears_dangling_business_links() {
        let db = mem();
        db.conn()
            .execute(
                "INSERT INTO payroll(period, employee, voucher_id, paid_voucher_id, social_voucher_id)
                 VALUES(202601, 'E001', 11, 12, 13)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO advance(period, date, paid_voucher_id, settle_voucher_id)
                 VALUES(202601, '2026-01-05', 21, 22)",
                [],
            )
            .unwrap();

        db.clear_vouchers().unwrap();

        let (v, paid, social): (Option<i64>, Option<i64>, Option<i64>) = db
            .conn()
            .query_row(
                "SELECT voucher_id, paid_voucher_id, social_voucher_id FROM payroll",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((v, paid, social), (None, None, None));
        let (paid, settle): (Option<i64>, Option<i64>) = db
            .conn()
            .query_row(
                "SELECT paid_voucher_id, settle_voucher_id FROM advance",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((paid, settle), (None, None));
    }

    /// 「到点才跑 ANALYZE」的判定必须两头都对。
    ///
    /// 这个机制最容易被写成「永远不跑」或「每次都跑」，两种都不报错：
    /// - 永远不跑 → 统计永远是建库那天的，症状是「用久了变慢」，没人会想到是这里；
    /// - 每次都跑 → 60s 轮询里每账套每次全表扫一遍，白白吃掉 IO。
    ///
    /// 所以两个方向都要断言，还要钉住「跑完之后时间戳真的写下去了」。
    #[test]
    fn analyze_if_due_runs_once_per_window_and_stamps_the_time() {
        let db = mem();
        // 从没跑过 → 必须跑
        assert!(
            db.meta_get(META_LAST_ANALYZE).is_none(),
            "前置条件：初始无时间戳"
        );
        assert!(db.analyze_is_due(24 * 7), "从没跑过必须判为到期");
        assert!(db.analyze_if_due(24 * 7).unwrap(), "第一次必须真的跑");

        // 刚跑完 → 同一窗口内不能再跑
        let stamp = db.meta_get(META_LAST_ANALYZE).expect("必须写下时间戳");
        assert_eq!(
            stamp.len(),
            19,
            "时间戳格式应为 YYYY-MM-DD HH:MM:SS：{stamp}"
        );
        assert!(!db.analyze_is_due(24 * 7), "刚跑完不应再次到期");
        assert!(!db.analyze_if_due(24 * 7).unwrap(), "窗口内不该重复跑");
        assert_eq!(
            db.meta_get(META_LAST_ANALYZE).as_deref(),
            Some(stamp.as_str()),
            "没真跑就不该刷新时间戳（否则会把真正的到期时间一直往后推）"
        );

        // 把时间戳改到窗口之前 → 必须重新到期
        let old = (chrono::Local::now() - chrono::Duration::hours(24 * 7 + 1))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        db.meta_set(META_LAST_ANALYZE, &old).unwrap();
        assert!(db.analyze_is_due(24 * 7), "超出窗口必须重新到期");
        assert!(db.analyze_if_due(24 * 7).unwrap());
        assert_ne!(
            db.meta_get(META_LAST_ANALYZE).as_deref(),
            Some(old.as_str()),
            "重跑后时间戳必须更新"
        );

        // 时间戳坏了（手工改过 meta / 老版本留下的格式）→ 当作从没跑过，不能崩
        db.meta_set(META_LAST_ANALYZE, "2026/01/01 坏格式").unwrap();
        assert!(
            db.analyze_is_due(24 * 7),
            "解析不了的旧值必须当作没跑过（宁可多跑一次）"
        );
        assert!(db.analyze_if_due(24 * 7).unwrap());
    }

    /// `init` 完成时必须已经建出 `sqlite_stat1`。
    ///
    /// 只断言「`analyze()` 没报错」是不够的：`ANALYZE` 是 SQLite 的静默操作，
    /// 写错表名或不给表名都可能「成功但什么都没做」。统计表存在与否才是硬证据。
    ///
    /// 这条盯的是 `init` 尾部那次 `ANALYZE`。它当初特意放在 `COMMIT` 之后、
    /// 且用 `let _ =` 吞掉失败 —— 于是「忘了跑」和「跑了但没生效」都不会让任何
    /// 测试变红，只能靠这条断言把住。
    #[test]
    fn init_leaves_query_plan_statistics_behind() {
        let db = mem();
        let n: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sqlite_stat1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            n, 1,
            "init 收尾必须跑过 ANALYZE（否则优化器只有硬编码默认基数）"
        );

        // 显式再跑一次也不能出错；VACUUM 之后统计会过期，所以两者成对出现
        db.analyze().unwrap();
        db.vacuum_and_analyze().unwrap();
    }

    /// 造一张借贷各 100 的已记账凭证（直接写库，不走业务校验链）。
    ///
    /// 共用缓存的测试要的是「有没有重算」，不是「凭证能不能存」，
    /// 走 `vouchers::save` 还得补齐辅助核算与数量，噪音大于收益。
    fn seed_posted_voucher(db: &Db, no: i64) {
        db.conn()
            .execute(
                "INSERT INTO voucher(period,date,word,no,status,prepared_by,memo)
                 VALUES(202601,'2026-01-15','记',?1,'posted','张三','缓存测试')",
                [no],
            )
            .unwrap();
        let vid: i64 = db
            .conn()
            .query_row("SELECT id FROM voucher WHERE no=?1", [no], |r| r.get(0))
            .unwrap();
        for (line, code, d, c) in [(1, "1001", "100.00", "0"), (2, "1002", "0", "100.00")] {
            db.conn()
                .execute(
                    "INSERT INTO voucher_entry(voucher_id,period,line,summary,account_code,debit,credit)
                     VALUES(?1,202601,?2,'缓存测试',?3,?4,?5)",
                    rusqlite::params![vid, line, code, d, c],
                )
                .unwrap();
        }
    }

    #[test]
    fn shared_cache_is_reused_across_connections_then_dropped_on_foreign_write() {
        let (writer, path) = filedb("shared_hit");
        seed_posted_voucher(&writer, 1);

        // 请求 A：新连接 + 该账套的共用池 → 计算并写进池子
        let watch = rusqlite::Connection::open(&path).unwrap();
        let pool = std::sync::Arc::new(SharedCache::new(watch).unwrap());
        let a = Db::open_no_migrate(&path)
            .unwrap()
            .with_shared(pool.clone());
        let q = crate::balances::BalanceQuery::period(fincore::Period::new(2026, 1).unwrap());
        let first = crate::balances::BalanceSnapshot::load_shared(&a, &q).unwrap();

        // 请求 B：另一条新连接，同一个池 → 必须命中共用池里的同一个对象
        let b = Db::open_no_migrate(&path)
            .unwrap()
            .with_shared(pool.clone());
        let second = crate::balances::BalanceSnapshot::load_shared(&b, &q).unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "同一账套、同一查询条件，第二个请求应直接命中缓存（不重算）"
        );

        // 请求 C 之前先让「别的连接」写一笔 → 池子必须整体作废
        seed_posted_voucher(&writer, 2);
        let c = Db::open_no_migrate(&path)
            .unwrap()
            .with_shared(pool.clone());
        let third = crate::balances::BalanceSnapshot::load_shared(&c, &q).unwrap();
        assert!(
            !std::sync::Arc::ptr_eq(&first, &third),
            "别的连接写入后必须重算，否则报表显示的仍是写入前的数字"
        );
        assert_ne!(
            first.for_account("1001", None).end(),
            third.for_account("1001", None).end(),
            "重算后的余额应当反映出新凭证（这才是作废缓存的理由）"
        );
    }

    #[test]
    fn shared_cache_chart_also_follows_foreign_writes() {
        let (writer, path) = filedb("shared_chart");
        let watch = rusqlite::Connection::open(&path).unwrap();
        let pool = std::sync::Arc::new(SharedCache::new(watch).unwrap());
        let a = Db::open_no_migrate(&path)
            .unwrap()
            .with_shared(pool.clone());
        // 必须走 `chart`（内部走 `chart_cache_get`）而不是 `list`
        // —— `list` 是裸 SQL，压根不碰缓存，用它做断言等于什么都没测。
        assert!(crate::accounts::chart(&a).unwrap().get("1491").is_none());

        // 另一条连接新增一个科目
        let mut acct = fincore::Account::from_code("1491", "缓存测试专用").unwrap();
        acct.name = "缓存测试专用".to_string();
        crate::accounts::insert(&writer, &acct).unwrap();

        let b = Db::open_no_migrate(&path).unwrap().with_shared(pool);
        assert!(
            crate::accounts::chart(&b).unwrap().get("1491").is_some(),
            "科目表缓存也必须跟着别人的写入失效，否则新科目在网页上不出现"
        );
    }
}
