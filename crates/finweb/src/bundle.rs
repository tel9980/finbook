//! 把首页那 18 个 `<script defer>` 折叠成 1 个。
//!
//! 为什么是「服务端折叠」而不是「构建时打包」：`crates/finweb/static/index.html`
//! 是前端脚本清单的**唯一来源** —— `tools/lib-app-src.js` 从它扫出 18 个文件，
//! 渲染检查、语法检查、导航检查、变异检查四个门禁都依赖这份清单。一旦改成
//! 「源文件写 bundle.js、真实现只在构建产物里」，那四个门禁会安静地少检查
//! 17 个文件、检查照样打印通过（这正是当初拆分 app.js 时踩过的坑）。
//!
//! 所以：**index.html 原样保留 18 个标签**，由这里在返回首页时把它们换成 1 个
//! `/app-bundle.js?v=<版本号>`，该地址按同样的顺序把 18 个文件拼成一份返回。
//! 源码目录、门禁工具、Service Worker 预缓存清单都不用动。
//!
//! 三条边界：
//!  1. 折叠是**全有或全无**：找不到完整的 18 个标签（顺序也要对）、或者其中
//!     任何一个文件读不出来，就原样返回 18 个标签。首页打不开比首屏多 17 个
//!     往返严重得多。
//!  2. 只拼 `index.html` 明确引用过、且位于静态目录下的**文件名**。带 `/` 或
//!     `..` 的一律拒绝 —— 拼接端点等于「把静态目录里任意文件读出来发给浏览器」，
//!     路径拼接在这里必须按不可信输入处理。
//!  3. 拼接顺序 = index.html 里的 `<script>` 顺序。这 18 份都是经典脚本、
//!     共享全局作用域、顶层只有事件注册且 `const VIEWS` 在最后一份里，所以
//!     顺序变了就是「用了还没声明的函数」。

use std::path::Path;

/// 折叠后首页引用的唯一脚本地址（不带版本号，版本号由 `serve_index` 补）。
pub const BUNDLE_NAME: &str = "app-bundle.js";

/// 从 `index.html` 里按出现顺序取出的脚本文件名（已去掉前导 `/` 与 `?v=` 查询串）。
///
/// 只认 `<script ... src="/xxx.js">` 这一种写法：动态注入（`document.createElement`）、
/// `type="module"` + `import` 都不在支持范围内，硬要在解析上兜它们只会让
/// 「解析失败时静默少拼一个文件」这种事故更难发现。
pub fn scripts_in_order(html: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in html.lines() {
        let t = line.trim();
        if !t.starts_with("<script") {
            continue;
        }
        let Some(name) = src_of(t) else { continue };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// 从单个 `<script ...>` 标签里取出脚本文件名；取不到返回 `None`。
fn src_of(tag: &str) -> Option<String> {
    let at = tag.find("src=\"")? + "src=\"".len();
    let rest = &tag[at..];
    let end = rest.find('"')?;
    let path = &rest[..end];
    // 只接受同源的绝对路径：`/util.js?v={{V}}`。相对路径、跨源 URL
    // （CDN）与内联脚本都不在这个端点的职责范围里。
    let path = path.strip_prefix('/')?;
    let file = path.split('?').next().unwrap_or(path);
    // 拼接端点会把内容原样发给浏览器，所以名字必须是"静态目录下的单个文件名"。
    if file.is_empty() || file.contains('/') || file.contains('\\') || file.contains("..") {
        return None;
    }
    if !file.ends_with(".js") || file.contains("{{") {
        return None;
    }
    Some(file.to_string())
}

/// 按给定顺序把文件拼成一份脚本。
///
/// 每个文件前加一行 `// ===== <文件名> =====` 分隔：出问题时堆栈里的行号能
/// 对回源文件（拼接后行号已经整体偏移，没有分隔行就只能靠猜）。分隔注释本身
/// 是 `//` 注释，不会改变脚本行为。
///
/// 任何一个文件读不出来就整体返回 `None`：半份 bundle 会让浏览器跑一半逻辑，
/// 症状是「页面能打开、点哪儿都没反应」，比首页退回 18 个标签难查得多。
pub fn read_bundle(dir: &Path, scripts: &[String]) -> Option<String> {
    if scripts.len() < 2 {
        return None;
    }
    let mut out = String::new();
    for name in scripts {
        let src = std::fs::read_to_string(dir.join(name)).ok()?;
        out.push_str("// ===== ");
        out.push_str(name);
        out.push_str(" =====\n");
        out.push_str(&src);
        // 源文件都以换行结尾，但万一有人删了，补一个 —— 否则下一段的
        // 首行注释会把上一段的最后一行注释掉，那是查不出来的语法行为。
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Some(out)
}

/// 清单里的文件是否**都**在位。
///
/// 折叠前先用它探一次：源文件齐全才换成 bundle，少一个就原样保留 18 个标签。
/// 用 `metadata` 而不是把内容读出来 —— 首页每打开一次就多读 1MB 只为探在不在，
/// 不值得；真正拼接发生在浏览器请求 `/app-bundle.js` 时。
pub fn bundle_ready(dir: &Path, scripts: &[String]) -> bool {
    scripts.len() >= 2 && scripts.iter().all(|n| dir.join(n).is_file())
}

/// 把首页里那段连续的脚本标签换成 1 个 bundle 标签。
///
/// 返回 `None` 表示「页面上的脚本标签不是连续一整段，或者与清单对不上」——
/// 调用方据此原样保留 18 个标签。**不做局部替换**：只换掉其中几个会得到
/// 「一半文件在 bundle 里、一半还在逐个加载」的页面，两套加载路径都跑一遍，
/// 事件注册重复执行、`const VIEWS` 之类还会撞重复声明。
///
/// 「连续」这条不是洁癖：中间夹一行别的脚本或注释，说明页面已经不是
/// 「一份清单、一次加载」的形状了，这时折叠只会把加载顺序改成猜的。
pub fn collapse_scripts(html: &str, scripts: &[String]) -> Option<String> {
    if scripts.len() < 2 {
        return None;
    }
    let lines: Vec<&str> = html.lines().collect();
    let idx: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim().starts_with("<script"))
        .map(|(i, _)| i)
        .collect();
    let start = *idx.first()?;
    let stop = *idx.last()?;
    if stop - start + 1 != idx.len() {
        return None;
    }
    let got: Vec<String> = idx
        .iter()
        .filter_map(|i| src_of(lines[*i].trim()))
        .collect();
    if got != scripts {
        return None;
    }
    let last = stop;
    let indent = lines[start]
        .len()
        .saturating_sub(lines[start].trim_start().len());
    let pad = " ".repeat(indent);
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        if idx == start {
            out.push_str(&pad);
            out.push_str(&format!(
                r#"<script defer src="/{BUNDLE_NAME}?v={{{{V}}}}"></script>"#
            ));
            out.push('\n');
        }
        if idx >= start && idx <= last {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(tags: &[&str]) -> String {
        let mut s = String::from("<html><body>\n");
        for t in tags {
            s.push_str("  ");
            s.push_str(t);
            s.push('\n');
        }
        s.push_str("</body></html>\n");
        s
    }

    #[test]
    fn scripts_keep_page_order_and_drop_the_query_string() {
        let html = page(&[
            r#"<script defer src="/util.js?v={{V}}"></script>"#,
            r#"<script defer src="/app.js?v={{V}}"></script>"#,
            r#"<script defer src="/app-hr.js?v={{V}}"></script>"#,
        ]);
        assert_eq!(
            scripts_in_order(&html),
            vec!["util.js", "app.js", "app-hr.js"],
            "顺序必须是页面里的顺序：这 18 份共享全局作用域，顺序变了就是先用了还没声明的函数"
        );
    }

    #[test]
    fn scripts_reject_anything_that_could_escape_the_static_dir() {
        let html = page(&[
            r#"<script defer src="/../../etc/passwd.js"></script>"#,
            r#"<script defer src="https://cdn.example.com/x.js"></script>"#,
            r#"<script defer src="/sub/app.js"></script>"#,
            r#"<script defer src="/ok.js"></script>"#,
        ]);
        assert_eq!(
            scripts_in_order(&html),
            vec!["ok.js"],
            "拼接端点等于把静态目录里任意文件发给浏览器，带 .. 或 / 的名字必须拒绝"
        );
    }

    #[test]
    fn bundle_is_joined_in_order_with_source_markers() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.js"), "let first = 1;\n").unwrap();
        std::fs::write(d.path().join("b.js"), "let second = 2;\n").unwrap();
        let got = read_bundle(d.path(), &["a.js".to_string(), "b.js".to_string()]).unwrap();
        let ia = got.find("let first = 1;").expect("第一份必须拼进来");
        let ib = got.find("let second = 2;").expect("第二份必须拼进来");
        assert!(ia < ib, "拼接顺序必须与页面顺序一致");
        assert!(
            got.contains("// ===== a.js =====") && got.contains("// ===== b.js ====="),
            "每份前面要有分隔注释，否则拼接后的行号对不回源文件"
        );
    }

    #[test]
    fn bundle_refuses_when_one_file_is_missing() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.js"), "let first = 1;\n").unwrap();
        assert!(
            read_bundle(d.path(), &["a.js".to_string(), "gone.js".to_string()]).is_none(),
            "半份 bundle 会让浏览器跑一半逻辑（页面能开、点哪儿都没反应），宁可退回逐个加载"
        );
    }

    #[test]
    fn collapse_swaps_the_whole_run_for_one_tag() {
        let html = page(&[
            r#"<script defer src="/util.js?v={{V}}"></script>"#,
            r#"<script defer src="/app.js?v={{V}}"></script>"#,
        ]);
        let scripts = scripts_in_order(&html);
        let got = collapse_scripts(&html, &scripts).unwrap();
        assert_eq!(
            got.matches("<script").count(),
            1,
            "应当只剩一个标签，实际：{got}"
        );
        assert!(
            got.contains(r#"/app-bundle.js?v={{V}}"#),
            "折叠后的标签要指向 bundle，且保留 {{{{V}}}} 占位符：{got}"
        );
        assert!(
            got.contains("  <script") && !got.contains("\n<script"),
            "缩进要沿用原来那行，否则 git diff 会把整段算成改动"
        );
    }

    #[test]
    fn collapse_bails_out_when_the_run_is_incomplete() {
        let html = page(&[
            r#"<script defer src="/util.js?v={{V}}"></script>"#,
            r#"<script defer src="/app.js?v={{V}}"></script>"#,
        ]);
        let scripts = scripts_in_order(&html);
        // 页面里少了一个（比如有人删掉一行），清单却还是两份 → 不许折叠。
        let html2 = page(&[r#"<script defer src="/util.js?v={{V}}"></script>"#]);
        assert!(
            collapse_scripts(&html2, &scripts).is_none(),
            "清单对不上页面时必须原样保留：只换掉一部分会得到两套加载路径"
        );
        // 顺序反了同样不许折叠。
        let html3 = page(&[
            r#"<script defer src="/app.js?v={{V}}"></script>"#,
            r#"<script defer src="/util.js?v={{V}}"></script>"#,
        ]);
        assert!(
            collapse_scripts(&html3, &scripts).is_none(),
            "顺序与页面不符时不许折叠"
        );
    }

    #[test]
    fn collapse_refuses_when_something_sits_between_the_scripts() {
        // 脚本之间夹了一行别的东西：说明页面已不是「一份清单、一次加载」，
        // 这时候折叠等于把加载顺序改成猜的。
        let html = "<html><body>\n  <script defer src=\"/util.js?v={{V}}\"></script>\n  <!-- 注释 -->\n  <script defer src=\"/app.js?v={{V}}\"></script>\n</body></html>\n";
        let scripts = scripts_in_order(html);
        assert!(
            collapse_scripts(html, &scripts).is_none(),
            "脚本之间夹了别的东西时不许折叠"
        );
    }

    /// 用仓库里真实的 index.html 跑一遍：这条最重要 —— 上面几条都是我自己
    /// 造的小页面，真页面里只要有一行格式不同（缩进、注释位置）就会静默退回
    /// 18 个标签，而退回是"能用但没省下往返"，不会报任何错。
    #[test]
    fn real_index_html_can_be_folded() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
        let html = std::fs::read_to_string(dir.join("index.html")).expect("读不到 index.html");
        let scripts = scripts_in_order(&html);
        assert_eq!(scripts.len(), 18, "真实首页应有 18 个脚本：{scripts:?}");
        assert!(
            bundle_ready(&dir, &scripts),
            "18 个文件应全部在位：{scripts:?}"
        );
        let folded = collapse_scripts(&html, &scripts);
        assert!(
            folded.is_some(),
            "真实 index.html 折叠失败 —— 它会静默退回 18 个标签，浏览器省不下往返"
        );
        let folded = folded.unwrap();
        assert_eq!(folded.matches("<script").count(), 1);
    }
}
