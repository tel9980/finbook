//! 电子发票离线识别
//!
//! 把一张「文件」变成一条可入账的发票草稿。全程本地解析，不发任何网络请求。
//!
//! 通道按文件形态选择：
//! - `.xml`  结构化 XML（税务 UKey / 全电发票导出）
//! - `.json` 结构化 JSON（第三方工具导出）
//! - `.pdf`  先抽文本层，再复用纯文本正则；没有文本层（扫描件）直接拒
//! - 其它   按纯文本走正则
//! - 图片（png/jpg/bmp/gif）走 [`parse_image`]：二维码优先，OCR 不可用则降级
//!
//! 设计取舍：
//! - **金额不做四舍五入自愈**。解析到的价税合计与「不含税+税额」不一致时只标记
//!   复核，不改数；发票上的数字是法律凭证，宁可疑也不许悄悄抹平差额。
//! - **抽不出发票号码一律拒收**。号码是唯一的业务主键；没号码的草稿进台账后
//!   既不能查重也没法对账，等于制造垃圾数据（参照实现同为硬失败）。
//! - 置信度与复核标记只在**图片通道**产出。结构化通道是确定性解析，不需要
//!   「猜得准不准」这一维度。

use std::io::Cursor;

use fincore::{FinError, Money};
use regex::Regex;

use crate::invoices::{Invoice, InvoiceParse};

/// 图片通道判定「需要人工复核」的置信度阈值。
///
/// 0.75 来自参照实现的实测口径：纯二维码（无品名/交易对手）约 0.6~0.7，
/// 二维码 + 完整 OCR 约 0.9+。低于 0.75 一律要求人工看一眼。
pub const OCR_CONFIDENCE_THRESHOLD: f64 = 0.75;

/// 原文留痕上限。发票版面文本通常几百字，超过这个量基本是整页 PDF 或
/// 误传的文件，截断够用，也避免把整本 PDF 塞进 TEXT 列。
const RAW_TEXT_LIMIT: usize = 5000;

/// 解析出的发票草稿（还没落库）。
#[derive(Clone, Debug)]
pub struct ParsedInvoice {
    pub invoice: Invoice,
    /// 命中的通道：xml / json / pdf / text / image
    pub channel: String,
    /// 实际生效的引擎：xml / json / pdf / qr / qr+ocr / none
    pub engine: String,
    /// 0~1 的置信度（十进制字符串）。结构化通道按核心字段命中率算，
    /// 缺字段会掉分；OCR/二维码通道按命中率与引擎置信度加权。
    pub confidence: String,
    pub needs_review: bool,
    /// 解析过程中值得让用户看见的提示（如「PDF 无文本层」已被拒，不会走到这里）
    pub warnings: Vec<String>,
}

/// 发票类型代码 → 名称（税局口径，与二维码载荷前两位一致）。
const INVOICE_TYPE_CODES: &[(&str, &str)] = &[
    ("01", "增值税专用发票"),
    ("02", "货物运输业增值税专用发票"),
    ("03", "机动车销售统一发票"),
    ("04", "增值税普通发票"),
    ("10", "增值税普通发票(电子)"),
    ("11", "增值税普通发票(卷式)"),
    ("14", "增值税电子普通发票"),
    ("20", "增值税电子专用发票"),
];

fn type_name(code: &str) -> Option<&'static str> {
    INVOICE_TYPE_CODES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, n)| *n)
}

/// 归一化日期到 `YYYY-MM-DD`；认不出返回空串（不猜）。
fn normalize_date(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    // 纯 8 位数字
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 8 {
        return format!("{}-{}-{}", &digits[0..4], &digits[4..6], &digits[6..8]);
    }
    // 2026-3-5 / 2026/3/5 / 2026.3.5
    let parts: Vec<&str> = s.split(['-', '/', '.']).map(|p| p.trim()).collect();
    if parts.len() == 3 {
        if let (Ok(y), Ok(m), Ok(d)) = (
            parts[0].parse::<i32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
        ) {
            if (1900..=2200).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                return format!("{y:04}-{m:02}-{d:02}");
            }
        }
    }
    String::new()
}

/// 抽取一个金额字符串 → Money。认不出返回 None（不猜 0）。
fn pick_money(raw: Option<&str>) -> Option<Money> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    Money::parse(s).ok()
}

/// 字段键的归一化：去掉空白/下划线/连字符/冒号，转小写。
///
/// 目的是让 `InvoiceNumber`、`invoice_number`、`发票 号码`、`发票号码：`
/// 落到同一个可比较的形态。中文原样保留小写（中文没有大小写）。
fn norm_key(k: &str) -> String {
    k.chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '_' && *c != '-')
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 从扁平键值表中按候选键名取第一个非空值。
///
/// 两轮匹配：
/// 1. 归一化后**完全相等**（`InvoiceNumber` == `invoice_number` == `发票号码`）。
/// 2. 归一化后**以分隔符边界结尾**（`root.InvoiceNumber` 命中 `InvoiceNumber`，
///    但 `totalamount` **不会**误命中 `amount` —— 后缀必须在 `.` / `[` 之后开始）。
///    这条边界判断是必须的：否则「不含税金额」会被「价税合计」的 `total_amount`
///    后缀匹配吃掉，金额直接错位。
fn pick<'a>(flat: &'a [(String, String)], candidates: &[&str]) -> Option<&'a str> {
    for cand in candidates {
        let key = norm_key(cand);
        for (k, v) in flat {
            if norm_key(k) == key && !v.trim().is_empty() {
                return Some(v.trim());
            }
        }
    }
    // 次轮：按原始键的段边界做后缀匹配
    for cand in candidates {
        let key = norm_key(cand);
        for (k, v) in flat {
            if v.trim().is_empty() {
                continue;
            }
            // 取最后一个分隔段（`.` 或 `[n]` 之后的部分）
            let last_seg = k.rsplit(['.', ']']).next().unwrap_or(k);
            if norm_key(last_seg) == key {
                return Some(v.trim());
            }
        }
    }
    None
}

/// XML 候选键（各省导出命名不一，英文键做常见变体，中文键兜底）。
const K_NO: &[&str] = &[
    "InvoiceNumber",
    "invoiceNumber",
    "invoice_no",
    "发票号码",
    "发票号",
    "number",
];
const K_CODE: &[&str] = &["InvoiceCode", "invoiceCode", "invoice_code", "发票代码"];
const K_DATE: &[&str] = &[
    "InvoiceDate",
    "invoiceDate",
    "invoice_date",
    "开票日期",
    "date",
];
const K_SELLER: &[&str] = &[
    "SellerName",
    "sellerName",
    "seller_name",
    "销售方名称",
    "销方名称",
    "seller",
];
const K_BUYER: &[&str] = &[
    "BuyerName",
    "buyerName",
    "buyer_name",
    "购买方名称",
    "购方名称",
    "buyer",
];
const K_SELLER_TAX: &[&str] = &[
    "SellerTaxNo",
    "sellerTaxNo",
    "seller_tax_no",
    "销售方纳税人识别号",
    "销方识别号",
    "销售方税号",
];
const K_BUYER_TAX: &[&str] = &[
    "BuyerTaxNo",
    "buyerTaxNo",
    "buyer_tax_no",
    "购买方纳税人识别号",
    "购方识别号",
    "购买方税号",
];
const K_ITEM: &[&str] = &[
    "ItemName",
    "itemName",
    "item_name",
    "货物名称",
    "项目名称",
    "品名",
    "goods",
];
const K_AMOUNT: &[&str] = &[
    "AmountWithoutTax",
    "amountWithoutTax",
    "amount",
    "不含税金额",
    "金额",
];
const K_TAX: &[&str] = &["TaxAmount", "taxAmount", "tax_amount", "税额", "tax"];
const K_TOTAL: &[&str] = &[
    "TotalAmount",
    "totalAmount",
    "total_amount",
    "价税合计",
    "含税金额",
    "total",
];
const K_TYPE: &[&str] = &["InvoiceType", "invoiceType", "invoice_type", "发票类型"];

/// 判断是进项还是销项。
///
/// 依据本企业名称是否出现在销售方：销售方=本企业 → 这是开出去的销项票。
/// 本企业名称为空或两边都不匹配时按进项处理（采购取得发票更常见），
/// 并在 warnings 里留下提示让用户确认。
fn decide_kind(flat: &[(String, String)], company: &str, warns: &mut Vec<String>) -> String {
    let seller = pick(flat, K_SELLER).unwrap_or("");
    let buyer = pick(flat, K_BUYER).unwrap_or("");
    let company = company.trim();
    if !company.is_empty() {
        let s_hit = seller.contains(company);
        let b_hit = buyer.contains(company);
        if s_hit && b_hit {
            warns.push(format!(
                "购销双方都是本企业「{company}」，像是内部/关联方票据，请确认是否需要入账"
            ));
            return "out".to_string();
        }
        if s_hit {
            return "out".to_string();
        }
        if b_hit {
            return "in".to_string();
        }
        warns.push(format!(
            "购销双方都不含本企业名称「{company}」，暂按进项票登记，请确认方向"
        ));
    }
    "in".to_string()
}

/// 从扁平键值表装配发票草稿。抽不出发票号或金额 → Err。
fn build_from_flat(
    flat: &[(String, String)],
    company: &str,
    channel: &str,
    engine: &str,
    raw_text: &str,
) -> Result<ParsedInvoice, FinError> {
    let mut warns: Vec<String> = Vec::new();

    let number = pick(flat, K_NO).unwrap_or("").to_string();
    if number.is_empty() {
        return Err(FinError::msg(
            "未能识别出发票号码（发票号是入账的必需字段），请改用手工录入",
        ));
    }

    let total = pick_money(pick(flat, K_TOTAL));
    let tax = pick_money(pick(flat, K_TAX));
    let amount = pick_money(pick(flat, K_AMOUNT));

    // 三者互相推导，规则与参照实现一致：缺哪一个就用另外两个补。
    let (amount, tax, amount_tax) = match (amount, tax, total) {
        (Some(a), Some(t), Some(tt)) => (a, t, tt),
        (Some(a), Some(t), None) => (a, t, a + t),
        (Some(a), None, Some(tt)) => {
            let t = tt - a;
            (a, t, tt)
        }
        (None, Some(t), Some(tt)) => (tt - t, t, tt),
        (Some(a), None, None) => (a, Money::ZERO, a),
        (None, Some(t), None) => (Money::ZERO, t, t),
        (None, None, Some(tt)) => {
            warns.push("只识别到价税合计，缺税额与不含税金额，请人工补齐后认证".to_string());
            (Money::ZERO, Money::ZERO, tt)
        }
        (None, None, None) => {
            return Err(FinError::msg(
                "未能识别出任何金额字段（价税合计/税额/不含税金额），请改用手工录入",
            ))
        }
    };

    // 价税合计应等于 不含税+税额；不一致只提醒，不改数。
    if !amount.is_zero() && !tax.is_zero() && amount_tax != amount + tax {
        warns.push(format!(
            "价税合计 {} 与「不含税 {} + 税额 {}」不一致，请核对票面",
            amount_tax.fmt_plain(),
            amount.fmt_plain(),
            tax.fmt_plain()
        ));
    }
    // 红冲（贷项）发票金额为负，会计上完全合法。但 finbook 的发票入账、
    // 认证抵扣、报表汇总都按正数建模，硬塞进去会把销项/进项合计算错。
    // 所以**明确拒绝并说明原因**，而不是让它静默变成正数（那才是真正的灾难）。
    if amount_tax.is_negative() || amount.is_negative() || tax.is_negative() {
        return Err(FinError::msg(format!(
            "这是红冲（负数）发票：金额 {} / 税额 {} / 价税合计 {}。本系统暂不支持红冲票直接入账，请手工开一张红字凭证冲销",
            amount.fmt_plain(),
            tax.fmt_plain(),
            amount_tax.fmt_plain()
        )));
    }

    let kind = decide_kind(flat, company, &mut warns);
    let date = normalize_date(pick(flat, K_DATE).unwrap_or(""));
    if date.is_empty() {
        warns.push("开票日期未能识别，已留空，请补齐".to_string());
    }
    let invoice_type = pick(flat, K_TYPE).unwrap_or("电子普通发票").to_string();
    let seller = pick(flat, K_SELLER).unwrap_or("").to_string();
    let buyer = pick(flat, K_BUYER).unwrap_or("").to_string();
    if seller.is_empty() {
        warns.push("未识别到销售方名称，请补齐（影响往来核对）".to_string());
    }
    let item_summary = pick(flat, K_ITEM).unwrap_or("").to_string();

    // 结构化通道也**不该无脑报「无需复核」**。原实现把 confidence 硬写成 "1"、
    // needs_review 恒 false —— 于是「销售方没认出来」「品名没认出来」这类明明缺
    // 关键字段的票，界面上照样显示「置信度 100%，无需复核」，人就直接点了保存。
    // 这里按命中率算：5 个核心字段（号码/日期/价税合计/销售方/品名）命中几个算几分。
    // 号码缺了上面已经 return Err，所以实际只在 4 个字段上浮动。
    let core_hits = [
        !date.is_empty(),
        !amount_tax.is_zero(),
        !seller.is_empty(),
        !item_summary.is_empty(),
    ]
    .iter()
    .filter(|h| **h)
    .count();
    // 4 个核心字段全中就 1.0；缺一个 0.75，缺两个 0.5。
    let confidence = core_hits as f64 / 4.0;
    // 缺交易对手或品名 → 往来核对与存货归集都做不了，必须人工看一眼。
    let needs_review = seller.is_empty() || item_summary.is_empty() || confidence < 0.75;
    let conf_str = format!("{confidence:.2}");

    let inv = Invoice {
        id: 0,
        kind,
        code: pick(flat, K_CODE).unwrap_or("").to_string(),
        number,
        date,
        buyer,
        seller,
        amount_tax,
        amount,
        tax,
        tax_rate: pick(flat, K_RATE)
            .map(|s| s.trim().trim_end_matches('%').to_string())
            .unwrap_or_default(),
        status: "pending".to_string(),
        memo: format!("识别导入（{invoice_type}）"),
        attach_id: 0,
        created_by: String::new(),
        created_at: String::new(),
        updated_at: String::new(),
        parse: InvoiceParse {
            channel: channel.to_string(),
            raw_text: truncate_chars(raw_text, RAW_TEXT_LIMIT),
            engine: engine.to_string(),
            confidence: conf_str.clone(),
            needs_review,
            buyer_tax_no: pick(flat, K_BUYER_TAX).unwrap_or("").to_string(),
            seller_tax_no: pick(flat, K_SELLER_TAX).unwrap_or("").to_string(),
            item_summary,
        },
    };

    Ok(ParsedInvoice {
        invoice: inv,
        channel: channel.to_string(),
        engine: engine.to_string(),
        confidence: conf_str,
        needs_review,
        warnings: warns,
    })
}

const K_RATE: &[&str] = &["TaxRate", "taxRate", "tax_rate", "税率"];

fn truncate_chars(s: &str, limit: usize) -> String {
    if s.chars().count() <= limit {
        return s.to_string();
    }
    s.chars().take(limit).collect()
}

/// 从纯文本里用正则抓字段（也用于 PDF 文本层的二次抽取）。
fn flat_from_text(text: &str) -> Vec<(String, String)> {
    // (归一化键, 正则)。正则都用捕获组 1 取「值」。
    let specs: &[(&str, &str)] = &[
        (
            "发票号码",
            r"(?:发票号码|发票号|Invoice\s*Number|InvoiceNo)[:：\s]*([0-9]{8,20})",
        ),
        (
            "发票代码",
            r"(?:发票代码|Invoice\s*Code)[:：\s]*([0-9]{10,12})",
        ),
        (
            "开票日期",
            r"(?:开票日期|开具日期|Date)[:：\s]*([0-9]{4}\s*[年/\-\.]\s*[0-9]{1,2}\s*[月/\-\.]\s*[0-9]{1,2})",
        ),
        (
            // 负号必须在捕获组里：红冲（贷项）发票的金额是负数，
            // 若正则只认 [0-9]，「-1130.00」会被抓成 1130.00 —— 一张红冲票
            // 静默变成正数票入账，比识别失败危险得多。前缀字符类也要排除 '-'，
            // 否则贪婪的 {0,8} 会把负号先吃掉，组里只剩绝对值。
            "价税合计",
            r"(?:价税合计|含税金额|合计金额|小写|Total)[^0-9¥￥\-]{0,8}[¥￥]?\s*(-?[0-9][0-9,]*\.?[0-9]{0,2})",
        ),
        (
            "税额",
            r"(?:税额|税金|Tax\s*Amount)[:：\s]*[¥￥]?\s*(-?[0-9][0-9,]*\.?[0-9]{0,2})",
        ),
        (
            "不含税金额",
            r"(?:不含税金额|金额|Amount)[:：\s]*[¥￥]?\s*(-?[0-9][0-9,]*\.?[0-9]{0,2})",
        ),
        (
            // 数电票（全电发票）常见两种写法：
            //   ① 一行到底「销售方名称：宁波样例制造有限公司」
            //   ② 先一个块标题「销售方信息」，下一行才是「名称：宁波样例制造有限公司」
            // 旧正则把 ② 的块标题当成了值，识别出「信息」两个字 —— 比识别不出更糟：
            // 它是个非空字符串，能骗过「销售方为空」的检查，于是一路带着错数据往下走。
            "销售方名称",
            r"(?:销售方信息[\s\S]{0,120}?名称|销售方名称|销方名称|销售方)[:：\s]*([\u4e00-\u9fa5A-Za-z0-9（）()·]{2,40})",
        ),
        (
            "购买方名称",
            r"(?:购买方信息[\s\S]{0,120}?名称|购买方名称|购方名称|购买方)[:：\s]*([\u4e00-\u9fa5A-Za-z0-9（）()·]{2,40})",
        ),
        (
            "货物名称",
            r"(?:货物或应税劳务、服务名称|货物名称|项目名称|品名)[:：\s]*([^\n\r]{1,60})",
        ),
        (
            // 纳税人识别号（税号）在文本版式里只在「统一社会信用代码/纳税人识别号：」
            // 后面出现，而且购销两方各有一个、写法完全一样 —— 必须靠前后文区分：
            // 从「销售方信息」往后 200 字内出现的第一个才归销售方。
            "销售方税号",
            r"销售方信息[\s\S]{0,200}?(?:统一社会信用代码/纳税人识别号|纳税人识别号|税号)[:：\s]*([0-9A-Z]{15,20})",
        ),
        (
            "购买方税号",
            r"购买方信息[\s\S]{0,200}?(?:统一社会信用代码/纳税人识别号|纳税人识别号|税号)[:：\s]*([0-9A-Z]{15,20})",
        ),
        (
            // 税率栏：老票写「税率：13%」或「税率 0.13」，数电票常在合计行尾写「13%」。
            // 库里 tax_rate 既存小数也存百分数（taxdecl.rs 两头都认），这里只去空格与 %。
            "税率",
            r"(?:税率|征收率|Tax\s*Rate)[:：\s]*([0-9]{1,2}(?:\.[0-9]{1,4})?\s*%?)",
        ),
        (
            // 数电票的合计栏是「合 计 ¥10000.00 ¥1300.00」（金额在前、税额在后），
            // 而且「合计」两个字中间常带空格。抓两个数分别当不含税额与税额。
            "合计两列",
            r"合\s*计\s*[¥￥]?\s*(-?[0-9][0-9,]*\.?[0-9]{0,2})\s+[¥￥]?\s*(-?[0-9][0-9,]*\.?[0-9]{0,2})",
        ),
    ];
    let mut out: Vec<(String, String)> = Vec::new();
    for (key, pat) in specs {
        let Ok(re) = Regex::new(pat) else { continue };
        let Some(cap) = re.captures(text) else {
            continue;
        };
        // 「合计两列」是唯一一条带两个捕获组的规则（金额、税额在同一行）。
        // 其它规则都只有一个值，取组 1。
        if *key == "合计两列" {
            let a = cap.get(1).map(|m| m.as_str().trim().to_string());
            let b = cap.get(2).map(|m| m.as_str().trim().to_string());
            if let Some(a) = a.filter(|v| !v.is_empty()) {
                out.push(("不含税金额".to_string(), a));
            }
            if let Some(b) = b.filter(|v| !v.is_empty()) {
                out.push(("税额".to_string(), b));
            }
            continue;
        }
        if let Some(m) = cap.get(1) {
            let v = m.as_str().trim().to_string();
            if !v.is_empty() {
                out.push((key.to_string(), v));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// XML
// ---------------------------------------------------------------------------

/// 解析 XML：把每个「有文本的叶子元素」摊成 (元素名, 文本)，先中序遍历再拍平。
///
/// 电子发票 XML 的层级各省不同，但**叶子元素的标签名高度一致**（都叫
/// InvoiceNumber / 发票号码 之类），所以按标签名取值比按路径稳健得多。
fn flat_from_xml(raw: &[u8]) -> Result<Vec<(String, String)>, FinError> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let text = std::str::from_utf8(raw).map_err(|_| FinError::msg("XML 不是合法的 UTF-8 编码"))?;
    let mut reader = Reader::from_str(text);
    reader.config_mut().trim_text(true);
    // 记录当前元素路径的标签栈
    let mut stack: Vec<String> = Vec::new();
    let mut out: Vec<(String, String)> = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_string();
                stack.push(name);
            }
            Ok(Event::Text(t)) => {
                let decoded = t.xml10_content().into_owned();
                let val = quick_xml::escape::unescape(&decoded)
                    .map(|c| c.into_owned())
                    .unwrap_or(decoded);
                let val = val.trim();
                if !val.is_empty() {
                    // 用「父.子」路径 + 纯标签名各存一份，取字段时两种都能命中。
                    if let Some(tag) = stack.last() {
                        out.push((tag.clone(), val.to_string()));
                        if stack.len() >= 2 {
                            let path = stack.join(".");
                            out.push((path, val.to_string()));
                        }
                    }
                }
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Ok(Event::Empty(e)) => {
                // 自闭合标签没有文本，忽略（属性里的一般不是我们要的字段）
                let _ = e;
            }
            Ok(_) => {}
            Err(e) => {
                return Err(FinError::msg(format!("XML 解析失败：{e}")));
            }
        }
    }
    if out.is_empty() {
        return Err(FinError::msg("XML 中没有可用的文本节点"));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

/// JSON → 扁平 (路径, 值) 列表。递归拍平，数组用 `[i]` 标记。
fn flatten_json(value: &serde_json::Value, prefix: &str, out: &mut Vec<(String, String)>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_json(v, &path, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                let path = format!("{prefix}[{i}]");
                flatten_json(v, &path, out);
            }
        }
        serde_json::Value::String(s) => {
            if !s.trim().is_empty() {
                out.push((prefix.to_string(), s.clone()));
            }
        }
        serde_json::Value::Number(n) => {
            out.push((prefix.to_string(), n.to_string()));
        }
        serde_json::Value::Bool(b) => {
            out.push((prefix.to_string(), b.to_string()));
        }
        _ => {}
    }
}

fn flat_from_json(raw: &[u8]) -> Result<Vec<(String, String)>, FinError> {
    let v: serde_json::Value =
        serde_json::from_slice(raw).map_err(|e| FinError::msg(format!("JSON 解析失败：{e}")))?;
    let mut out = Vec::new();
    flatten_json(&v, "", &mut out);
    if out.is_empty() {
        return Err(FinError::msg("JSON 中没有可用的字段"));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// PDF
// ---------------------------------------------------------------------------

/// 抽 PDF 文本层。抽出的文本为空或过短 → 明确报「疑似扫描件，无文本层」。
fn pdf_text_layer(raw: &[u8]) -> Result<String, FinError> {
    let text = pdf_extract::extract_text_from_mem(raw)
        .map_err(|e| FinError::msg(format!("PDF 文本层提取失败：{e}")))?;
    if text.trim().chars().count() < 10 {
        return Err(FinError::msg(
            "该 PDF 没有可用的文本层（疑似扫描件/图片版），请提供电子发票原文件或改用图片识别",
        ));
    }
    Ok(text)
}

// ---------------------------------------------------------------------------
// OFD（GB/T 33190—2016）
// ---------------------------------------------------------------------------

/// 从 OFD 版式文档里抽出文字。抽不出（或只有零星几个字）→ 明确报错。
///
/// 为什么按「页 → 图层 → 对象」逐层取文字，而不是渲染成图片再 OCR：
/// OFD 本身就是 ZIP + XML，文字是**结构化存在**的（`TextObject/TextCode` 的
/// `$text`），直接读出来是 OCR 之后的理想终点；渲染成位图再识别等于把确定信息
/// 主动降级成概率猜测，还多背一条渲染管线。
///
/// 文字对象的叠放顺序不等于阅读顺序：发票上「销售方名称」与它的值是两个独立的
/// 文字对象，中间可能隔着别的东西。所以每行文字对象单独成行输出，再由既有的
/// 正则/字段抽取按「键 + 值」的邻接关系去配对 —— 这与 PDF 文本层的处理方式一致。
pub fn ofd_text_layer(raw: &[u8]) -> Result<String, FinError> {
    let mut reader = ofd_core::OfdReader::new(
        ofd_core::OfdPackage::new(Cursor::new(raw.to_vec()))
            .map_err(|e| FinError::msg(format!("OFD 容器解析失败（不是合法的 OFD/ZIP）：{e}")))?,
    )
    .map_err(|e| FinError::msg(format!("OFD 主入口 OFD.xml 解析失败：{e}")))?;

    // DocBody 可能有多个（一份 OFD 里可以塞多个版式文档），全都要看。
    // 不取 `doc_bodies[0]` 就返回 —— 有的开票软件把正文放在第二个 DocBody 里。
    let bodies = reader.ofd().doc_bodies.clone();
    if bodies.is_empty() {
        return Err(FinError::msg(
            "OFD 中没有 DocBody（文档主体），文件可能已损坏",
        ));
    }

    let mut lines: Vec<String> = Vec::new();
    for body in &bodies {
        // DocRoot 缺失的 DocBody 是空的（规范里 DocRoot 可选），跳过而不是报错。
        if body.doc_root.is_none() {
            continue;
        }
        let doc = reader
            .load_document(body)
            .map_err(|e| FinError::msg(format!("OFD 版式文档 Document.xml 解析失败：{e}")))?;
        // 模板页是**文档级**的（页眉页脚、票面固定栏目标题），一份文档里只该取一次，
        // 否则每页都重复一遍。注意不能只看 `page.templates`：那是页面 Content 里
        // `<ofd:Template>` 的引用列表，很多开票软件根本不写这段，模板页照样存在。
        for tpl in doc.template_pages() {
            if let Ok(tp) = reader.load_template(&doc, tpl) {
                if let Some(content) = &tp.content {
                    for layer in &content.layers {
                        collect_text(&layer.objects, &mut lines);
                    }
                }
            }
        }
        for page_ref in doc.pages() {
            let page = reader
                .load_page(&doc, page_ref)
                .map_err(|e| FinError::msg(format!("OFD 页面内容解析失败：{e}")))?;
            if let Some(content) = &page.content {
                for layer in &content.layers {
                    collect_text(&layer.objects, &mut lines);
                }
            }
        }
    }

    let text = lines.join("\n");
    if text.trim().chars().count() < 10 {
        return Err(FinError::msg(
            "该 OFD 里没有可提取的文字（可能是纯图片版式或扫描件），请提供电子发票原文件或改用图片识别",
        ));
    }
    Ok(text)
}

/// 递归收集页块里的文字，按**版面位置**重排后再输出。
///
/// 为什么不能按 XML 出现顺序输出：很多开票软件把所有文字塞进一个 TextObject，
/// 每个 TextCode 带自己的 X/Y。XML 里的书写顺序与阅读顺序无关，直接拼就会
/// 出现「销售方名称：宁波样例制造有限公司价税合计（小写）」这种跨字段串行 ——
/// 值把下一行的键一起吞进正则的字符类里。
///
/// 排法：先按 Y 分行（同一行 = Y 相差不到半个字高），行内按 X 从左到右，
/// 行间从上到下。这正是人读票面的顺序，也是 PDF 文本层的天然输出顺序。
fn collect_text(blocks: &[ofd_core::PageBlock], out: &mut Vec<String>) {
    // (y, x, 该对象内各 TextCode 按 x 拼好的文字)
    let mut frags: Vec<(f64, f64, String)> = Vec::new();
    collect_frags(blocks, 0.0, 0.0, &mut frags);
    let mut rows = group_into_rows(frags);
    out.append(&mut rows);
}

/// 递归把文字对象摊成「(绝对 y, 绝对 x, 文字)」片段。
///
/// `ox` / `oy` 是父级容器的偏移（`PageBlockGroup` 与 `CompositeObject` 的
/// Boundary 原点）。OFD 里子对象的坐标是相对父容器的，不累加就会把嵌套文字的
/// 位置全算成 0，行分组全乱。
fn collect_frags(
    blocks: &[ofd_core::PageBlock],
    ox: f64,
    oy: f64,
    out: &mut Vec<(f64, f64, String)>,
) {
    for b in blocks {
        match b {
            ofd_core::PageBlock::Text(t) => {
                // 对象自身的 Boundary 与 TextCode 的 X/Y 都是相对父容器的。
                let bx = ox + t.boundary.x;
                let by = oy + t.boundary.y;
                // 一个 TextObject 里可能有多个 TextCode：多数情况是同一行的分段，
                // 少数生成器会塞多行。先按 Y 分行，再每行按 X 拼 —— 两种情况都对。
                let mut codes: Vec<(f64, f64, String)> = t
                    .text_codes
                    .iter()
                    .filter_map(|c| {
                        let s = c.text.as_deref()?.trim();
                        if s.is_empty() {
                            return None;
                        }
                        // TextCode 的 X/Y 缺省时退回对象原点（很多生成器不写）。
                        Some((c.x.unwrap_or(0.0), c.y.unwrap_or(0.0), s.to_string()))
                    })
                    .collect();
                if codes.is_empty() {
                    continue;
                }
                codes.sort_by(|a, b| {
                    a.1.partial_cmp(&b.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then(a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
                });
                // 对象内部也按 2mm 分行；每行片段单独输出，交给上层统一排序。
                const INNER_ROW_TOL: f64 = 2.0;
                let mut start = 0usize;
                while start < codes.len() {
                    let row_y = codes[start].1;
                    let mut end = start + 1;
                    while end < codes.len() && (codes[end].1 - row_y).abs() <= INNER_ROW_TOL {
                        end += 1;
                    }
                    let mut row: Vec<&(f64, f64, String)> = codes[start..end].iter().collect();
                    row.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                    let joined: String = row.iter().map(|(_, _, s)| s.as_str()).collect();
                    if !joined.trim().is_empty() {
                        out.push((by + row_y, bx + row[0].0, joined));
                    }
                    start = end;
                }
            }
            ofd_core::PageBlock::Block(group) => {
                // PageBlockGroup 没有 Boundary（只有 id + objects），不累加偏移。
                collect_frags(&group.objects, ox, oy, out);
            }
            // 图形 / 图像 / 复合对象里没有可读文字，忽略。
            _ => {}
        }
    }
}

/// 把片段按 Y 分行、行内按 X 排序，最后把每行片段用空格连起来。
///
/// 行内用**空格**连接而不是直接拼接：同一行上的「销售方名称：」与「宁波样例」
/// 是两个独立文字对象时应成一句可读文字；而同一个对象内部的分段已经在
/// [`collect_frags`] 里无分隔拼接过了。
fn group_into_rows(mut frags: Vec<(f64, f64, String)>) -> Vec<String> {
    if frags.is_empty() {
        return Vec::new();
    }
    frags.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    // 同一行的判定阈值：2mm。字号通常 2.5~4mm，2mm 以内视为同一行。
    const ROW_TOL: f64 = 2.0;
    let mut rows: Vec<Vec<(f64, String)>> = Vec::new();
    let mut cur_y = frags[0].0;
    for (y, x, s) in frags {
        if (y - cur_y).abs() > ROW_TOL || rows.is_empty() {
            rows.push(Vec::new());
            cur_y = y;
        }
        rows.last_mut().unwrap().push((x, s));
    }
    rows.into_iter()
        .map(|mut cells| {
            cells.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            cells
                .into_iter()
                .map(|(_, s)| s)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.trim().is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// 图片：二维码优先
// ---------------------------------------------------------------------------

/// 二维码里编码的关键字段（税局标准载荷）。
#[derive(Clone, Debug, Default)]
struct QrPayload {
    invoice_code: String,
    invoice_no: String,
    amount: String,
    date: String,
    invoice_type: String,
}

/// 解析税局标准二维码文本载荷。
///
/// 标准格式（逗号分隔）：`版本,类型码,发票代码,发票号码,金额,开票日期,校验码`。
/// 兼容含/不含版本前缀两种排布；发票号码必须是纯数字，否则视为格式不符。
fn parse_qr_payload(payload: &str) -> Option<QrPayload> {
    if payload.trim().is_empty() {
        return None;
    }
    let cleaned = payload.trim().replace(['，', '\t'], ",");
    let parts: Vec<&str> = cleaned
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 5 {
        return None;
    }
    // 含版本前缀时前两位是 版本标识/类型码，整体后移两位。
    let offset = if parts[0] == "01" || parts[0] == "02" {
        2
    } else {
        0
    };
    if parts.len() < offset + 5 {
        return None;
    }
    let type_code = if offset > 0 { parts[offset - 1] } else { "" };
    let invoice_code = parts[offset].to_string();
    let invoice_no = parts[offset + 1].to_string();
    let amount = parts[offset + 2].to_string();
    let date = parts[offset + 3].to_string();
    if invoice_no.is_empty() || !invoice_no.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // 金额必须能解析，否则不是我们认识的发票码。
    // 用 Money::parse 而不是 parse::<f64>() —— 金额一律走 Decimal，
    // 既符合全仓「金额不得用浮点」的约定，也避免 0.1+0.2 这类二进制误差在
    // 后续「价税合计 vs 不含税+税额」比对里凭空造出一个差额。
    if Money::parse(&amount.replace(',', "")).is_err() {
        return None;
    }
    Some(QrPayload {
        invoice_code,
        invoice_no,
        amount,
        date,
        invoice_type: type_name(type_code).unwrap_or("增值税发票").to_string(),
    })
}

/// 从图片字节里解出第一个二维码文本。解码失败返回 None（不报错，交给上层降级）。
fn decode_qr_text(raw: &[u8]) -> Option<String> {
    // 1) 用 image 解码成 8 位灰度（我们只开了 png/jpeg/bmp/gif 四种格式）。
    let img = image::load_from_memory(raw).ok()?.to_luma8();
    let (w, h) = img.dimensions();
    let (w, h) = (w as usize, h as usize);
    if w == 0 || h == 0 {
        return None;
    }
    // 2) 交给 rqrr 自己二值化并找码。像素来源用闭包按需取（不复制整幅到二次缓冲区）。
    let pixels = img.into_raw();
    let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| pixels[y * w + x]);
    let grids = prepared.detect_grids();
    for grid in grids {
        if let Ok((_meta, content)) = grid.decode() {
            let trimmed = content.trim().to_string();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// 图片通道：二维码解码 → 组装草稿。二维码缺失/不识别 → 明确报错。
///
/// 本机没有离线 OCR 引擎（不引入 tesseract/ONNX），所以图片通道只走二维码。
/// 二维码只编码号码/金额/日期，缺品名与交易对手 → 一律标记 [`needs_review`]。
pub fn parse_image(raw: &[u8], company: &str) -> Result<ParsedInvoice, FinError> {
    let payload_text = match decode_qr_text(raw) {
        Some(t) => t,
        None => return Err(FinError::msg(
            "图片中未能识别出二维码（本机未安装离线 OCR 引擎），请提供电子发票 PDF/XML，或手工录入",
        )),
    };
    let qr = match parse_qr_payload(&payload_text) {
        Some(q) => q,
        None => {
            return Err(FinError::msg(
                "识别到二维码但内容不是标准发票载荷，请手工录入核对",
            ))
        }
    };
    let total =
        pick_money(Some(&qr.amount)).ok_or_else(|| FinError::msg("二维码金额字段无法解析"))?;
    if !total.is_positive() {
        return Err(FinError::msg("二维码金额为零或负数，票面异常"));
    }
    let date = normalize_date(&qr.date);
    let warns: Vec<String> =
        vec!["二维码只含号码/金额/日期，缺少购销双方与品名，请补齐后认证".to_string()];

    // 置信度：二维码命中即确定性解码，但缺交易对手/品名 → 一定需复核。
    // 与参照实现同口径：core 五要素里命中 2 项（号码+金额/日期），
    // engine 置信度取 1.0，综合 0.5*hit + 0.5*1.0。
    let core_hits = [true, !date.is_empty(), true, false, false]
        .iter()
        .filter(|b| **b)
        .count();
    let hit_ratio = core_hits as f64 / 5.0;
    let mut confidence = 0.5 * hit_ratio + 0.5 * 1.0;
    if hit_ratio >= 0.6 {
        confidence = confidence.max(0.9);
    }
    confidence = confidence.min(1.0);
    let needs_review = confidence < OCR_CONFIDENCE_THRESHOLD || true; // 缺交易对手，恒需复核
    let conf_str = format!("{confidence:.4}");

    let inv = Invoice {
        id: 0,
        kind: "in".to_string(),
        code: qr.invoice_code.clone(),
        number: qr.invoice_no.clone(),
        date,
        buyer: String::new(),
        seller: String::new(),
        amount_tax: total,
        amount: total,
        tax: Money::ZERO,
        tax_rate: String::new(),
        status: "pending".to_string(),
        memo: format!("二维码识别（{}）", qr.invoice_type),
        attach_id: 0,
        created_by: String::new(),
        created_at: String::new(),
        updated_at: String::new(),
        parse: InvoiceParse {
            channel: "image".to_string(),
            raw_text: truncate_chars(&payload_text, RAW_TEXT_LIMIT),
            engine: "qr".to_string(),
            confidence: conf_str.clone(),
            needs_review,
            buyer_tax_no: String::new(),
            seller_tax_no: String::new(),
            item_summary: String::new(),
        },
    };
    let _ = company; // 图片通道没有购销信息，无法判方向，一律按进项登记
    Ok(ParsedInvoice {
        invoice: inv,
        channel: "image".to_string(),
        engine: "qr".to_string(),
        confidence: conf_str,
        needs_review,
        warnings: warns,
    })
}

// ---------------------------------------------------------------------------
// 统一入口
// ---------------------------------------------------------------------------

/// 按文件名扩展名选择通道解析。
///
/// `company` 是本企业名称，用于判断进项/销项；为空时按进项处理。
pub fn parse(filename: &str, raw: &[u8], company: &str) -> Result<ParsedInvoice, FinError> {
    let lower = filename.to_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");

    match ext {
        "xml" => {
            let flat = flat_from_xml(raw)?;
            let raw_text = String::from_utf8_lossy(raw).to_string();
            build_from_flat(&flat, company, "xml", "xml", &raw_text)
        }
        "json" => {
            let flat = flat_from_json(raw)?;
            let raw_text = String::from_utf8_lossy(raw).to_string();
            build_from_flat(&flat, company, "json", "json", &raw_text)
        }
        "pdf" => {
            let text = pdf_text_layer(raw)?;
            let flat = flat_from_text(&text);
            if flat.is_empty() {
                return Err(FinError::msg(
                    "PDF 有文本层但未匹配到发票字段，可能是非发票 PDF，请手工录入",
                ));
            }
            build_from_flat(&flat, company, "pdf", "pdf", &text)
        }
        "ofd" => {
            let text = ofd_text_layer(raw)?;
            let flat = flat_from_text(&text);
            if flat.is_empty() {
                return Err(FinError::msg(
                    "OFD 有文字层但未匹配到发票字段，可能是非发票 OFD，请手工录入",
                ));
            }
            build_from_flat(&flat, company, "ofd", "ofd", &text)
        }
        "png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp" | "tif" | "tiff" => {
            parse_image(raw, company)
        }
        _ => {
            // 其它（txt / csv / 无扩展名）：把内容当纯文本走正则
            let text = String::from_utf8_lossy(raw).to_string();
            let flat = flat_from_text(&text);
            if flat.is_empty() {
                return Err(FinError::msg(
                    "文本中未匹配到发票字段，请确认文件内容或手工录入",
                ));
            }
            build_from_flat(&flat, company, "text", "text", &text)
        }
    }
}

/// 判断文件名是否是本模块支持的识别格式。
pub fn is_supported(filename: &str) -> bool {
    let lower = filename.to_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    matches!(
        ext,
        "xml"
            | "json"
            | "pdf"
            | "ofd"
            | "png"
            | "jpg"
            | "jpeg"
            | "bmp"
            | "gif"
            | "webp"
            | "tif"
            | "tiff"
            | "txt"
            | "csv"
    )
}

/// 供上层构造 `Cursor`（PDF 抽取内部也可能用到，这里导出以便测试复用）。
pub fn _cursor(raw: &[u8]) -> Cursor<&[u8]> {
    Cursor::new(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_payload_with_version_prefix() {
        let p =
            parse_qr_payload("01,10,044031900111,12345678,1000.00,20200101,12345678901234567890,")
                .unwrap();
        assert_eq!(p.invoice_code, "044031900111");
        assert_eq!(p.invoice_no, "12345678");
        assert_eq!(p.amount, "1000.00");
        assert_eq!(p.date, "20200101");
        assert_eq!(p.invoice_type, "增值税普通发票(电子)");
    }

    #[test]
    fn qr_payload_without_version_prefix() {
        let p = parse_qr_payload("044031900111,12345678,88.50,20240315,CHECKCODE").unwrap();
        assert_eq!(p.invoice_no, "12345678");
        assert_eq!(p.amount, "88.50");
    }

    #[test]
    fn qr_payload_rejects_garbage() {
        assert!(parse_qr_payload("").is_none());
        assert!(parse_qr_payload("hello world").is_none());
        // 号码非数字
        assert!(parse_qr_payload("01,10,044031900111,ABCDE,100.00,20200101,CHK").is_none());
    }

    #[test]
    fn normalize_date_variants() {
        assert_eq!(normalize_date("20200101"), "2020-01-01");
        assert_eq!(normalize_date("2026-3-5"), "2026-03-05");
        assert_eq!(normalize_date("2026/12/31"), "2026-12-31");
        assert_eq!(normalize_date(""), "");
        assert_eq!(normalize_date("乱码"), "");
    }

    #[test]
    fn json_invoice_parsed() {
        let json = r#"{"InvoiceNumber":"12345678","InvoiceCode":"044001900111",
            "InvoiceDate":"2026-03-10","SellerName":"乙公司","BuyerName":"甲公司",
            "TotalAmount":"11300.00","TaxAmount":"1300.00","AmountWithoutTax":"10000.00",
            "ItemName":"钢材"}"#;
        let p = parse("a.json", json.as_bytes(), "乙公司").unwrap();
        assert_eq!(p.invoice.number, "12345678");
        assert_eq!(p.invoice.kind, "out", "销售方是本企业 → 销项");
        assert_eq!(p.invoice.amount_tax.fmt_plain(), "11300.00");
        assert_eq!(p.invoice.amount.fmt_plain(), "10000.00");
        assert_eq!(p.invoice.tax.fmt_plain(), "1300.00");
        assert_eq!(p.invoice.date, "2026-03-10");
        assert_eq!(p.invoice.parse.engine, "json");
    }

    #[test]
    fn json_derives_amount_from_total_minus_tax() {
        let json = br#"{"invoice_no":"99990001","total_amount":"106.00","tax_amount":"6.00"}"#;
        let p = parse("a.json", json, "").unwrap();
        // 缺不含税金额 → 用 价税合计 - 税额 推出 100.00
        assert_eq!(p.invoice.amount.fmt_plain(), "100.00");
    }

    #[test]
    fn missing_number_is_rejected() {
        let json = br#"{"TotalAmount":"11300.00","TaxAmount":"1300.00"}"#;
        let err = parse("a.json", json, "").unwrap_err();
        assert!(err.to_string().contains("发票号码"), "{}", err);
    }

    #[test]
    fn xml_invoice_parsed() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <Invoice>
          <InvoiceNumber>87654321</InvoiceNumber>
          <InvoiceCode>044031900111</InvoiceCode>
          <InvoiceDate>2026-05-06</InvoiceDate>
          <SellerName>甲方商贸</SellerName>
          <BuyerName>我方公司</BuyerName>
          <TotalAmount>565.00</TotalAmount>
          <TaxAmount>65.00</TaxAmount>
          <AmountWithoutTax>500.00</AmountWithoutTax>
          <ItemName>办公用品</ItemName>
        </Invoice>"#;
        let p = parse("inv.xml", xml.as_bytes(), "我方公司").unwrap();
        assert_eq!(p.invoice.number, "87654321");
        assert_eq!(p.invoice.kind, "in", "购买方是本企业 → 进项");
        assert_eq!(p.invoice.amount_tax.fmt_plain(), "565.00");
        assert_eq!(p.invoice.seller, "甲方商贸");
    }

    #[test]
    fn text_channel_extracts_fields() {
        let text = "增值税电子普通发票\n发票号码：12345678\n开票日期：2026年03月10日\n\
                    价税合计：￥11300.00\n税额：1300.00\n销售方名称：乙公司\n货物名称：钢材";
        let flat = flat_from_text(text);
        let p = build_from_flat(&flat, "", "text", "text", text).unwrap();
        assert_eq!(p.invoice.number, "12345678");
        assert_eq!(p.invoice.date, "2026-03-10");
        assert_eq!(p.invoice.amount_tax.fmt_plain(), "11300.00");
        assert_eq!(p.invoice.seller, "乙公司");
    }

    #[test]
    fn total_mismatch_only_warns_not_fixed() {
        let json = br#"{"invoice_no":"11112222","total_amount":"11300.00","tax_amount":"1300.00","amount":"9000.00"}"#;
        let p = parse("a.json", json, "").unwrap();
        // 9000 + 1300 != 11300 → 只提醒，不改数
        assert_eq!(p.invoice.amount.fmt_plain(), "9000.00");
        assert!(p.warnings.iter().any(|w| w.contains("不一致")));
    }

    #[test]
    fn supported_extensions() {
        assert!(is_supported("a.pdf"));
        assert!(is_supported("a.XML"));
        assert!(is_supported("a.png"));
        assert!(is_supported("a.ofd"));
        assert!(is_supported("发票.OFD"));
        assert!(!is_supported("a.docx"));
    }

    // ---- OFD 通道 ----

    /// 造一个最小 OFD 包（ZIP + 固定命名的 XML）。
    fn build_ofd(files: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for (name, content) in files {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    const OFD_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>t1</ofd:DocID></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#;

    const OFD_DOC: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:MaxUnitID>500</ofd:MaxUnitID>
    <ofd:PageArea><ofd:PhysicalBox>0 0 210 140</ofd:PhysicalBox></ofd:PageArea>
  </ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#;

    /// 把若干 (x, y, 文字) 变成一页并打成 OFD。
    fn ofd_with(items: &[(f64, f64, &str)]) -> Vec<u8> {
        let objs: Vec<String> = items
            .iter()
            .enumerate()
            .map(|(i, (x, y, t))| {
                format!(
                    r#"      <ofd:TextObject ID="{}" Boundary="{} {} 80 6"><ofd:TextCode X="0" Y="0">{}</ofd:TextCode></ofd:TextObject>"#,
                    100 + i,
                    x,
                    y,
                    t
                )
            })
            .collect();
        let page = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="100" Type="Body">
{}
  </ofd:Layer></ofd:Content>
</ofd:Page>"#,
            objs.join("\n")
        );
        build_ofd(&[
            ("OFD.xml", OFD_HEAD),
            ("Doc_0/Document.xml", OFD_DOC),
            ("Doc_0/Pages/Page_0/Content.xml", &page),
        ])
    }

    #[test]
    fn ofd_invoice_is_parsed() {
        let data = ofd_with(&[
            (10.0, 10.0, "发票号码：24312000000123456789"),
            (10.0, 20.0, "开票日期：2026年11月20日"),
            (10.0, 30.0, "销售方名称：宁波样例制造有限公司"),
            (10.0, 40.0, "价税合计（小写）：11300.00"),
            (10.0, 50.0, "税额：1300.00"),
            (10.0, 60.0, "金额：10000.00"),
        ]);
        let p = parse("a.ofd", &data, "").unwrap();
        assert_eq!(p.channel, "ofd");
        assert_eq!(p.invoice.number, "24312000000123456789");
        assert_eq!(p.invoice.date, "2026-11-20");
        assert_eq!(p.invoice.seller, "宁波样例制造有限公司");
        assert_eq!(p.invoice.amount_tax.fmt_plain(), "11300.00");
        assert_eq!(p.invoice.amount.fmt_plain(), "10000.00");
        assert_eq!(p.invoice.tax.fmt_plain(), "1300.00");
    }

    /// 数电票那种「块标题 + 名称：」的版式。**这条守的是「销售方=信息」那个 bug**：
    /// 旧正则会从「销售方信息」直接抓到「信息」两个字，非空、能骗过所有校验。
    #[test]
    fn ofd_shudian_layout_does_not_grab_the_block_title() {
        // 行距按真实票面留够（同一列相邻行 ≥ 6mm），否则会被行分组并成一行。
        let data = ofd_with(&[
            (10.0, 10.0, "发票号码：24312000000123456789"),
            (110.0, 10.0, "开票日期：2026年11月20日"),
            (10.0, 20.0, "购买方信息"),
            (14.0, 26.0, "名称：杭州示例科技有限公司"),
            (
                14.0,
                32.0,
                "统一社会信用代码/纳税人识别号：91330100MA2XXXXX1A",
            ),
            (10.0, 42.0, "销售方信息"),
            (14.0, 48.0, "名称：宁波样例制造有限公司"),
            (
                14.0,
                54.0,
                "统一社会信用代码/纳税人识别号：91330200MA2YYYYY2B",
            ),
            (10.0, 70.0, "项目名称：加工费"),
            (10.0, 84.0, "合 计 ¥10000.00 ¥1300.00"),
            (
                10.0,
                92.0,
                "价税合计（大写）壹万壹仟叁佰元整（小写）¥11300.00",
            ),
        ]);
        let p = parse("a.ofd", &data, "").unwrap();
        assert_eq!(p.invoice.seller, "宁波样例制造有限公司", "不能抓成「信息」");
        assert_eq!(p.invoice.buyer, "杭州示例科技有限公司");
        assert_eq!(p.invoice.parse.seller_tax_no, "91330200MA2YYYYY2B");
        assert_eq!(p.invoice.parse.buyer_tax_no, "91330100MA2XXXXX1A");
        assert_eq!(p.invoice.amount.fmt_plain(), "10000.00");
        assert_eq!(p.invoice.tax.fmt_plain(), "1300.00");
        assert_eq!(p.invoice.amount_tax.fmt_plain(), "11300.00");
        assert_eq!(p.invoice.parse.item_summary, "加工费");
    }

    /// 按版面位置重排。守两件事：
    /// ① 一个 TextObject 内的多个 TextCode 按 Y/X 排序；
    /// ② 多个 TextObject 在 XML 里顺序打乱时，仍按页面位置输出。
    /// 没有 ② 时，「销售方名称」会把下一行的「价税合计（小写）」吞进自己的值里
    /// —— 因为正则的字符类允许中文，一行串成「…有限公司价税合计（小写）」也能匹配。
    #[test]
    fn ofd_text_codes_are_reordered_by_position() {
        // 四个独立 TextObject，XML 里**故意从下往上写**（很多生成器按绘制顺序写，
        // 而绘制顺序可能与阅读顺序无关）。
        let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="100" Type="Body">
      <ofd:TextObject ID="104" Boundary="10 70 80 6" ><ofd:TextCode X="0" Y="0">价税合计（小写）：5650.00</ofd:TextCode></ofd:TextObject>
      <ofd:TextObject ID="103" Boundary="10 50 80 6" ><ofd:TextCode X="0" Y="0">发票号码：24312000000987654321</ofd:TextCode></ofd:TextObject>
      <ofd:TextObject ID="102" Boundary="10 30 80 6" ><ofd:TextCode X="0" Y="0">开票日期：2026年11月21日</ofd:TextCode></ofd:TextObject>
      <ofd:TextObject ID="101" Boundary="10 10 80 6" ><ofd:TextCode X="0" Y="0">销售方名称：宁波样例制造有限公司</ofd:TextCode></ofd:TextObject>
  </ofd:Layer></ofd:Content>
</ofd:Page>"#;
        let data = build_ofd(&[
            ("OFD.xml", OFD_HEAD),
            ("Doc_0/Document.xml", OFD_DOC),
            ("Doc_0/Pages/Page_0/Content.xml", page),
        ]);
        let text = ofd_text_layer(&data).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "应是四行: {text}");
        assert!(
            lines[0].starts_with("销售方名称"),
            "第一行应是销售方: {text}"
        );
        assert!(
            lines[1].starts_with("开票日期"),
            "第二行应是开票日期: {text}"
        );
        assert!(
            lines[2].starts_with("发票号码"),
            "第三行应是发票号码: {text}"
        );
        assert!(
            lines[3].starts_with("价税合计"),
            "第四行应是价税合计: {text}"
        );
        let p = parse("a.ofd", &data, "").unwrap();
        assert_eq!(p.invoice.seller, "宁波样例制造有限公司");
        assert_eq!(p.invoice.number, "24312000000987654321");
        assert_eq!(p.invoice.amount_tax.fmt_plain(), "5650.00");
    }

    /// 同一个 TextObject 里 TextCode 顺序打乱时也要按 Y 排。
    #[test]
    fn ofd_text_codes_in_one_object_are_sorted_by_y() {
        let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="100" Type="Body">
      <ofd:TextObject ID="101" Boundary="10 10 80 60">
        <ofd:TextCode X="0" Y="40">价税合计（小写）：5650.00</ofd:TextCode>
        <ofd:TextCode X="0" Y="0">销售方名称：宁波样例制造有限公司</ofd:TextCode>
        <ofd:TextCode X="0" Y="20">发票号码：24312000000987654321</ofd:TextCode>
      </ofd:TextObject>
  </ofd:Layer></ofd:Content>
</ofd:Page>"#;
        let data = build_ofd(&[
            ("OFD.xml", OFD_HEAD),
            ("Doc_0/Document.xml", OFD_DOC),
            ("Doc_0/Pages/Page_0/Content.xml", page),
        ]);
        let text = ofd_text_layer(&data).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("销售方名称"), "{text}");
        assert!(lines[1].starts_with("发票号码"), "{text}");
        assert!(lines[2].starts_with("价税合计"), "{text}");
        let p = parse("a.ofd", &data, "").unwrap();
        assert_eq!(p.invoice.seller, "宁波样例制造有限公司");
    }

    /// 纯图片版式的 OFD（只有线条，没有文字对象）必须明确报错，
    /// 而不是返回一个号码为空、金额为零的「成功」结果。
    #[test]
    fn ofd_without_text_layer_is_rejected() {
        let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="100" Type="Body">
      <ofd:PathObject ID="102" Boundary="10 10 190 120" LineWidth="1">
        <ofd:AbbreviatedData>M 0 0 L 190 0 L 190 120 L 0 120 C</ofd:AbbreviatedData>
      </ofd:PathObject>
  </ofd:Layer></ofd:Content>
</ofd:Page>"#;
        let data = build_ofd(&[
            ("OFD.xml", OFD_HEAD),
            ("Doc_0/Document.xml", OFD_DOC),
            ("Doc_0/Pages/Page_0/Content.xml", page),
        ]);
        let err = parse("a.ofd", &data, "").unwrap_err();
        assert!(format!("{err}").contains("没有可提取的文字"), "{err}");
    }

    /// 不是 ZIP 的东西必须以「容器解析失败」报出来，不能 panic。
    #[test]
    fn ofd_garbage_is_rejected_not_panicked() {
        let err = parse("a.ofd", b"this is not a zip", "").unwrap_err();
        assert!(format!("{err}").contains("OFD 容器解析失败"), "{err}");
    }

    /// 红冲（负数）票必须**明确拒绝并说清原因**，绝不能把负号吃掉当成正数票。
    ///
    /// 守的是「价税合计正则只认 [0-9]」那个 bug：`-1130.00` 会被抓成 `1130.00`，
    /// 于是一张冲销票变成一张正常销售票入账，销项税凭空多一笔 —— 而且系统里
    /// 看不出任何异常（金额正、字段全、置信度满分）。
    #[test]
    fn ofd_negative_invoice_is_refused_not_flipped() {
        let data = ofd_with(&[
            (10.0, 10.0, "发票号码：24312000000111000111"),
            (10.0, 20.0, "开票日期：2026年12月04日"),
            (10.0, 30.0, "销售方名称：宁波样例制造有限公司"),
            (10.0, 40.0, "项目名称：加工费（红冲）"),
            (10.0, 54.0, "合 计 ￥-1000.00 ￥-130.00"),
            (10.0, 66.0, "价税合计（小写）：-1130.00"),
        ]);
        let err = parse("a.ofd", &data, "").unwrap_err().to_string();
        assert!(err.contains("红冲"), "{err}");
        assert!(err.contains("-1130.00"), "要报出识别到的负数金额: {err}");
    }

    /// 税率栏要能认出来（老票「税率：13%」、数电票行尾「13%」）。
    #[test]
    fn ofd_tax_rate_is_extracted() {
        let data = ofd_with(&[
            (10.0, 10.0, "发票号码：24312000000333000333"),
            (10.0, 20.0, "开票日期：2026年12月06日"),
            (10.0, 30.0, "销售方名称：宁波样例制造有限公司"),
            (10.0, 40.0, "项目名称：加工费"),
            (10.0, 48.0, "税率：13%"),
            (10.0, 60.0, "合 计 ￥1000.00 ￥130.00"),
            (10.0, 72.0, "价税合计（小写）￥1130.00"),
        ]);
        let p = parse("a.ofd", &data, "").unwrap();
        assert_eq!(p.invoice.tax_rate, "13", "百分号要去掉但数值保留");
    }

    /// 模板页里的文字（票面固定栏目标题、页眉）要取到，且只取一次。
    ///
    /// 守的是「只看 page.templates 引用列表」那个 bug：很多开票软件不写页面里的
    /// `<ofd:Template>` 引用，模板页却真实存在 —— 只按引用找就永远读不到，
    /// 而票面上的「增值税专用发票」这种字样恰好能帮助判断票种。
    #[test]
    fn ofd_template_page_text_is_collected_once() {
        let tpl = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Content><ofd:Layer ID="200" Type="Body">
      <ofd:TextObject ID="900" Boundary="10 5 150 6"><ofd:TextCode X="0" Y="0">浙江增值税专用发票</ofd:TextCode></ofd:TextObject>
  </ofd:Layer></ofd:Content></ofd:Page>"#;
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016"><ofd:Content><ofd:Layer ID="100" Type="Body">
      <ofd:TextObject ID="101" Boundary="10 20 150 6"><ofd:TextCode X="0" Y="0">发票号码：24312000000444000555</ofd:TextCode></ofd:TextObject>
      <ofd:TextObject ID="102" Boundary="10 30 150 6"><ofd:TextCode X="0" Y="0">开票日期：2026年11月30日</ofd:TextCode></ofd:TextObject>
      <ofd:TextObject ID="103" Boundary="10 40 150 6"><ofd:TextCode X="0" Y="0">销售方名称：宁波样例制造有限公司</ofd:TextCode></ofd:TextObject>
      <ofd:TextObject ID="104" Boundary="10 50 150 6"><ofd:TextCode X="0" Y="0">项目名称：加工费</ofd:TextCode></ofd:TextObject>
      <ofd:TextObject ID="105" Boundary="10 60 150 6"><ofd:TextCode X="0" Y="0">合 计 ￥1000.00 ￥130.00</ofd:TextCode></ofd:TextObject>
      <ofd:TextObject ID="106" Boundary="10 70 150 6"><ofd:TextCode X="0" Y="0">价税合计（小写）￥1130.00</ofd:TextCode></ofd:TextObject>
  </ofd:Layer></ofd:Content></ofd:Page>"#;
        let doc = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016"><ofd:CommonData><ofd:MaxUnitID>900</ofd:MaxUnitID>
  <ofd:PageArea><ofd:PhysicalBox>0 0 210 140</ofd:PhysicalBox></ofd:PageArea>
  <ofd:TemplatePage ID="50" Name="票面模板" BaseLoc="Pages/Tpl_0/Content.xml"/>
</ofd:CommonData><ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages></ofd:Document>"#;
        let data = build_ofd(&[
            ("OFD.xml", OFD_HEAD),
            ("Doc_0/Document.xml", doc),
            ("Doc_0/Pages/Page_0/Content.xml", body),
            ("Doc_0/Pages/Tpl_0/Content.xml", tpl),
        ]);
        let text = ofd_text_layer(&data).unwrap();
        assert_eq!(
            text.matches("浙江增值税专用发票").count(),
            1,
            "模板文字应只出现一次: {text}"
        );
        let p = parse("a.ofd", &data, "").unwrap();
        assert_eq!(p.invoice.number, "24312000000444000555");
    }

    /// 购销双方都是本企业时要提醒（内部/关联方票据），不能默默当成销项票。
    #[test]
    fn ofd_both_sides_are_company_warns() {
        let data = ofd_with(&[
            (10.0, 10.0, "发票号码：24312000000888000999"),
            (10.0, 20.0, "开票日期：2026年12月03日"),
            (10.0, 30.0, "购买方名称：本公司"),
            (10.0, 40.0, "销售方名称：本公司"),
            (10.0, 50.0, "项目名称：加工费"),
            (10.0, 64.0, "合 计 ￥100.00 ￥13.00"),
            (10.0, 76.0, "价税合计（小写）￥113.00"),
        ]);
        let p = parse("a.ofd", &data, "本公司").unwrap();
        assert!(
            p.warnings.iter().any(|w| w.contains("购销双方都是本企业")),
            "应提醒关联方票据: {:?}",
            p.warnings
        );
    }

    /// 置信度必须反映实际命中情况。守的是「全 0 金额还报 100% 置信」那个 bug。
    #[test]
    fn ofd_missing_fields_lower_confidence() {
        // 只有号码和日期，销售方/品名/金额全缺
        let data = ofd_with(&[
            (10.0, 10.0, "发票号码：24312000000123456789"),
            (10.0, 20.0, "开票日期：2026年11月20日"),
            (10.0, 30.0, "价税合计（小写）：113.00"),
        ]);
        let p = parse("a.ofd", &data, "").unwrap();
        assert!(p.needs_review, "缺销售方与品名必须要求复核");
        assert_ne!(p.confidence, "1.00", "缺字段不能报满分");

        // 全都在 → 满分且不要求复核
        let full = ofd_with(&[
            (10.0, 10.0, "发票号码：24312000000123456789"),
            (10.0, 20.0, "开票日期：2026年11月20日"),
            (10.0, 30.0, "销售方名称：宁波样例制造有限公司"),
            (10.0, 40.0, "项目名称：加工费"),
            (10.0, 50.0, "价税合计（小写）：113.00"),
        ]);
        let pf = parse("a.ofd", &full, "").unwrap();
        assert_eq!(pf.confidence, "1.00");
        assert!(!pf.needs_review);
    }
}
