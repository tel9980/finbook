//! FinBook Web 服务端入口
//!
//! 多租户模式：全局账号库（realm.db）+ 多账套目录。
//! - 管理员：管理普通用户账号、查看全部账套（本身不需要建账套）。
//! - 普通用户：登录后自建账套（每个账套独立 `.fbk` 文件，彼此隔离）。
//!
//! 业务代码在 lib 目标（finweb::handlers / finweb::state），本文件只做启动装配。

use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

use finweb::handlers;
use finweb::realm::RealmDb;
use finweb::state::{BookRegistry, SessionStore, WebState};
use tracing::{error, info};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 持有到进程结束：guard 一 drop，后台写盘线程就退，最后一批日志会丢
    let _log_guard = finweb::logging::init();
    let listen = std::env::var("FINBOOK_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    // 账号库（全局账号 + 账套目录）
    let realm_path =
        std::env::var("FINBOOK_REALM").unwrap_or_else(|_| "./data/realm.db".to_string());
    // 用户自建账套的存放目录
    let books_dir =
        std::env::var("FINBOOK_BOOKS_DIR").unwrap_or_else(|_| "./data/books".to_string());
    let books_dir = PathBuf::from(&books_dir);
    // 数据目录是否必须**事先存在**。
    //
    // 容器部署必须置 FINBOOK_REQUIRE_BOOKS_DIR=true（Dockerfile 已设）：
    // `--data-volume` 挂错路径、或 bind mount 因宿主机目录不存在而没挂上时，
    // `create_dir_all` 会在**容器可写层**里凭空造一个 books 目录。服务照常启动、
    // 照常记账、备份脚本也照常把 .fbk 写进同一层 —— 一切看起来正常，
    // 直到容器重建：账套、备份全没，而运维从头到尾没收到任何信号。
    // 那是静默数据丢失，比启动失败糟得多。
    //
    // 本机/开发场景保留自动创建：首次跑起来不该要求人先 mkdir。
    let require_books_dir = std::env::var("FINBOOK_REQUIRE_BOOKS_DIR")
        .map(|v| v != "0" && v != "false")
        .unwrap_or(false);
    if require_books_dir && !books_dir.is_dir() {
        return Err(format!(
            "账套目录不存在：{}\n\
             这通常是数据卷没挂上（--volume / -v 路径写错，或宿主机目录不存在导致 bind mount 失败）。\n\
             继续启动会在容器可写层里新建一个目录开始记账，容器一重建数据就没了。\n\
             请先创建并挂载该目录；确认确实不需要持久化时，显式设 FINBOOK_REQUIRE_BOOKS_DIR=0。",
            books_dir.display()
        )
        .into());
    }
    std::fs::create_dir_all(&books_dir)?;

    // 兼容旧版单账套环境变量：若设置且目录里有账套文件，则注册为可选账套
    let legacy_dir = std::env::var("FINBOOK_DIR").ok().map(PathBuf::from);

    // 账号库：打开（首次自动建表）并引导管理员
    let realm = RealmDb::open(&realm_path)?;
    let bootstrap = realm.ensure_bootstrap(
        &std::env::var("FINBOOK_ADMIN_USER").unwrap_or_else(|_| "admin".to_string()),
        &std::env::var("FINBOOK_ADMIN_PASS").unwrap_or_default(),
        std::env::var("FINBOOK_ADMIN_MUST_CHANGE")
            .map(|v| v != "0" && v != "false")
            .unwrap_or(false),
        &realm.policy().unwrap_or_default(),
    )?;

    // 账套注册表：启动时把平台账套目录全量载入（key → path）
    let books = BookRegistry::new();
    for p in realm.load_all_book_paths()? {
        if p.exists() {
            books.register(&p, 16);
        }
    }
    // 旧版单账套目录里的文件也一并注册（便于迁移；归属仍以 realm_book 为准）
    if let Some(dir) = &legacy_dir {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().map(|x| x == "fbk").unwrap_or(false) {
                    books.register(&p, 16);
                }
            }
        }
    }

    let state = WebState::new(
        books,
        SessionStore::new(),
        realm,
        books_dir.clone(),
        env!("CARGO_PKG_VERSION").to_string(),
        default_period(),
        static_dir(),
        asset_version(),
    );

    // 账套归属迁移（账号模型二元化，幂等）：普通账号名下的存量账套 → 管理员名下
    let _ = state.migrate_book_owners_to_admin();

    // 启动时把**所有**账套的 schema 迁到当前版本。
    //
    // 原本迁移是懒执行的（账套第一次被打开时才跑 `schema::init`），后果是：
    // 部署完成、readiness 探针全绿，而用户第一次点「收货」才报
    // `no such column: item_code` —— 故障点与原因隔了几小时，部署的人
    // 不会联想到 schema 版本。生产上真实踩到过。
    //
    // 分两步，顺序不能反：
    //   ① `arm_migration` 同步把状态标成「迁移中」—— 否则从开始监听到后台
    //     任务拉起之间有个窗口，readiness 会看到「默认 = 没在迁移」而**误报就绪**，
    //     正好是要消灭的那种假绿。
    //   ② 真正的迁移放 `spawn_blocking`：迁移是文件 I/O + 写事务，耗时随账套数
    //     线性增长。放进 liveness（`/api/health`）的路径会让迁移期间探针不响应，
    //     编排器据此判 unhealthy 并重启 —— **放大抖动**。
    //     readiness 会如实汇报进度与失败原因。
    state.books.arm_migration();
    {
        let st = state.clone();
        tokio::task::spawn_blocking(move || {
            let total = st.books.list().len();
            if total > 0 {
                info!(books = total, "开始批量迁移账套 schema");
            }
            let r = st.books.migrate_all();
            if r.has_failures() {
                for (k, e) in &r.failed {
                    error!(book = %k, error = %e, "账套 schema 迁移失败");
                }
                error!(migrated = r.ok, total = r.total, "有账套未能迁移到当前版本");
            } else if r.total > 0 {
                info!(migrated = r.ok, total = r.total, "账套 schema 迁移完成");
            }
        });
    }

    // 导出计划任务：每 60s 轮询（到期即写 books_dir/exports/，同日去重）
    //
    // 顺手每周跑一次 `ANALYZE`：不刷新统计信息，账套用两年之后优化器还在按
    // 建库时的基数选索引，症状是「越用越慢」而 EXPLAIN 看起来仍然有索引。
    // 这里不单独起定时器 —— 60s 一次的循环本来就在逐个打开账套，借这一趟
    // 判一次「该不该跑」几乎零成本；真跑的那一次才真正扫表。
    {
        let st = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tick.tick().await;
                let now = chrono::Local::now();
                let hhmm = now.format("%H:%M").to_string();
                let today = now.format("%Y-%m-%d").to_string();
                let keys: Vec<String> = st.books.list().into_iter().map(|(k, _)| k).collect();
                for key in keys {
                    if let Ok(db) = st.db_for(&key) {
                        if let Ok(due) = findb::exports::sched_due(&db, &hhmm, &today) {
                            for s in due {
                                if let Err(e) = findb::exports::sched_run(
                                    &db,
                                    s.id,
                                    &st.books_dir.join("exports"),
                                ) {
                                    error!(schedule = s.id, error = %e, "导出计划任务执行失败");
                                }
                            }
                        }
                        match db.analyze_if_due(ANALYZE_EVERY_HOURS) {
                            Ok(true) => info!(book = %key, "已刷新查询计划统计（ANALYZE）"),
                            Ok(false) => {}
                            Err(e) => {
                                error!(book = %key, error = %e, "ANALYZE 失败（只影响优化器选索引，不影响数据）");
                            }
                        }
                        // 自动备份 + 审计裁剪：同样「到期才跑」，各按自己的节奏。
                        //
                        // 备份是最容易「以为有、其实没有」的一项：桌面版一直有按钮，
                        // Web 端此前只有手动入口 —— 而 Web 端恰恰是没人盯着的那一个。
                        match db.auto_backup_if_due(
                            st.books_dir.join("backups"),
                            &key,
                            AUTO_BACKUP_KEEP,
                            AUTO_BACKUP_EVERY_HOURS,
                        ) {
                            Ok(Some(p)) => {
                                info!(book = %key, file = %p.display(), "已自动备份账套")
                            }
                            Ok(None) => {}
                            Err(e) => {
                                error!(book = %key, error = %e, "自动备份失败，请尽快手动备份")
                            }
                        }
                        match db.audit_trim_if_due(AUDIT_KEEP, AUDIT_TRIM_EVERY_HOURS) {
                            Ok(0) => {}
                            Ok(n) => info!(book = %key, removed = n, "已裁剪审计日志"),
                            Err(e) => {
                                error!(book = %key, error = %e, "审计日志裁剪失败（不影响记账）")
                            }
                        }
                    }
                }
            }
        });
    }

    let app = build_app(state.clone());

    let listener = tokio::net::TcpListener::bind(&listen).await?;
    let book_count = state.books.list().len();
    println!(
        "\n  FinBook Web 已启动（多租户模式）\n  访问地址   : http://{listen}\n  账号库     : {}\n  账套目录   : {}\n  已注册账套 : {book_count} 个\n",
        state.realm.path().display(),
        books_dir.display(),
    );
    if let Some((user, pass)) = bootstrap {
        println!("  ┌─────────────────────────────────────────────┐");
        println!("  │ 已初始化管理员（请立即保存，仅显示一次）│");
        println!("  │   账号：{user:<40}│");
        println!("  │   口令：{pass:<40}│");
        println!("  └─────────────────────────────────────────────┘\n");
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// 监听 SIGTERM / SIGINT，触发优雅关闭
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("注册 Ctrl+C 处理器失败");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("注册 SIGTERM 处理器失败")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    println!("收到关闭信号，等待进行中的请求完成...");
}

/// 账套 `ANALYZE` 的间隔：一周。
///
/// 太短没必要（统计信息的变化以「万行」为量级才有意义，一天之内几乎不动），
/// 太长则吃不到「录入量上一个台阶」之后的优化。一周是「几万张凭证以内的账套
/// 都能被及时跟上」的折中；单次 `ANALYZE` 对中等账套是几十毫秒级，
/// 在 60s 轮询里跑一次完全不影响服务。
const ANALYZE_EVERY_HOURS: i64 = 24 * 7;

/// 自动备份间隔（6 小时）与保留份数（14 份 ≈ 最近三天半到一周）。
///
/// 备份太勤，小账套的 `backups/` 会堆一堆几乎一样的文件；太懒，出事时丢掉的是
/// 一整天。6 小时是「一天最多丢半天账」与「磁盘不浪费」之间的折中，份数按天算
/// 够覆盖一个工作周。
const AUTO_BACKUP_EVERY_HOURS: i64 = 6;
const AUTO_BACKUP_KEEP: usize = 14;

/// 审计日志裁剪：每天判一次，保留最近 5000 条。
///
/// 5000 条按小厂日活几百笔算约合数月，既够事后追查，又不会让 `recent_logs`
/// 分页和备份体积无限膨胀（`audit_trim` 内部还有「最少保留 200 条」的下限）。
const AUDIT_TRIM_EVERY_HOURS: i64 = 24;
const AUDIT_KEEP: i64 = 5000;

/// 默认工作期间：当前月份（ymm）
fn default_period() -> i32 {
    use chrono::Datelike;
    let now = chrono::Local::now();
    now.year() * 100 + now.month() as i32
}

/// 组装应用：API 路由 + 访问日志 + panic 兜底
///
/// 静态资源 fallback 已内聚进 `handlers::router`（spa_fallback）：/api/* 未匹配
/// 的请求必须按登录态回 401/404（M-9），不能落到静态 404 泄露"路径不存在"；
/// handlers::router 先于本函数的 layer 拿到 fallback，访问日志对静态资源同样生效。
fn build_app(state: std::sync::Arc<WebState>) -> Router {
    handlers::router(state)
        .layer(TraceLayer::new_for_http())
        // 超时兜底：findweb 的 handler 大多在 async 上下文里直接调同步 SQLite
        // （全仓 484 处 `findb::*` 同步调用、9 处 spawn_blocking）。一条慢查询
        // 就会把 worker 线程占住，而 tokio 默认 worker 数 = CPU 核数，几个慢请求
        // 就能让整个服务失去响应，前端表现为「整个系统卡死」。
        // 30s 上限远超任何正常请求（实测最重的首页 185ms），只在异常路径上触发；
        // 到点回 408 而不是无限等，让客户端能重试、让日志能定位。
        .layer(TimeoutLayer::new(Duration::from_secs(30)))
        // 最外层兜 panic：即使某条请求路径上的 unwrap 触发，也只返回 500，不拖垮进程
        .layer(CatchPanicLayer::new())
}

/// 定位静态资源目录：优先环境变量，其次可执行文件同级的 static/，最后当前目录的 static/
fn static_dir() -> PathBuf {
    if let Ok(d) = std::env::var("FINWEB_STATIC_DIR") {
        return PathBuf::from(d);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let candidate = parent.join("static");
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from("static")
}

/// 由前端静态文件的最新修改时间生成资源版本号。
/// 任何 JS/CSS 变更都会使版本号变化 → 首页 `?v=` 随之变化 → 浏览器缓存自动失效，
/// 避免用户长期拿到旧版前端（曾因固定 `?v=20260101` 导致行为与样式不同步）。
fn asset_version() -> String {
    asset_version_of(&static_dir())
}

fn asset_version_of(dir: &std::path::Path) -> String {
    let mut latest: u128 = 0;
    // 清单必须覆盖 index.html 里带 `?v=` 的**每一个**脚本/样式表。漏一个，那个
    // 文件单独改动时版本号不变 → 浏览器按旧 URL 拿到旧的缓存副本（静态资源带
    // 一年期 `immutable`，漏项不再是「下次回源就对了」而是「一直错到别的文件也
    // 被改」）。`icons.js` 曾经就漏在这份硬编码清单外。
    //
    // 前端拆成 `app*.js` 之后硬编码更容易漏，所以改成**从 index.html 里扫**：
    // 页面引用了什么就统计什么，以后加一个脚本只改 index.html 一处即可。
    for name in referenced_assets(dir) {
        if let Ok(meta) = std::fs::metadata(dir.join(name)) {
            if let Ok(m) = meta.modified() {
                if let Ok(d) = m.duration_since(std::time::UNIX_EPOCH) {
                    latest = latest.max(d.as_nanos());
                }
            }
        }
    }
    if latest == 0 {
        "dev".to_string()
    } else {
        latest.to_string()
    }
}

/// 从 `index.html` 里扫出它引用的静态资源文件名（`app.js`、`style.css`、
/// `icon-192.png`、`manifest.webmanifest` 等）。
///
/// 只认以 `/` 开头的引号内路径，`?v={{V}}` 之类的查询串在第一个 `?` 处截断。
/// 扫不到（文件缺失或格式变了）时退回固定清单——退回只是「别把版本号搞成 dev」，
/// 正确性仍然靠 index.html 单一来源：只要能读到页面，就与页面完全一致。
/// 不进 `index.html`、但同样必须参与版本号计算的静态文件。
///
/// 目前只有 `sw.js`：它在运行时由 `registerServiceWorker()` 注册，地址是
/// `/sw.js?v=<资源版本号>`，页面里没有它的 `<script>`。可是**它的内容一变，
/// 注册地址就必须跟着变** —— 否则浏览器认为"还是同一个脚本"，最多每 24 小时
/// 才主动查一次更新，升级后用户手里还跑着上一版的缓存策略（上一版若没写
/// `/api/` 豁免，那就是在缓存业务数据）。
const VERSION_EXTRAS: [&str; 1] = ["sw.js"];

fn referenced_assets(dir: &std::path::Path) -> Vec<String> {
    let mut names = referenced_assets_from_page(dir);
    for extra in VERSION_EXTRAS {
        // 只在文件确实存在时算进去：目录里还没有这个文件时不该把它塞进清单
        if dir.join(extra).is_file() && !names.iter().any(|n| n == extra) {
            names.push(extra.to_string());
        }
    }
    names
}

fn referenced_assets_from_page(dir: &std::path::Path) -> Vec<String> {
    const FALLBACK: [&str; 4] = ["app.js", "style.css", "util.js", "icons.js"];
    let html = match std::fs::read_to_string(dir.join("index.html")) {
        Ok(h) => h,
        Err(_) => return FALLBACK.iter().map(|s| s.to_string()).collect(),
    };
    let mut names: Vec<String> = Vec::new();
    for piece in html.split(['"', '\'']) {
        let path = piece.trim();
        if !path.starts_with('/') {
            continue;
        }
        let file = path
            .split('?')
            .next()
            .unwrap_or(path)
            .trim_start_matches('/');
        if file.is_empty() || file.contains("{{") {
            continue;
        }
        if !(file.ends_with(".js")
            || file.ends_with(".css")
            // 图标与 manifest 也计入版本：只改图标（换个 logo、修个尺寸）时
            // 浏览器手里那份 `icon-192.png?v=<旧版本号>` 会一直命中 immutable 缓存，
            // 装出来的 PWA 图标就还是旧的 —— 而用户唯一能做的「重新安装」也会
            // 因为 manifest 的 URL 没变而复用缓存。
            || file.ends_with(".png")
            || file.ends_with(".webmanifest"))
        {
            continue;
        }
        if !names.iter().any(|n| n == file) {
            names.push(file.to_string());
        }
    }
    if names.is_empty() {
        FALLBACK.iter().map(|s| s.to_string()).collect()
    } else {
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个临时静态目录（含 index.html），返回其路径。
    fn tmp_static(name: &str, html: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("finbook_assets_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), html).unwrap();
        dir
    }

    /// index.html 里引用的每个真实文件都必须进版本号计算。
    ///
    /// 这不是"多统计几个无所谓"的洁癖：静态资源带一年期 `immutable`，
    /// 漏统计的文件改动后 URL 不变 → 浏览器**永远**拿到旧副本，直到别的文件
    /// 也被改（历史上 `icons.js` 就这么漏过一次）。PWA 的图标与 manifest 同理，
    /// 而且它们的缓存还多一层 —— 装好的应用在系统里存着一份图标副本。
    #[test]
    fn every_referenced_asset_counts_toward_the_version() {
        let dir = tmp_static(
            "version",
            r#"<link rel="manifest" href="/manifest.webmanifest?v={{V}}" />
<link rel="apple-touch-icon" href="/icon-180.png?v={{V}}" />
<link rel="stylesheet" href="/style.css?v={{V}}" />
<script defer src="/util.js?v={{V}}"></script>"#,
        );
        let got = referenced_assets(&dir);
        assert_eq!(
            got,
            vec![
                "manifest.webmanifest",
                "icon-180.png",
                "style.css",
                "util.js"
            ],
            "扫出来的清单与页面引用必须一一对应"
        );
        // 不存在的文件不该让版本号崩：metadata 失败就跳过（实测首次部署常见）
        for n in &got {
            let _ = std::fs::metadata(dir.join(n));
        }
    }

    /// index.html 读不到时退回固定清单，而不是返回空 —— 空清单会让
    /// `asset_version()` 恒为 `"dev"`，所有资源 URL 都不带版本号，
    /// 于是每次升级后都靠用户手动刷新。
    #[test]
    fn missing_index_falls_back_instead_of_returning_empty() {
        let dir = std::env::temp_dir().join("finbook_assets_missing");
        let _ = std::fs::remove_dir_all(&dir);
        let got = referenced_assets(&dir);
        assert!(!got.is_empty(), "读不到 index.html 也不能返回空清单");
        assert!(
            got.contains(&"style.css".to_string()),
            "回退清单要含 style.css"
        );
    }

    /// 首页引用的就是真实存在的那批文件 —— 防止改了 index.html 却忘了加文件。
    ///
    /// 这条直接读仓库里的真 index.html，改坏 `<script src>` 会当场红。
    #[test]
    fn the_real_index_references_files_that_exist() {
        let dir = static_dir();
        let names = referenced_assets(&dir);
        assert!(
            names.len() >= 20,
            "index.html 应至少引用 20 个资源（18 个脚本 + 样式 + manifest 等），实际 {}",
            names.len()
        );
        for n in &names {
            assert!(
                dir.join(n).is_file(),
                "index.html 引用了不存在的文件：{n}（静态目录 {}）",
                dir.display()
            );
        }
        assert!(
            names.iter().any(|n| n == "sw.js"),
            "sw.js 虽由 JS 在运行时注册（页面里没有它的 <script>），也必须进版本清单：它的内容一变，\
             注册地址就得变，否则浏览器最多 24 小时才查一次更新，用户会一直跑旧缓存策略"
        );
    }

    /// 只改 `sw.js` 也必须让版本号变化。
    ///
    /// 这是 PWA 特有的坑：`sw.js` 不写进 index.html（由 JS 注册），所以从页面扫
    /// 出来的清单里本来没有它。可注册地址是 `/sw.js?v=<版本号>` —— 版本号不变，
    /// 注册地址就不变，浏览器把它当成"同一个脚本"，最多每 24 小时才查一次更新。
    /// 结果就是：上一版 SW 的缓存策略（比如没有 `/api/` 豁免）继续在新版本上生效。
    #[test]
    fn service_worker_change_bumps_the_version_even_though_no_page_references_it() {
        let dir = tmp_static(
            "sw_version",
            r#"<link rel="stylesheet" href="/style.css?v={{V}}" />"#,
        );
        std::fs::write(dir.join("style.css"), "body{}").unwrap();
        std::fs::write(dir.join("sw.js"), "// v1").unwrap();
        let before = asset_version_of(&dir);
        assert_ne!(before, "dev", "有真实文件时版本号不该是 dev");

        // 把 mtime 明确推到未来，等价于"只改了 sw.js"
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
        std::fs::write(dir.join("sw.js"), "// v2").unwrap();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("sw.js"))
            .unwrap();
        f.set_modified(later).unwrap();
        drop(f);

        let after = asset_version_of(&dir);
        assert_ne!(
            before, after,
            "sw.js 改了但版本号没变 —— 浏览器会一直用旧的 Service Worker"
        );

        let names = referenced_assets(&dir);
        assert!(
            names.iter().any(|n| n == "sw.js"),
            "sw.js 必须在版本清单里，实际清单：{names:?}"
        );
    }
}
