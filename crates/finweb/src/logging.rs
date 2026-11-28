//! 日志装配：终端 + 按天轮转的文件。
//!
//! 放在 lib 里而不是 `main.rs`，是为了能被集成测试直接调到 —— 「日志真的落到
//! 文件里、且只留最近 N 天」这件事，只有真跑一次才看得出来。

use std::io::Write;
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::WorkerGuard;

/// 日志保留天数。
///
/// 35 天覆盖「一个月的月结做完、回头查上月做过什么」这种最常见的追溯需求；
/// 再多就只是占盘。按天轮转 + 只留这么多天，日志目录的体积上限是可预期的。
pub const LOG_KEEP_DAYS: usize = 35;

/// 日志文件名前缀与后缀（最终形如 `finweb.2026-11-29.log`）。
pub const LOG_PREFIX: &str = "finweb";
pub const LOG_SUFFIX: &str = "log";

/// 日志目录：优先 `FINBOOK_LOG_DIR`，默认 `./data/logs`
/// （与默认的 `./data/realm.db`、`./data/books` 同父目录，容器里即 `/data/logs`，
/// 落在同一个数据卷上 —— 重建容器不丢日志）。
pub fn log_dir_from_env() -> PathBuf {
    PathBuf::from(std::env::var("FINBOOK_LOG_DIR").unwrap_or_else(|_| "./data/logs".to_string()))
}

/// 按**本地日期**分日、只留最近 `keep` 份的写盘器。
///
/// 为什么不用 `tracing_appender::rolling`：它按 **UTC** 切日。东八区的账套
/// 早上 8 点前的日志会写进「前一天」那个文件，而「昨天下午开始不对劲」恰恰
/// 是最常见的排查起点 —— 翻错文件的成本远高于这 40 行代码。
/// （副作用：那个库的分日行为还让单元测试的结论依赖跑测机器的时区。）
pub struct LocalDailyFile {
    dir: PathBuf,
    keep: usize,
    /// 当前打开的文件对应的本地日期（`YYYY-MM-DD`）。
    date: String,
    file: Option<std::fs::File>,
}

impl LocalDailyFile {
    pub fn new(dir: impl Into<PathBuf>, keep: usize) -> Self {
        Self {
            dir: dir.into(),
            keep: keep.max(1),
            date: String::new(),
            file: None,
        }
    }

    /// 打开/切换到「今天」的文件；跨天时顺手清掉超期的旧文件。
    fn ensure_open(&mut self) -> std::io::Result<()> {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        if self.file.is_some() && self.date == today {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{LOG_PREFIX}.{today}.{LOG_SUFFIX}"));
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        self.file = Some(f);
        self.date = today;
        // 清旧的失败不影响写日志：多留几份只是占盘，丢日志才是问题
        let _ = prune(&self.dir, self.keep);
        Ok(())
    }
}

impl Write for LocalDailyFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.ensure_open()?;
        match self.file.as_mut() {
            Some(f) => f.write(buf),
            None => Ok(buf.len()),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

/// 只保留最近 `keep` 份日志。
///
/// 只认「以 [`LOG_PREFIX`] 开头、以 [`LOG_SUFFIX`] 结尾」的**普通文件**
/// —— 同一个目录里别人放的文件一律不动。文件名里带 `YYYY-MM-DD`，
/// 所以按名字排序就等于按时间排序，不需要读 mtime。
pub fn prune(dir: &Path, keep: usize) -> std::io::Result<()> {
    let keep = keep.max(1);
    let mut mine: Vec<PathBuf> = Vec::new();
    for e in std::fs::read_dir(dir)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.starts_with(LOG_PREFIX) && name.ends_with(LOG_SUFFIX)) {
            continue;
        }
        // `read_dir` 会给出目录、符号链接；只处理普通文件
        match e.file_type() {
            Ok(t) if t.is_file() => mine.push(e.path()),
            _ => continue,
        }
    }
    mine.sort();
    let excess = mine.len().saturating_sub(keep);
    for p in mine.into_iter().take(excess) {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

/// 装配全局 subscriber：终端一份、文件一份。
///
/// 返回的 guard **必须由调用方（`main`）持有到进程结束**：它是后台写盘线程的
/// 句柄，提前 drop 会让最后一批日志丢失 —— 而进程正常退出时那几条恰好最有用。
///
/// 目录建不出来时**只告警、不退出**：日志不可用不是拒绝服务的理由，
/// 服务照常起来、照常写终端。
pub fn init() -> WorkerGuard {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::EnvFilter;

    let dir = log_dir_from_env();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!(
            "日志目录无法创建（{}）：{e}；本次只输出到终端",
            dir.display()
        );
    }
    let (writer, guard) = tracing_appender::non_blocking(LocalDailyFile::new(&dir, LOG_KEEP_DAYS));

    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        // 终端层：保持原有行为（容器里 docker logs 能看到，systemd 也照旧收）
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_subscriber::fmt::layer().with_writer(writer))
        .init();
    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn today() -> String {
        chrono::Local::now().format("%Y-%m-%d").to_string()
    }

    /// 目录不存在时也要能建（首启最常见的情形）。
    #[test]
    fn writes_create_the_directory_and_use_local_date() {
        let dir = tmp("finbook_logging_write");
        let nested = dir.join("a").join("b");
        assert!(!nested.is_dir(), "起点必须是「目录不存在」");
        let mut w = LocalDailyFile::new(&nested, LOG_KEEP_DAYS);
        w.write_all("日志落盘探针\n".as_bytes()).unwrap();
        w.flush().unwrap();
        assert!(nested.is_dir(), "写日志应把目录建出来");

        let path = nested.join(format!("{LOG_PREFIX}.{}.{LOG_SUFFIX}", today()));
        assert!(
            path.is_file(),
            "日志文件名应带**本地**日期（不是 UTC）：期望 {}，目录里实际是 {:?}",
            path.display(),
            std::fs::read_dir(&nested)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect::<Vec<_>>()
        );
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("日志落盘探针"), "内容应落到文件里：{body:?}");
    }

    /// 同一天多次打开应是**追加**，不是覆盖 —— 每写一行丢一次日志就白干了。
    #[test]
    fn reopening_on_the_same_day_appends_instead_of_truncating() {
        let dir = tmp("finbook_logging_append");
        for msg in ["第一条\n", "第二条\n"] {
            let mut w = LocalDailyFile::new(&dir, LOG_KEEP_DAYS);
            w.write_all(msg.as_bytes()).unwrap();
            w.flush().unwrap();
        }
        let body =
            std::fs::read_to_string(dir.join(format!("{LOG_PREFIX}.{}.{LOG_SUFFIX}", today())))
                .unwrap();
        assert!(
            body.contains("第一条") && body.contains("第二条"),
            "{body:?}"
        );
    }

    /// 超期文件要清掉，且只清自己的（别的程序放在同目录的文件不能删）。
    #[test]
    fn prune_keeps_only_the_newest_and_never_touches_others() {
        let dir = tmp("finbook_logging_keep");
        std::fs::create_dir_all(&dir).unwrap();
        for d in 1..=5 {
            std::fs::write(
                dir.join(format!("{LOG_PREFIX}.2026-01-0{d}.{LOG_SUFFIX}")),
                "old\n",
            )
            .unwrap();
        }
        std::fs::write(dir.join("someone-else.txt"), "别删我\n").unwrap();
        // 名字**以 .log 结尾但不以 finweb 开头**：只按后缀认的实现在这里会误删它。
        // 光有 someone-else.txt 是测不出来的 —— 它连后缀都不对，两种实现都会跳过。
        std::fs::write(dir.join("other-app.log"), "别人的日志\n").unwrap();
        // 目录也算「同名」——不能被当成文件删掉
        std::fs::create_dir_all(dir.join(format!("{LOG_PREFIX}.2026-01-06.{LOG_SUFFIX}"))).unwrap();

        prune(&dir, 2).unwrap();
        let mut names: Vec<String> = Vec::new();
        let mut mine_files = 0usize;
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(LOG_PREFIX)
                && name.ends_with(LOG_SUFFIX)
                && e.file_type().unwrap().is_file()
            {
                mine_files += 1;
            }
            names.push(name);
        }
        assert!(names.iter().any(|n| n == "someone-else.txt"), "{names:?}");
        assert!(
            names.iter().any(|n| n == "other-app.log"),
            "同目录里别的程序的 .log 文件也不能删（只按后缀认就会误删）：{names:?}"
        );
        assert!(
            names.iter().any(|n| n.contains("2026-01-06")),
            "目录不是日志文件，不该被删：{names:?}"
        );
        assert_eq!(
            mine_files, 2,
            "只应留下最新 2 份日志文件（目录不计入）：{names:?}"
        );
        assert!(
            names.iter().any(|n| n.contains("2026-01-05")),
            "留下的应当是最新的那两份：{names:?}"
        );
    }

    /// 日期一变就要换文件，不能继续往昨天的文件里写。
    ///
    /// 模拟要**忠实**：真出问题的时候，进程是「昨晚开着昨天的文件句柄，
    /// 跨过零点继续写」——所以这里必须有那个旧句柄，并且指向的是另一个文件。
    /// 只改 `w.date` 而让句柄仍指向今天的文件，两种实现写下去是同一个文件，
    /// 断言看不出差别（变异 207 第一次就是这么被放过的）。
    #[test]
    fn rotation_switches_file_when_the_local_date_changes() {
        let dir = tmp("finbook_logging_rotate");
        std::fs::create_dir_all(&dir).unwrap();

        // 昨天那份：建好、并让 writer 持有它的句柄
        let yesterday = dir.join(format!("{LOG_PREFIX}.1970-01-01.{LOG_SUFFIX}"));
        std::fs::write(&yesterday, "yesterday\n").unwrap();
        let old_handle = std::fs::OpenOptions::new()
            .append(true)
            .open(&yesterday)
            .unwrap();

        let mut w = LocalDailyFile::new(&dir, LOG_KEEP_DAYS);
        w.date = "1970-01-01".to_string();
        w.file = Some(old_handle);

        w.write_all("after-rotation\n".as_bytes()).unwrap();
        w.flush().unwrap();

        let today_path = dir.join(format!("{LOG_PREFIX}.{}.{LOG_SUFFIX}", today()));
        let today_body = std::fs::read_to_string(&today_path).unwrap();
        assert!(
            today_body.contains("after-rotation"),
            "跨天后应写进今天的文件：{today_body:?}"
        );

        // 反向断言才是真正在守这条规则：昨天的文件里**不能**再多出这一行。
        // 少了它，「一直往旧句柄写」的实现也能让上面那条断言通过。
        let yesterday_body = std::fs::read_to_string(&yesterday).unwrap();
        assert!(
            !yesterday_body.contains("after-rotation"),
            "不能继续往昨天的文件里写：{yesterday_body:?}"
        );
    }
}
