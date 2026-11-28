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
/// 键里已经带了「本连接累计写行数」，所以不需要在写入时主动清理：
/// 任何一次写入都会让旧键不再被命中，最坏情况只是多留了几份过期快照。
/// 因此这里只需要一个上限，超出就整体清空——比维护 LRU 简单得多，
/// 而且清空的代价只是下一批查询变回原速。
///
/// 已知边界（刻意接受，别以为是漏洞）：缓存跟着 `Db` 走，**别的进程**写同一个
/// 账套文件不会让本进程的缓存失效。桌面版独占账套文件；网页版每个请求
/// `BookRegistry::open` 都新建一个 `Db`（新连接），缓存在请求结束时就丢了，
/// 下一个请求自然是新数据。真要跨进程共享账套，得换成按文件 mtime 或
/// `PRAGMA data_version` 做键——那时再改这里。
#[derive(Default)]
pub(crate) struct SnapCache {
    map: std::collections::HashMap<String, std::sync::Arc<crate::balances::BalanceSnapshot>>,
}

/// 缓存条数上限。一个报表页最多用 3~4 份快照，32 条足够覆盖
/// 「来回切几个期间看数」的桌面端用法。
const SNAP_CACHE_CAP: usize = 32;

/// 账套数据库连接
pub struct Db {
    conn: Connection,
    path: PathBuf,
    snap_cache: std::sync::Mutex<SnapCache>,
    /// 科目表缓存：(本连接累计写行数, 科目表)。
    ///
    /// 科目表在一个请求里会被取几十次（每条分录补齐辅助核算、每次余额查询、
    /// 每张报表），而它只在「改科目」时变。键同样用 `total_changes()`——
    /// 任何科目增删改都会让它变大，缓存自然失效，不需要在任何写入口埋钩子。
    chart_cache: std::sync::Mutex<Option<(i64, fincore::account::Chart)>>,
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
    /// 取一份缓存的余额快照（键已含连接级写入计数，见 `BalanceSnapshot::cache_key`）
    pub(crate) fn snap_cache_get(
        &self,
        key: &str,
    ) -> Option<std::sync::Arc<crate::balances::BalanceSnapshot>> {
        // 中毒锁不影响正确性：缓存只是加速，拿不到就重算
        let c = self.snap_cache.lock().unwrap_or_else(|e| e.into_inner());
        c.map.get(key).cloned()
    }

    pub(crate) fn snap_cache_put(
        &self,
        key: String,
        snap: std::sync::Arc<crate::balances::BalanceSnapshot>,
    ) {
        let mut c = self.snap_cache.lock().unwrap_or_else(|e| e.into_inner());
        if c.map.len() >= SNAP_CACHE_CAP {
            c.map.clear();
        }
        c.map.insert(key, snap);
    }

    /// 科目表缓存（见 `chart_cache` 字段的说明）
    pub(crate) fn chart_cache_get(&self) -> Option<fincore::account::Chart> {
        let gen = self.conn.total_changes() as i64;
        let c = self.chart_cache.lock().unwrap_or_else(|e| e.into_inner());
        match c.as_ref() {
            Some((g, ch)) if *g == gen => Some(ch.clone()),
            _ => None,
        }
    }

    pub(crate) fn chart_cache_put(&self, chart: &fincore::account::Chart) {
        let gen = self.conn.total_changes() as i64;
        let mut c = self.chart_cache.lock().unwrap_or_else(|e| e.into_inner());
        *c = Some((gen, chart.clone()));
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
    /// 命名 `auto_YYYYMMDD_HHMMSSmmm.fbk`（毫秒级防止同一秒冲突），
    /// 供 [`prune_auto_backups`] 识别。
    pub fn backup_auto<P: AsRef<Path>>(&self, dir: P, keep: usize) -> DbResult<PathBuf> {
        let dir = dir.as_ref().to_path_buf();
        let base = format!("auto_{}", chrono::Local::now().format("%Y%m%d_%H%M%S%3f"));
        // 毫秒级时间戳极少冲突；万一冲突（时钟回拨等）则追加序号
        let mut path = dir.join(format!("{base}.{BOOK_EXT}"));
        let mut n = 1;
        while path.exists() {
            path = dir.join(format!("{base}_{n}.{BOOK_EXT}"));
            n += 1;
        }
        self.backup(&path)?;
        prune_auto_backups(&dir, keep)?;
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
        let Some(last) = self.meta_get(META_LAST_ANALYZE) else {
            return true;
        };
        let Ok(t) = chrono::NaiveDateTime::parse_from_str(&last, "%Y-%m-%d %H:%M:%S") else {
            return true;
        };
        let elapsed = chrono::Local::now().naive_local().signed_duration_since(t);
        elapsed.num_hours() >= hours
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
        self.meta_set(
            META_LAST_ANALYZE,
            &chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        )?;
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

/// 自动备份轮转：删除目录下 `auto_*.fbk` 中按修改时间排序最旧的，
/// 只保留最近 `keep` 份。`keep == 0` 表示不清理任何文件。
///
/// 只匹配 `auto_` 前缀的自动备份，绝不误删用户手工命名的备份。
pub fn prune_auto_backups(dir: &Path, keep: usize) -> DbResult<()> {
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
}
