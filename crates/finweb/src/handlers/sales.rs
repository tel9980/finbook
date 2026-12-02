//! 由 `handlers.rs` 拆分而来。
//!
//! 为什么拆：这个文件曾到 18119 行 / 525 个顶层项，任何一次改动都要在十几屏里
//! 找目标，`clippy::too_many_lines` 报了 17 处、也无法按域做 code review。
//! 拆分只搬位置、不改一行逻辑 —— 判据是全量测试与变异套件在拆前拆后一致。
//! HTTP 请求处理函数

use super::*;

pub(super) async fn list_invoices(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<InvoiceListQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::FinReport)?;
    let db = &user.db;
    // 上限 500 条（与凭证报表列表同口径）：limit=None 等于不限，把全库发票一次性
    // 读进内存并整包序列化。超限时按开票日期倒序截断，truncated 回报给调用方，
    // 让它收窄筛选条件而不是误以为"就这么多"。
    const INVOICE_LIST_MAX: i64 = 500;
    let rows = findb::invoices::list(
        db,
        &findb::invoices::InvoiceQuery {
            kind: if q.kind.is_empty() {
                None
            } else {
                Some(q.kind)
            },
            status: if q.status.is_empty() {
                None
            } else {
                Some(q.status)
            },
            keyword: if q.keyword.is_empty() {
                None
            } else {
                Some(q.keyword)
            },
            limit: Some(INVOICE_LIST_MAX),
        },
    )?;
    let items: Vec<serde_json::Value> = rows.iter().map(invoice_json).collect();
    Ok(Json(json!({
        "rows": items,
        "total": items.len(),
        "limit": INVOICE_LIST_MAX,
        "truncated": items.len() as i64 >= INVOICE_LIST_MAX,
    })))
}

pub(super) async fn invoice_summary(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::FinReport)?;
    let db = &user.db;
    let sum = findb::invoices::summary(db)?;
    let by_kind: serde_json::Map<String, serde_json::Value> = sum
        .into_iter()
        .map(|(k, tax_total, tax_amt, n)| {
            (
                k.clone(),
                json!({ "amount_tax": tax_total.fmt_money(), "tax": tax_amt.fmt_money(), "count": n }),
            )
        })
        .collect();
    Ok(Json(json!({ "by_kind": by_kind })))
}

/// 下推开票：采购订单 → 进项发票（金额=订单整单，状态=待认证），记录单据勾稽
pub(super) async fn invoice_from_po(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<InvoiceFromPo>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherNew)?;
    let db = &user.db;
    let id = findb::invoices::push_from_po(db, req.po_id, user.username())?;
    db.log(
        user.username(),
        "发票",
        "下推采购发票",
        &format!("PO#{} → 发票#{id}", req.po_id),
    )?;
    Ok(Json(json!({ "ok": true, "invoice_id": id })))
}

/// 下推开票：销售订单 → 销项发票（金额=订单整单，状态=待认证），记录单据勾稽
pub(super) async fn invoice_from_so(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<InvoiceFromSo>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherNew)?;
    let db = &user.db;
    let id = findb::invoices::push_from_so(db, req.so_id, user.username())?;
    db.log(
        user.username(),
        "发票",
        "下推销售发票",
        &format!("SO#{} → 发票#{id}", req.so_id),
    )?;
    Ok(Json(json!({ "ok": true, "invoice_id": id })))
}

pub(super) async fn create_invoice(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<InvoiceReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherNew)?;
    let db = &user.db;
    let inv = invoice_from_req(&req)?;
    let id = findb::invoices::insert(db, &inv, user.username())?;
    Ok(Json(json!({ "id": id })))
}

/// 发票识别：上传一个文件，返回一张待确认的发票草稿（**不落库**）。
///
/// 为什么"解析"和"保存"分成两个接口：识别结果必须让人看一眼再入账。
/// 自动入库的话，一张识别错的票会直接进台账、参与认证与抵扣计算，
/// 事后没人知道错在哪一步。这里只给草稿，前端填好用户点保存才 POST /api/invoices。
///
/// 解析本身是纯 CPU 活（XML/PDF/图片解码），放 `spawn_blocking`，
/// 不占 tokio 的异步工作线程 —— 与 `import_analyze` 同一套理由。
pub(super) async fn invoice_parse(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    mut multipart: axum::extract::Multipart,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherNew)?;
    let company = user.company.clone();

    let mut filename = String::new();
    let mut data: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传解析失败：{e}")))?
    {
        if field.name() == Some("file") {
            filename = field.file_name().unwrap_or("").to_string();
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("读取上传内容失败：{e}")))?;
            data = Some(bytes.to_vec());
            break;
        }
    }
    let data = data.ok_or_else(|| AppError::bad_request("缺少文件字段 file"))?;
    if data.is_empty() {
        return Err(AppError::bad_request("上传文件为空"));
    }
    if data.len() > findb::attach::MAX_FILE_SIZE {
        return Err(AppError::bad_request("文件超过 10MB 上限"));
    }
    if !findb::invoice_import::is_supported(&filename) {
        return Err(AppError::bad_request(
            "不支持的文件类型：请上传 PDF / OFD / XML / JSON / 图片（png/jpg/bmp/gif）或文本文件",
        ));
    }

    let parsed = tokio::task::spawn_blocking(move || {
        findb::invoice_import::parse(&filename, &data, &company)
    })
    .await
    .map_err(|e| AppError::Internal(format!("发票识别任务失败：{e}")))??;

    // 顺手查一下同号发票是否已登记：让用户在选择"保存"前就知道会撞号。
    let duplicate =
        findb::invoices::find_by_number(&user.db, &parsed.invoice.kind, &parsed.invoice.number)?
            .map(|e| {
                json!({
                    "id": e.id,
                    "number": e.number,
                    "date": e.date,
                    "amount_tax": e.amount_tax.fmt_money(),
                    "seller": e.seller,
                })
            });

    let inv = &parsed.invoice;
    Ok(Json(json!({
        "draft": {
            "kind": inv.kind,
            "code": inv.code,
            "number": inv.number,
            "date": inv.date,
            "buyer": inv.buyer,
            "seller": inv.seller,
            "amount_tax": inv.amount_tax.fmt_money(),
            "amount": inv.amount.fmt_money(),
            "tax": inv.tax.fmt_money(),
            "tax_rate": inv.tax_rate,
            "memo": inv.memo,
            "parse_channel": parsed.channel,
            "raw_text": inv.parse.raw_text,
            "engine": parsed.engine,
            "confidence": parsed.confidence,
            "needs_review": parsed.needs_review,
            "buyer_tax_no": inv.parse.buyer_tax_no,
            "seller_tax_no": inv.parse.seller_tax_no,
            "item_summary": inv.parse.item_summary,
        },
        "warnings": parsed.warnings,
        "duplicate": duplicate,
    })))
}

pub(super) async fn invoice_set_status(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Json(req): Json<InvoiceStatusReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherEdit)?;
    let db = &user.db;
    // 归属校验：状态机接口同样不得改他人录入的发票（否则绕过 update_invoice 的守卫）
    let existing =
        findb::invoices::get(db, id)?.ok_or_else(|| AppError::not_found("发票不存在"))?;
    if existing.created_by != user.username() && !user.user.is_admin() {
        return Err(AppError::forbidden("无权修改他人录入的发票状态"));
    }
    let inv = findb::invoices::set_status(db, id, &req.status, user.username())?;
    Ok(Json(invoice_json(&inv)))
}

/// 某一税率档的构成发票：回答「这个汇总数由哪几张票构成」
pub(super) async fn get_tax_vat_detail(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let period = query_period(&state, &user, &q);
    let kind = q.get("kind").map(|s| s.trim()).unwrap_or("out");
    if kind != "out" && kind != "in" {
        return Err(AppError::bad_request(
            "kind 只能是 out（销项）或 in（进项）",
        ));
    }
    let rate = q
        .get("rate")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("缺少参数 rate（税率档，如 13）"))?;
    let rows = findb::taxdecl::bucket_detail(db, kind, period, rate)?;
    Ok(Json(
        json!({ "kind": kind, "rate": rate, "rows": rows, "count": rows.len() }),
    ))
}

/// 申报前体检：把「票上的数」和「账上的数」摆在一起看差在哪
///
/// 为什么不塞进 `/tax/vat`：申报表是**结果**，体检是**过程**。
/// 会计会在报税那几天反复点体检、改票、再体检，而申报表只在最后看一次。
/// 两个东西的生命周期完全不同，塞一个响应里只会让前端每次改一张票就重渲整张表。
///
/// 也不做「自动改账」：体检只举手，不动手。任何自动修正都会在真出问题时
/// 让会计失去追查的入口。
pub(super) async fn get_tax_precheck(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let period = query_period(&state, &user, &q);
    let r = findb::taxprecheck::precheck(db, period)?;
    let items: Vec<serde_json::Value> = r
        .items
        .iter()
        .map(|i| {
            json!({
                "level": i.level.label(),
                "code": i.code,
                "title": i.title,
                "detail": i.detail,
                "amount": i.amount.map(|a| a.fmt_money()),
            })
        })
        .collect();
    Ok(Json(json!({
        "period": r.period,
        "can_file": r.can_file,
        "errors": r.errors,
        "warns": r.warns,
        "infos": r.infos,
        "items": items,
    })))
}

/// 导出申报表 CSV（带 BOM，Excel 双击直接打开不乱码）
pub(super) async fn export_tax_vat(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, AppError> {
    user.require(Perm::Export)?;
    let db = &user.db;
    let period = query_period(&state, &user, &q);
    let f = findb::taxdecl::vat_main_form(db, period)?;
    let company = db.options().company;

    let mut out = String::from("\u{feff}");
    let mut row = |cells: &[String]| {
        out.push_str(
            &cells
                .iter()
                .map(|c| csv_escape(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    };
    let s = |v: &fincore::Money| v.fmt_money();

    row(&[
        "增值税一般纳税人申报表（主表）".into(),
        format!("税款所属期：{}", f.period),
        format!("纳税人名称：{company}"),
        format!("纳税人识别号：{}", db.options().tax_no),
    ]);
    row(&[]);
    row(&["一、销项税额".into(), "本期数".into()]);
    row(&["一般计税方法计税销售额".into(), s(&f.sales_general)]);
    row(&["简易计税方法计税销售额".into(), s(&f.sales_simple)]);
    row(&["免征增值税销售额".into(), s(&f.sales_exempt)]);
    row(&["销项税额".into(), s(&f.output_tax)]);
    row(&[]);
    row(&["二、进项税额".into(), "本期数".into()]);
    row(&["本期认证相符的进项税额".into(), s(&f.input_tax)]);
    row(&["上期留抵税额".into(), "（人工填报）".into()]);
    row(&["进项税额转出额".into(), "（人工填报，见附列资料三）".into()]);
    row(&[]);
    row(&["三、税额计算".into(), "本期数".into()]);
    row(&["应纳税额".into(), s(&f.payable)]);
    row(&["未开票销售额".into(), s(&f.unbilled_sales)]);
    row(&["未开票收入销项税额".into(), s(&f.unbilled_tax)]);
    row(&[]);
    row(&["四、附加税费".into(), "本期数".into()]);
    row(&[
        format!("城市维护建设税（{}）", f.surcharge.city_rate),
        s(&f.surcharge.city_tax),
    ]);
    row(&[
        format!("教育费附加（{}）", f.surcharge.edu_rate),
        s(&f.surcharge.edu),
    ]);
    row(&[
        format!("地方教育附加（{}）", f.surcharge.local_edu_rate),
        s(&f.surcharge.local_edu),
    ]);
    row(&["附加税费合计".into(), s(&f.surcharge.total)]);

    for t in [&f.details_out, &f.details_in] {
        row(&[]);
        row(&[
            t.title.clone(),
            "税率".into(),
            "张数".into(),
            "销售额".into(),
            "税额".into(),
            "价税合计".into(),
        ]);
        for b in &t.buckets {
            row(&[
                String::new(),
                format!("{}%", b.rate),
                b.count.to_string(),
                s(&b.net),
                s(&b.tax),
                s(&b.gross),
            ]);
        }
        row(&[
            "合计".into(),
            String::new(),
            t.count.to_string(),
            s(&t.net_total),
            s(&t.tax_total),
            s(&t.gross_total),
        ]);
    }

    // 提示随表导出：拿到 CSV 的人（不一定是出表的会计）也要知道哪些数没算
    if !f.warnings.is_empty() {
        row(&[]);
        row(&["口径说明（以下各项系统不代算，需人工填报）".into()]);
        for w in &f.warnings {
            row(&[format!("· {w}")]);
        }
    }

    // 中文文件名必须用 filename*=UTF-8'' 百分号编码，否则浏览器下下来名字乱码。
    // 与附件下载（send_attachment）同一套写法，不引新依赖。
    let fname = format!("增值税申报表_{}_{}.csv", company, f.period);
    let encoded: String = fname.bytes().map(|b| format!("%{b:02X}")).collect();
    let mut resp = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/csv; charset=utf-8")],
        out,
    )
        .into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&format!(
        "attachment; filename=\"vat_{}.csv\"; filename*=UTF-8''{encoded}",
        f.period
    )) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

pub(super) async fn get_so_reconcile(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let rows = findb::scm2::so_reconcile(db, current_period(&state, &user))?;
    Ok(Json(serde_json::json!({ "rows": rows })))
}

/// 报价工作台（P2-8）：一屏给出「最近报价 / 历史成交 / 当前成本」三联。
///
/// 接电话问价时用，所以是 GET 且**不落库**。成本数字按 `Perm::CostOps` 掩码
/// （与报价行毛利同一口子），但「这货没成本数据」那条提示留着 —— 它不泄露
/// 金额，却是业务员报价前必须知道的事。
pub(super) async fn quote_workbench(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let period = q
        .get("period")
        .and_then(|s| parse_period(s))
        .unwrap_or_else(|| current_period(&state, &user));
    let customer = q.get("customer").map(|s| s.as_str()).unwrap_or("");
    let item = q.get("item").map(|s| s.as_str()).unwrap_or("");
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(20);
    let mut wb = findb::sales::quote_workbench(db, period, customer, item, limit)?;
    if !user.user.can(Perm::PriceView) {
        // 没价格权限：单价/税额/合计全抹掉，但**保留**单据号与日期
        // （业务员得能说「上回给您报的是 BJ202601-003 那张单」）。
        for r in &mut wb.recent {
            r.unit_price = Money::ZERO;
            r.tax_rate = Money::ZERO;
            r.total_incl = Money::ZERO;
        }
        for d in &mut wb.deals {
            d.last_price = Money::ZERO;
            d.min_price = Money::ZERO;
            d.max_price = Money::ZERO;
        }
    }
    mask_margins(&mut wb.costs, user.user.can(Perm::CostOps));
    Ok(Json(serde_json::json!({
        "customer_code": wb.customer_code,
        "customer_name": wb.customer_name,
        "recent": wb.recent,
        "deals": wb.deals,
        "costs": wb.costs,
        "warns": wb.warns,
    })))
}

pub(super) async fn list_quotation(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let period = q
        .get("period")
        .and_then(|s| parse_period(s))
        .unwrap_or_else(|| current_period(&state, &user));
    let mut rows = findb::sales::quo_list(db, period)?;
    // 字段级价格权限：无「价格查看」者，单价/税率/金额/税额/合计服务端置零（数量保留）
    if !user.user.can(Perm::PriceView) {
        for q in &mut rows {
            q.unit_price = Money::ZERO;
            q.total_amount = Money::ZERO;
            q.total_tax = Money::ZERO;
            q.total_incl = Money::ZERO;
            for l in &mut q.lines {
                l.unit_price = Money::ZERO;
                l.tax_rate = Money::ZERO;
                l.amount = Money::ZERO;
                l.tax_amount = Money::ZERO;
                l.total = Money::ZERO;
            }
        }
    }
    Ok(Json(serde_json::json!({ "rows": rows })))
}

/// 报价单 vs 实际结算对账：报价单转成订单后，实际单价与报价单价差多少、差在哪。
pub(super) async fn get_quo_reconcile(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let period = q
        .get("period")
        .and_then(|s| parse_period(s))
        .unwrap_or_else(|| current_period(&state, &user));
    let rows = findb::sales::quo_reconcile(db, period)?;
    Ok(Json(serde_json::json!({ "rows": rows })))
}

/// 报价对账表导出 Excel：给老板/客户留档。
pub(super) async fn export_quo_reconcile(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let period = q
        .get("period")
        .and_then(|s| parse_period(s))
        .unwrap_or_else(|| current_period(&state, &user));
    let rows = findb::sales::quo_reconcile(db, period)?;

    let mut out: Vec<Vec<String>> = Vec::with_capacity(rows.len());
    for r in &rows {
        let none = r.so_id == 0;
        out.push(vec![
            r.quo_no.clone(),
            if r.customer_name.trim().is_empty() {
                r.customer_code.clone()
            } else {
                r.customer_name.clone()
            },
            r.item_name.clone(),
            r.quo_qty.fmt_qty(),
            r.quo_price.fmt_exact(),
            if none {
                String::new()
            } else {
                r.so_price.fmt_exact()
            },
            if none {
                String::new()
            } else {
                r.diff.fmt_exact()
            },
            if none {
                String::new()
            } else {
                r.diff_amount.fmt_exact()
            },
            if none {
                "未转订单".to_string()
            } else {
                r.so_status.clone()
            },
        ]);
    }

    let sheet = crate::xlsxout::Sheet::titled(
        "报价对账",
        "报价单 vs 实际结算对账",
        &format!("期间 {}", period.label()),
        &[
            "单号",
            "客户",
            "存货",
            "数量",
            "报价单价",
            "实际单价",
            "单价差",
            "差额",
            "订单状态",
        ],
        &[
            crate::xlsxout::ColFmt::Text,
            crate::xlsxout::ColFmt::Text,
            crate::xlsxout::ColFmt::Text,
            crate::xlsxout::ColFmt::Money,
            crate::xlsxout::ColFmt::Money,
            crate::xlsxout::ColFmt::Money,
            crate::xlsxout::ColFmt::Money,
            crate::xlsxout::ColFmt::Money,
            crate::xlsxout::ColFmt::Text,
        ],
    )
    .with_rows(out);

    let filename = format!("报价对账-{}.xlsx", period.label());
    user.db.log(
        user.username(),
        "导出",
        "报价对账",
        &format!("期间 {}（{} 条）", period.label(), rows.len()),
    )?;
    super::build_xlsx(&[sheet], &filename, "报价对账")
}

/// 逐行「缺价就按价目表算」：只填了规格/口径、没填单价的行，用价目表算出单价，
/// 并把折算过程、税率、是否含税、取整口径整段抄进行快照。
/// 行上的单价是**当时的承诺**：价目表以后怎么调，都不回头改这张单。
///
/// 新增与修改（`save_quotation` / `update_quotation`）走同一个函数 —— 两处各写一遍
/// 早晚会走岔：曾经修改那条路忘了抄税率，改一次单税就没了。
fn fill_line_from_price_list(
    db: &findb::Db,
    customer_code: &str,
    l: &mut findb::sales::QuotationLine,
) -> findb::DbResult<Option<findb::processfee::QuotePrice>> {
    if l.unit_price.is_zero() && (!l.spec.trim().is_empty() || !l.calc_unit.trim().is_empty()) {
        // 密度：报价单这行没有密度输入框（客户不会天天填），按物料档案里记的来。
        // **不设默认值**：铝 2.70 与钢 7.85 差三倍，猜一个就等于把价格算错三倍。
        // 档案里没记、又真按 kg/吨 报管材 → 由 spec_why_failed 报
        // 「按重量算要填密度」，让人去物料档案补，而不是悄悄按钢价算。
        let density =
            findb::processfee::item_density(db, &l.item_code).unwrap_or(fincore::Money::ZERO);
        let p = findb::processfee::price_for_line(
            db,
            &l.item_code,
            customer_code,
            l.qty,
            &l.spec,
            &l.calc_unit,
            &l.process,
            density,
        )?;
        l.unit_price = p.unit_price;
        l.calc_qty = p.calc_qty.fmt_qty();
        if l.calc_unit.trim().is_empty() {
            l.calc_unit = p.calc_unit.clone();
        }
        l.rule_id = p.rule_id;
        // 税与取整：以前只回单价，税在这一步蒸发、转订单时清零
        l.tax_rate = p.tax_rate;
        l.tax_incl = p.tax_incl;
        if l.round_mode.trim().is_empty() {
            l.round_mode = p.round_mode.clone();
        }
        if l.round_to.is_zero() {
            l.round_to = p.round_to;
        }
        // 算过价就把整份报价结果带回去：老接口的 price 字段靠它（前端拿它显示折算过程）
        return Ok(Some(p));
    }
    Ok(None)
}

/// 毛利探针的服务端裁剪：只有「成本作业」权限才看得见成本与毛利数字。
///
/// 无权限者仍拿到两个布尔红灯（低于成本 / 低于历史最低）——那是"这单有问题"
/// 的提示，不泄露成本；这层若也掩掉，审批人就只能闭眼点通过。
fn mask_margins(margins: &mut [findb::sales::LineMargin], can_cost: bool) {
    if can_cost {
        return;
    }
    for m in margins {
        m.cost = Money::ZERO;
        m.margin = Money::ZERO;
        m.margin_rate = Money::ZERO;
        m.last_price = Money::ZERO;
        m.min_price = Money::ZERO;
    }
}

pub(super) async fn save_quotation(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(mut req): Json<findb::sales::Quotation>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    if req.no.is_empty() {
        req.no = findb::sales::quo_next_no(db, req.period)?;
    }
    if req.prepared_by.is_empty() {
        req.prepared_by = user.user.display_name.clone();
    }
    // 老的单行录入（前端只填了首行、没传 lines）：先用首行字段兜底成一行，
    // **必须放在逐行补价之前** —— 否则兜底那一行单价是 0，价目表就再也不会去算它。
    if req.lines.is_empty() && !req.item_code.trim().is_empty() {
        req.lines.push(findb::sales::QuotationLine {
            item_code: req.item_code.clone(),
            item_name: req.item_name.clone(),
            spec: req.spec.clone(),
            calc_unit: req.calc_unit.clone(),
            process: req.process.clone(),
            qty: req.qty,
            calc_qty: req.calc_qty.clone(),
            rule_id: req.rule_id,
            unit_price: req.unit_price,
            round_to: req.round_to,
            ..Default::default()
        });
    }
    // 首行的算价结果单独留一份：老接口的 price / price_check 只谈首行，
    // 前端「折算过程」小卡片和既有调用方都还在读它。
    let mut price: Option<findb::processfee::QuotePrice> = None;
    for (i, l) in req.lines.iter_mut().enumerate() {
        let got = fill_line_from_price_list(db, &req.customer_code, l)?;
        if i == 0 {
            price = got;
        }
    }
    if req.lines.is_empty() {
        return Err(AppError::bad_request(
            "报价单至少要有 1 行明细 —— 先挑一个物料填数量",
        ));
    }
    if req.round_to.is_zero() {
        req.round_to = fincore::Money::parse_or_zero("0.01");
    }
    let id = findb::sales::quo_save(db, &mut req)?;
    // 存完逐行对价目表：把 1.5 写成 15 是常事。只提示、不拦单 ——
    // 手工价有时是对的（老客户、一次性让价），系统不该替业务员拍板。
    let mut warns: Vec<String> = Vec::new();
    for l in &req.lines {
        let check = findb::processfee::check_quote_price(
            db,
            &l.item_code,
            &req.customer_code,
            l.unit_price,
            l.qty,
        )
        .ok();
        match &check {
            Some(c) if c.kind == "mismatch" => warns.push(format!(
                "【{}】单价对不上：价目表 {} 元/{}（折合每 {} {} 元），这行填 {} 元，差 {}",
                if l.item_name.trim().is_empty() { l.item_code.as_str() } else { l.item_name.as_str() },
                c.rule_price.fmt_money(),
                if c.rule_unit.is_empty() { "单位" } else { c.rule_unit.as_str() },
                c.stock_unit,
                c.per_unit.fmt_money(),
                l.unit_price.fmt_money(),
                c.diff.fmt_money()
            )),
            Some(c) if c.kind == "unit_unknown" => warns.push(format!(
                "【{}】价目表按 {} 记价（{} 元），但没录「1 {} = 多少 {}」，没法折成每 {} 的价 —— 先去单价表补一条折算系数",
                if l.item_name.trim().is_empty() { l.item_code.as_str() } else { l.item_name.as_str() },
                c.rule_unit, c.rule_price.fmt_money(), c.stock_unit, c.rule_unit, c.stock_unit
            )),
            _ => {}
        }
    }
    let warn = if warns.is_empty() {
        None
    } else {
        Some(warns.join("\n"))
    };
    // 毛利探针（P1-5）：成本一次性算完，前端行旁显示「成本/毛利/毛利率」，
    // 低于成本或低于该客户历史最低价的行标红。无「成本作业」权限的只拿到红灯。
    let mut margins = findb::sales::line_margin(db, &req.customer_code, req.period, &req.lines)?;
    let can_cost = user.user.can(Perm::CostOps);
    mask_margins(&mut margins, can_cost);
    // 首行再对一次价目表（多行时只报首行的 kind，全量明细在 price_warn 里逐行列）
    let price_check = req.lines.first().and_then(|l| {
        findb::processfee::check_quote_price(
            db,
            &l.item_code,
            &req.customer_code,
            l.unit_price,
            l.qty,
        )
        .ok()
    });
    Ok(Json(serde_json::json!({
        "id": id,
        "no": req.no,
        "lines": req.lines,
        "line_count": req.lines.len(),
        "total_amount": req.total_amount.fmt_money(),
        "total_tax": req.total_tax.fmt_money(),
        "total_incl": req.total_incl.fmt_money(),
        "price_warn": warn,
        "price_check": price_check,
        "price": price,
        "margins": margins,
    })))
}

/// 报价单改（仅草稿）。已审批/已转单的不能改 —— 报价是发出的承诺，
/// 客户要求改价请用「复制」另开新版本，原单留痕。
pub(super) async fn update_quotation(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Json(mut req): Json<findb::sales::Quotation>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    req.id = id;
    // 缺价补算 + 税快照：与新增共用同一个函数，免得两处走岔
    for l in req.lines.iter_mut() {
        let _ = fill_line_from_price_list(db, &req.customer_code, l)?;
    }
    if req.round_to.is_zero() {
        req.round_to = fincore::Money::parse_or_zero("0.01");
    }
    let id = findb::sales::quo_update(db, &mut req, user.username())?;
    let mut margins = findb::sales::line_margin(db, &req.customer_code, req.period, &req.lines)?;
    mask_margins(&mut margins, user.user.can(Perm::CostOps));
    Ok(Json(serde_json::json!({
        "id": id,
        "no": req.no,
        "lines": req.lines,
        "line_count": req.lines.len(),
        "total_incl": req.total_incl.fmt_money(),
        "margins": margins,
    })))
}

/// 报价单删（仅草稿）。
pub(super) async fn delete_quotation(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    findb::sales::quo_delete(&user.db, id, user.username())?;
    Ok(Json(json!({ "ok": true })))
}

/// 报价单作废（draft / approved 可作废；已转订单不可作废）。
pub(super) async fn cancel_quotation(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let reason = body
        .as_ref()
        .and_then(|b| b.get("reason"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    findb::sales::quo_cancel(&user.db, id, &reason, user.username())?;
    Ok(Json(json!({ "ok": true })))
}

/// 报价单复制成新草稿（任意状态可复制，供改价另开新版本）。
pub(super) async fn copy_quotation(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let new_id = findb::sales::quo_copy(&user.db, id, user.username())?;
    Ok(Json(json!({ "ok": true, "id": new_id })))
}

/// 预览一行报价：规格 / 口径 / 工艺档 / 数量都交给价目表去挑，回单价和折算过程。
/// 和 `/api/price-rules/quote` 的区别：这里回来的单价已经摊成「每库存单位」，
/// 正好能填进报价单的「数量 × 单价」。
pub(super) async fn preview_quotation_price(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let get = |k: &str| q.get(k).map(|s| s.trim().to_string()).unwrap_or_default();
    let item = get("item");
    if item.is_empty() {
        return Err(AppError::bad_request("先选物料"));
    }
    let qty = parse_money_checked(&get("qty"))?;
    // 密度三级取：URL 里显式给的 → 物料档案记的 → 0（真按 kg/吨 报管材时
    // 会由 spec_why_failed 明确报「要填密度」，不会悄悄按钢价算）
    let density = if get("density").is_empty() {
        findb::processfee::item_density(db, &item).unwrap_or(fincore::Money::ZERO)
    } else {
        parse_money_checked(&get("density"))?
    };
    let p = findb::processfee::price_for_line(
        db,
        &item,
        &get("customer"),
        qty,
        &get("spec"),
        &get("calc_unit"),
        &get("process"),
        density,
    )?;
    Ok(Json(serde_json::json!(p)))
}

/// 单张报价单的逐行成本与毛利（编辑时打开就刷新一次，不必先保存）。
pub(super) async fn get_quo_margin(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let q = findb::sales::quo_get(db, id)?.ok_or_else(|| AppError::not_found("报价单不存在"))?;
    let mut margins = findb::sales::line_margin(db, &q.customer_code, q.period, &q.lines)?;
    mask_margins(&mut margins, user.user.can(Perm::CostOps));
    Ok(Json(serde_json::json!({
        "no": q.no,
        "customer_code": q.customer_code,
        "margins": margins,
    })))
}

/// 未保存的草稿行也能算毛利（前端边填边看）：行数据走 POST body。
pub(super) async fn preview_quo_margin(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let customer_code = body
        .get("customer_code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let period = body
        .get("period")
        .and_then(|v| v.as_i64())
        .and_then(|n| fincore::Period::from_ymm_checked(n as i32).ok())
        .unwrap_or_else(|| current_period(&state, &user));
    let lines: Vec<findb::sales::QuotationLine> =
        serde_json::from_value(body.get("lines").cloned().unwrap_or(serde_json::json!([])))
            .unwrap_or_default();
    let mut margins = findb::sales::line_margin(db, &customer_code, period, &lines)?;
    mask_margins(&mut margins, user.user.can(Perm::CostOps));
    Ok(Json(serde_json::json!({ "margins": margins })))
}

pub(super) async fn check_quotation_price(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let q = findb::sales::quo_get(db, id)?.ok_or_else(|| AppError::not_found("报价单不存在"))?;
    let check = findb::processfee::check_quote_price(
        db,
        &q.item_code,
        &q.customer_code,
        q.unit_price,
        q.qty,
    )?;
    Ok(Json(serde_json::json!({
        "no": q.no,
        "item_code": q.item_code,
        "item_name": q.item_name,
        "qty": q.qty.fmt_qty(),
        "unit_price": q.unit_price.fmt_money(),
        "check": check,
    })))
}

pub(super) async fn approve_quotation(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    // 工作流拦截：有已发布流程 → 先走节点链（Pending 只推进不批单；终态才执行原审批）
    match findb::workflow::intercept(db, findb::workflow::BIZ_QUOTATION, id, &user.user, true, "")?
    {
        findb::workflow::Gate::Pending { next } => {
            db.log(
                user.username(),
                "审批",
                "工作流节点",
                &format!("报价#{id} → {next}"),
            )?;
            return Ok(Json(json!({ "ok": true, "pending": next })));
        }
        findb::workflow::Gate::Final { approved: false } => {
            return Ok(Json(json!({ "ok": true, "rejected": true })));
        }
        _ => {}
    }
    findb::sales::quo_approve(db, id)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

pub(super) async fn add_so_shipment(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<ShipmentReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let period = if req.period > 0 {
        period_checked(req.period)?
    } else {
        current_period(&state, &user)
    };
    let date = if req.date.is_empty() {
        period.first_day()
    } else {
        NaiveDate::parse_from_str(&req.date, "%Y-%m-%d").unwrap_or_else(|_| period.first_day())
    };
    let qty = parse_money_checked(&req.qty)?;
    if qty.is_negative() || qty.is_zero() {
        return Err(AppError::bad_request("发货数量必须为正数"));
    }
    // 对标金蝶：未确认订单不能出库（草稿/作废订单先确认）
    let so =
        findb::scm::so_get(db, req.so_id)?.ok_or_else(|| AppError::not_found("销售订单不存在"))?;
    if matches!(
        so.status,
        findb::scm::SoStatus::Draft | findb::scm::SoStatus::Cancelled
    ) {
        return Err(AppError::bad_request(
            "订单未确认，不能发货（请先「确认」订单）",
        ));
    }
    // 收入确认凭证 + 发货执行行 + 销售出库流水**同一事务**：
    // 早先拆成 so_income_voucher（自行提交）+ so_shipment_with_stock（另一个事务），
    // 第二步失败（仓库不存在等）时收入与应收已入账提交，却没有任何发货记录，
    // 留下无法自动撤销的孤儿凭证。
    let (id, ivid) = findb::sales::so_shipment_all(
        db,
        req.so_id,
        period,
        date,
        qty,
        &req.memo,
        &req.warehouse,
        user.username(),
    )?;
    findb::scm::so_progress_update(db, req.so_id)?;
    // 发货通知的占用已经在 so_shipment_all 的事务里做掉了（与出库同事务）。
    // 这里**不能**再调一次：那会把同一次出库重复认领给通知，qty_done 翻倍。
    Ok(Json(
        serde_json::json!({ "ok": true, "id": id, "voucher_id": ivid }),
    ))
}

pub(super) async fn add_so_return(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<ShipmentReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let period = if req.period > 0 {
        period_checked(req.period)?
    } else {
        current_period(&state, &user)
    };
    let date = if req.date.is_empty() {
        period.first_day()
    } else {
        NaiveDate::parse_from_str(&req.date, "%Y-%m-%d").unwrap_or_else(|_| period.first_day())
    };
    let qty = parse_money_checked(&req.qty)?;
    if qty.is_negative() || qty.is_zero() {
        return Err(AppError::bad_request("退货数量必须为正数"));
    }
    // 对标金蝶：未确认订单不能退货
    let so =
        findb::scm::so_get(db, req.so_id)?.ok_or_else(|| AppError::not_found("销售订单不存在"))?;
    if matches!(
        so.status,
        findb::scm::SoStatus::Draft | findb::scm::SoStatus::Cancelled
    ) {
        return Err(AppError::bad_request(
            "订单未确认，不能退货（请先「确认」订单）",
        ));
    }
    // 收入冲回凭证 + 退货执行行 + 回库流水**同一事务**。
    // 关键收益：超退校验现在在任何写入之前。旧写法先提交收入冲回凭证，
    // 再由 so_return_with_stock 报「退货数量超过净发货」——收入和应收已被冲掉，
    // 却没有退货单，用户只看到一个 400。
    let (id, ivid) = findb::sales::so_return_all(
        db,
        req.so_id,
        period,
        date,
        qty,
        &req.memo,
        &req.warehouse,
        user.username(),
    )?;
    findb::scm::so_progress_update(db, req.so_id)?;
    Ok(Json(
        serde_json::json!({ "ok": true, "id": id, "voucher_id": ivid }),
    ))
}

pub(super) async fn add_so_payment(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<SoPaymentReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherNew)?;
    let db = &user.db;
    let period = if req.period > 0 {
        period_checked(req.period)?
    } else {
        current_period(&state, &user)
    };
    let date = if req.date.is_empty() {
        period.first_day()
    } else {
        NaiveDate::parse_from_str(&req.date, "%Y-%m-%d").unwrap_or_else(|_| period.first_day())
    };
    let amount = parse_money_checked(&req.amount)?;
    // 对标金蝶：收款动作即出台账凭证并按客户自动核销（默认资金账户取账套配置）
    let so =
        findb::scm::so_get(db, req.so_id)?.ok_or_else(|| AppError::not_found("销售订单不存在"))?;
    // 审核流：先落草稿收付款单（凭证由审核人审核时同事务生成并自动核销）
    //
    // 写入顺序与 add_po_payment 刻意一致：依赖数据（收款流水）先落，草稿收付款单最后建。
    // findb 没有 so_payment_add / receipt_create 的 `_in(tx,…)` 变体，三步无法共事务，
    // 只能靠顺序收敛失败面——建单在前时，建流水失败会留下可被审核并生成付款凭证的孤立草稿单。
    // 残留的非原子性：建单成功后勾稽建边失败，仅缺一条勾稽边，业务数据仍自洽。
    let id = findb::sales::so_payment_add(db, req.so_id, period, date, amount, &req.memo)?;
    let doc_id = findb::receipt::receipt_create(
        db,
        "receipt",
        date,
        "",
        &so.customer_code,
        "",
        "",
        fincore::Money::ZERO,
        amount,
        &req.memo,
        user.username(),
    )?;
    // 票↔款勾稽：本订单已下推的销项发票与本次收付款单自动建边
    findb::docflow::link_receipt_to_src_invoice(db, "so", req.so_id, doc_id)?;
    // 审计日志失败不得把已提交的收款变成 500：客户端重试会重复入账
    if let Err(e) = db.log(
        user.username(),
        "销售",
        "销售收款登记",
        &format!(
            "#{} {} 收款单 #{doc_id}（待审核）",
            req.so_id,
            amount.fmt_money()
        ),
    ) {
        error!(doc_id, error = %e, "写操作日志失败（销售收款登记）");
    }
    Ok(Json(
        json!({ "ok": true, "id": id, "doc_id": doc_id, "status": "draft" }),
    ))
}

/// 销售订单套打 HTML：`ids` 逗号分隔（缺省 = 期间内全部）；`fields` 选字段；`pack=0` 一单一页
pub(super) async fn print_so_form(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let company = user.company.clone();
    let ids = print_ids(&q);
    let mut orders = Vec::new();
    if ids.is_empty() {
        let period = q
            .get("period")
            .and_then(|s| parse_period(s))
            .unwrap_or_else(|| current_period(&state, &user));
        for o in findb::scm::so_list(db, period, None)? {
            orders.push(so_to_print(o));
        }
    } else {
        for id in ids {
            let o = findb::scm::so_get(db, id)?
                .ok_or_else(|| AppError::bad_request(format!("销售订单 #{id} 不存在")))?;
            orders.push(so_to_print(o));
        }
    }
    if orders.is_empty() {
        return Err(AppError::bad_request("没有可打印的订单"));
    }
    let mut f = doc_fields_from_q(&q);
    // 字段级价格权限：无「价格查看」者，套打强制裁掉价格类列（单价/税率/金额/税额/合计）
    if !user.user.can(Perm::PriceView) {
        f.col_price = false;
        f.col_rate = false;
        f.col_amount = false;
        f.col_tax = false;
        f.totals = false;
    }
    let html = findb::printform::order_forms_sized_html(
        &company,
        &orders,
        &f,
        &doc_size_from_q(&q),
        q.get("auto").map(|s| s.as_str() == "1").unwrap_or(false),
        &db.options().print,
    );
    Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response())
}

/// 报价单套打：单号 → 一张报价单（单行），备注里带上「规格/折合/工艺」的折算说明。
pub(super) async fn print_quotation_form(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let company = user.company.clone();
    let ids = print_ids(&q);
    let mut quotes = Vec::new();
    if ids.is_empty() {
        let period = q
            .get("period")
            .and_then(|s| parse_period(s))
            .unwrap_or_else(|| current_period(&state, &user));
        for o in findb::sales::quo_list(db, period)? {
            quotes.push(quo_to_print(o));
        }
    } else {
        for id in ids {
            let o = findb::sales::quo_get(db, id)?
                .ok_or_else(|| AppError::bad_request(format!("报价单 #{id} 不存在")))?;
            quotes.push(quo_to_print(o));
        }
    }
    if quotes.is_empty() {
        return Err(AppError::bad_request("没有可打印的报价单"));
    }
    let mut f = doc_fields_from_q(&q);
    // v62 起报价单带税：明细里真有税额（total_tax > 0）就默认把税率/税额两列打出来，
    // 否则（历史不含税单）保持关掉，免得满纸 0% / 0.00。
    // 调用方也可显式 `tax=1` / `tax=0` 强制开/关这两列。
    if !q.contains_key("fields") {
        let has_tax = quotes.iter().any(|o| !o.tax_total.is_zero());
        let want = q.get("tax").map(|s| s.as_str() == "1").unwrap_or(has_tax);
        f.col_rate = want;
        f.col_tax = want;
        f.col_memo = quotes
            .iter()
            .any(|o| o.rows.iter().any(|r| !r.memo.trim().is_empty()));
        // 报价单是对外承诺：账套里填了固定条款（付款方式/交期/质保）就默认印上。
        // 别再让人每张手打一遍 —— 手打的结果一定是「这张有、那张漏」。
        // 账套没填条款时 `terms` 开关照样能开着，渲染侧什么都不印（不留空框）。
        f.terms = q.get("terms").map(|s| s.as_str() == "1").unwrap_or(true);
    }
    // 字段级价格权限：无「价格查看」者，套打强制裁掉价格类列
    if !user.user.can(Perm::PriceView) {
        f.col_price = false;
        f.col_rate = false;
        f.col_amount = false;
        f.col_tax = false;
        f.totals = false;
    }
    let html = findb::printform::order_forms_sized_html(
        &company,
        &quotes,
        &f,
        &doc_size_from_q(&q),
        q.get("auto").map(|s| s.as_str() == "1").unwrap_or(false),
        &db.options().print,
    );
    Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response())
}

/// 报价单转销售订单（approved → converted）：逐行带税（v1.8.132 起）。
///
/// 低于成本 / 低于该客户历史最低价的报价**要二次确认**：这类单转成订单就是
/// 白干甚至倒贴，业务员多半是算错或让价没走审批。只拦一次、不封死路径 ——
/// 客户真要放价，带上 `force=1` 再发就是（理由仍会写进操作日志）。
pub(super) async fn convert_quotation(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
    body: Option<Json<serde_json::Value>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    // force 认三种写法：true / 1 / "1"。
    // 只认布尔会踩到一个很现实的坑：前端 `postJson(..., { force: 1 })` 发出去是**数字**
    // 1（不是 true），strict `as_bool()` 直接返回 None → 用户点了「仍然转单」还是被拦，
    // 而且第二次报错和第一次一模一样，看起来像按钮坏了。
    let force = body
        .as_ref()
        .and_then(|b| b.get("force"))
        .map(|v| match v {
            serde_json::Value::Bool(b) => *b,
            serde_json::Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            serde_json::Value::String(s) => s == "1" || s.eq_ignore_ascii_case("true"),
            _ => false,
        })
        .unwrap_or(false);
    if !force {
        if let Some(q) = findb::sales::quo_get(db, id)? {
            let margins = findb::sales::line_margin(db, &q.customer_code, q.period, &q.lines)?;
            let bad: Vec<String> = margins
                .iter()
                .filter(|m| m.below_cost || m.below_history)
                .map(|m| {
                    let name = if m.item_name.trim().is_empty() {
                        m.item_code.as_str()
                    } else {
                        m.item_name.as_str()
                    };
                    let mut why: Vec<String> = Vec::new();
                    if m.below_cost {
                        why.push(format!(
                            "低于成本 {}（报价 {}，亏 {}）",
                            m.cost.fmt_money(),
                            m.price.fmt_money(),
                            m.margin.abs().fmt_money()
                        ));
                    }
                    if m.below_history {
                        why.push(format!(
                            "低于历史最低 {}（报价 {}）",
                            m.min_price.fmt_money(),
                            m.price.fmt_money()
                        ));
                    }
                    format!("【{}】{}", name, why.join("，"))
                })
                .collect();
            if !bad.is_empty() {
                return Err(AppError::bad_request(format!(
                    "这张报价有 {} 行亏本或低于历史最低，确认要转到订单吗？\n{}\n\n确实要放价的，带 force=1 再提交一次。",
                    bad.len(),
                    bad.join("\n")
                )));
            }
        }
    }
    let so_id = findb::sales::quo_to_order(db, id, user.username())?;
    db.log(
        user.username(),
        "销售",
        "报价转订单",
        &format!("报价 #{id} → 销售订单 #{so_id}"),
    )?;
    Ok(Json(json!({ "ok": true, "so_id": so_id })))
}

// 状态机本身在 findb：scm::so_transition_ok / po_transition_ok 由
// so_set_status / po_set_status 强制，草稿 → 已完成这类跳变由 findb 拒（FinError::state
// → 400）。这里不再复制一份流转表——两份图必然漂移，且 HTTP 层无从得知 findb 何时调整。

pub(super) async fn list_so(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let period = q
        .get("period")
        .and_then(|s| parse_period(s))
        .unwrap_or_else(|| current_period(&state, &user));
    let mut rows = findb::scm::so_list(db, period, None)?;
    // 字段级价格权限：无「价格查看」——列表中单价/税额/金额服务端置零（数量保留）
    if !user.user.can(Perm::PriceView) {
        for o in &mut rows {
            o.total_amount = Money::ZERO;
            o.total_tax = Money::ZERO;
            for l in &mut o.lines {
                l.unit_price = Money::ZERO;
                l.tax_rate = Money::ZERO;
                l.amount = Money::ZERO;
                l.tax_amount = Money::ZERO;
            }
        }
    }
    Ok(Json(json!({ "rows": rows })))
}

/// 谁还欠我钱：未结清销售订单，按未收金额从大到小（跨期间）。
pub(super) async fn get_so_receivable(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let mut rows = findb::sales::so_receivable(db)?;
    if !user.user.can(Perm::PriceView) {
        for r in &mut rows {
            r.total_amount = Money::ZERO;
            r.collected = Money::ZERO;
            r.balance = Money::ZERO;
        }
    }
    let outstanding: Money = rows.iter().fold(Money::ZERO, |acc, r| {
        if r.balance.is_positive() {
            acc + r.balance
        } else {
            acc
        }
    });
    let overdue_count = rows.iter().filter(|r| r.overdue_days > 0).count();
    let overdue_90_count = rows.iter().filter(|r| r.overdue_days > 90).count();
    Ok(Json(json!({
        "rows": rows,
        "outstanding": outstanding,
        "count": rows.len(),
        "overdue_count": overdue_count,
        "overdue_90_count": overdue_90_count,
    })))
}

/// 发货通知（订单确认后）：仓库备货指令，出库后自动完成最早一条待发通知
pub(super) async fn create_notice(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Json(req): Json<NoticeReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let date = if req.date.trim().is_empty() {
        chrono::Local::now().date_naive()
    } else {
        NaiveDate::parse_from_str(req.date.trim(), "%Y-%m-%d")
            .map_err(|_| AppError::bad_request("日期格式应为 YYYY-MM-DD"))?
    };
    let qty = parse_money_checked(&req.qty)?;
    let nid = findb::sales::notice_create(db, id, qty, date, &req.memo, user.username())?;
    db.log(
        user.username(),
        "销售",
        "发货通知",
        &format!("SO#{id} ×{} 通知#{nid}", qty.fmt_qty()),
    )?;
    Ok(Json(json!({ "ok": true, "id": nid })))
}

/// 待发/历史发货通知列表
pub(super) async fn list_notices(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    Ok(Json(json!({ "rows": findb::sales::notice_list(db)? })))
}

/// 保存销售订单：服务端计算行金额（数量×单价）与税额（金额×税率）；
/// 非草稿状态保存时 so_save 内做客户信用检查（对标金蝶卡控）。
pub(super) async fn save_so(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<SoInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let period = if req.period > 0 {
        period_checked(req.period)?
    } else {
        current_period(&state, &user)
    };
    let code = req.customer_code.trim();
    if code.is_empty() {
        return Err(AppError::bad_request("客户编码必填"));
    }
    // 客户不在档案里 → **建单照常，但必须说出来**。
    //
    // 以前完全不查：`customer_code: "GHOST"` 建单直接 200 落库，这张单永远
    // 收不到钱（没有档案就没有信用额度、没有账龄，对账时查无此人），而报表上
    // 它和真实客户长得一模一样，谁也不知道错了。
    //
    // 但**不能硬拦**：现实里「先开个单、档案回头补」确实存在（尤其老账套刚
    // 上线、客户档案还没导全），拦死会让人去改数据库，比不拦更危险。而且
    // 「编码不在档案里」也可能只是编码写错一位。所以：放行 + 明确告警，
    // 让错误浮到界面上，由人决定是补档案还是改编码。
    let customer_unknown = findb::auxs::get(db, fincore::AuxKind::Customer, code)?.is_none();
    let name = if req.customer_name.trim().is_empty() {
        code.to_string()
    } else {
        req.customer_name.trim().to_string()
    };
    let mut so = findb::scm::SalesOrder::new(
        period,
        order_date(&req.date, period),
        code,
        &name,
        user.username(),
    );
    so.id = req.id;
    so.memo = req.memo;
    so.status = so_status_parse(&req.status)?;
    // 字段级价格权限：无「价格修改」者——已有行保留原单价/税率，新行置零（数量照常可改）
    let price_ok = user.user.can(Perm::PriceEdit);
    let mut old_price: std::collections::HashMap<String, (Money, Money)> =
        std::collections::HashMap::new();
    if so.id > 0 {
        let old =
            findb::scm::so_get(db, so.id)?.ok_or_else(|| AppError::not_found("销售订单不存在"))?;
        so.no = old.no;
        so.shipped_amount = old.shipped_amount;
        for l in &old.lines {
            old_price.insert(l.item_code.clone(), (l.unit_price, l.tax_rate));
        }
    } else {
        so.no = findb::scm::so_next_no(db, period)?;
    }
    for l in &req.lines {
        if l.item_code.trim().is_empty() {
            continue;
        }
        let qty = parse_money_checked(&l.qty_ordered)?;
        let mut price = parse_money_checked(&l.unit_price)?;
        let mut rate = if l.tax_rate.trim().is_empty() {
            Money::ZERO
        } else {
            parse_money_checked(&l.tax_rate)?
        };
        if !price_ok {
            match old_price.get(l.item_code.trim()) {
                Some((op, orate)) => {
                    price = *op;
                    rate = *orate;
                }
                None => {
                    price = Money::ZERO;
                    rate = Money::ZERO;
                }
            }
        }
        let amount = (qty * price).round2();
        let tax = (amount * rate).round2();
        so.lines.push(findb::scm::SoLine {
            id: 0,
            so_id: 0,
            item_code: l.item_code.trim().to_string(),
            item_name: if l.item_name.trim().is_empty() {
                l.item_code.trim().to_string()
            } else {
                l.item_name.trim().to_string()
            },
            qty_ordered: qty,
            qty_shipped: if l.qty_shipped.trim().is_empty() {
                Money::ZERO
            } else {
                parse_money_checked(&l.qty_shipped)?
            },
            unit_price: price,
            tax_rate: rate,
            amount,
            tax_amount: tax,
            memo: l.memo.clone(),
        });
    }
    if so.lines.is_empty() {
        return Err(AppError::bad_request("订单至少一行明细"));
    }
    let id = findb::scm::so_save(db, &mut so)?;
    db.log(
        user.username(),
        "销售",
        "保存销售订单",
        &format!(
            "#{} {} {} 不含税 {}",
            id,
            so.no,
            code,
            so.total_amount.fmt_money()
        ),
    )?;
    Ok(Json(json!({
        "ok": true,
        "id": id,
        "total_amount": so.total_amount,
        "total_tax": so.total_tax,
        // 客户不在档案里时明确回报，前端弹警告；不要让「查无此人」的订单
        // 悄悄躺在账里等到对账才发现
        "customer_unknown": customer_unknown,
        "warnings": if customer_unknown {
            vec![format!(
                "客户 {} 不在客户档案里：这张单没有信用额度、也不进账龄，收付款对账时查不到人。请到「客户档案」补一个",
                code
            )]
        } else {
            Vec::<String>::new()
        }
    })))
}

pub(super) async fn transition_so(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Json(req): Json<OrderTransitionReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let to = so_status_parse(&req.status)?;
    // 工作流拦截：**只在「确认」这一个动作上**拦。
    // 「确认」是订单的审批动作（签出即对外承诺）；partialShip / completed /
    // cancelled 是确认之后的执行动作，再走一遍审批链等于让仓库收货要财务再批一次。
    if to == findb::scm::SoStatus::Confirmed {
        match workflow_gate(db, &user, findb::workflow::BIZ_SALES_ORDER, id, "销售订单")? {
            WfGate::Pending(next) => return Ok(Json(json!({ "ok": true, "pending": next }))),
            WfGate::Rejected => return Ok(Json(json!({ "ok": true, "rejected": true }))),
            WfGate::Continue => {}
        }
    }
    // 状态机由 findb 的 so_set_status 把关（非法跳变 → 400）
    findb::scm::so_set_status(db, id, to)?;
    // 状态已提交：日志失败不得把请求打成 500，否则客户端重试会重复流转
    if let Err(e) = db.log(
        user.username(),
        "销售",
        "销售订单状态",
        &format!("#{} → {}", id, to.label()),
    ) {
        error!(id, error = %e, "写操作日志失败（销售订单状态）");
    }
    Ok(Json(json!({ "ok": true, "status": to.label() })))
}

pub(super) async fn delete_so(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    findb::scm::so_delete(db, id)?;
    db.log(user.username(), "销售", "删除销售订单", &format!("#{id}"))?;
    Ok(Json(json!({ "ok": true })))
}

pub(super) async fn get_credit_check(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let customer = q.get("customer").cloned().unwrap_or_default();
    let (receivable, limit, over) =
        findb::sales::credit_check(db, &customer, current_period(&state, &user))?;
    Ok(Json(serde_json::json!({
        "receivable": receivable.fmt_money(),
        "limit": limit.fmt_money(),
        "over": over,
    })))
}

/// 某客户某物料的历史成交参考价（上次成交价 + 历史最低价），报价单/订单开单带出。
pub(super) async fn get_item_price_history(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::OrderOps)?;
    let db = &user.db;
    let customer = q.get("customer").cloned().unwrap_or_default();
    let item = q.get("item").cloned().unwrap_or_default();
    let found = findb::sales::customer_item_price_history(db, &customer, &item)?;
    Ok(Json(match found {
        Some((last, min)) => serde_json::json!({
            "found": true,
            "last_price": last.fmt_money(),
            "min_price": min.fmt_money(),
        }),
        None => serde_json::json!({ "found": false }),
    }))
}

pub(super) async fn get_so_track(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let rows = findb::sales::so_execution_track(db, current_period(&state, &user))?;
    Ok(Json(serde_json::json!({ "rows": rows })))
}

pub(super) async fn get_sales_stats(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let rows = findb::sales::sales_stats(db, current_period(&state, &user))?;
    Ok(Json(serde_json::json!({ "rows": rows })))
}

/// 通知中心：待办（按岗位实时聚合）+ 动态（审计日志按可见性过滤：AuditLog 权看全量，
/// 否则只看自己的操作）+ 未读计数。since=上次已读水位（前端 localStorage 存服务端 now，
/// 同格式同钟保证字典序=时间序）；缺省=今天内未读。
pub(super) async fn get_notices(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let cur = current_period(&state, &user);
    let todos = findb::workbench::collect_todos(db, &user.user, cur)?;
    let see_all = user.can(Perm::AuditLog);
    let me = user.username().to_string();
    let events = db
        .recent_logs(50)?
        .into_iter()
        .filter(|l| see_all || l.user == me)
        .collect::<Vec<_>>();
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let since = q.get("since").cloned().filter(|s| !s.is_empty());
    let today = now.get(..10).unwrap_or("").to_string();
    // 未读判定只有一处定义：水位之后（缺省=今天内）。
    // 以前前端给每条事件都画未读点、再用 inline style 遮——重渲染就露回来了，
    // 所以「全部已读」看着像没生效。未读必须由服务端按水位判定并逐条下发。
    let is_unread = |ts: &str| -> bool {
        match &since {
            Some(s) => ts > s.as_str(),
            None => ts.starts_with(&today),
        }
    };
    let unread_events = events.iter().filter(|l| is_unread(&l.ts)).count();
    let ev: Vec<serde_json::Value> = events
        .iter()
        .map(|l| {
            json!({
                "id": l.id,
                "ts": l.ts,
                "user": l.user,
                "module": l.module,
                "action": l.action,
                "detail": l.detail,
                "unread": is_unread(&l.ts),
            })
        })
        .collect();
    Ok(Json(json!({
        "todos": todos,
        "events": ev,
        "unread_events": unread_events,
        "todo_count": todos.iter().filter(|t| t.count > 0).count(),
        "now": now,
    })))
}

pub(super) async fn update_invoice(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
    Json(req): Json<InvoiceReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherEdit)?;
    let db = &user.db;
    // 归属校验 + 保留服务端字段：普通用户不能改他人发票，
    // 且表单未提交的 attach_id/created_by/status 不能被覆盖清零
    let existing =
        findb::invoices::get(db, id)?.ok_or_else(|| AppError::not_found("发票不存在"))?;
    if existing.created_by != user.username() && !user.user.is_admin() {
        return Err(AppError::forbidden("无权修改他人录入的发票"));
    }
    let mut inv = invoice_from_req(&req)?;
    inv.id = id;
    inv.attach_id = existing.attach_id;
    inv.created_by = existing.created_by.clone();
    inv.created_at = existing.created_at.clone();
    // 识别留痕属于「这张票打哪来的」的元数据，编辑表单不填它 —— 表单里空着
    // 就用库里已有的，避免用户改一下摘要就把「识别通道/原文」洗掉了。
    if inv.parse.channel.is_empty() {
        inv.parse = existing.parse.clone();
    }
    if inv.status != existing.status {
        // 状态变更走专用接口（带状态机校验），此处不接受表单覆盖
        inv.status = existing.status.clone();
    }
    findb::invoices::update(db, &inv)?;
    db.log(user.username(), "发票", "更新", &format!("#{id}"))?;
    Ok(Json(json!({ "ok": true })))
}

pub(super) async fn delete_invoice(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherDelete)?;
    let db = &user.db;
    let existing =
        findb::invoices::get(db, id)?.ok_or_else(|| AppError::not_found("发票不存在"))?;
    if existing.created_by != user.username() && !user.user.is_admin() {
        return Err(AppError::forbidden("无权删除他人录入的发票"));
    }
    findb::invoices::delete(db, id)?;
    db.log(user.username(), "发票", "删除", &format!("#{id}"))?;
    Ok(Json(json!({ "ok": true })))
}

/// 某张发票的附件清单
pub(super) async fn list_invoice_attachments(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::FinReport)?;
    let db = &user.db;
    // 发票在不在先确认：不存在的发票返回空清单，界面上看起来像「还没传」，
    // 用户会一直传，其实是单号错了。
    findb::invoices::get(db, id)?.ok_or_else(|| AppError::not_found("发票不存在"))?;
    let list: Vec<serde_json::Value> = findb::attach::list_invoice(db, id)?
        .iter()
        .map(attachment_json)
        .collect();
    Ok(Json(json!(list)))
}

/// 给发票上传原件（电子发票 PDF / 扫描件 / 抵扣联照片）
pub(super) async fn upload_invoice_attachment(
    State(_state): State<Arc<WebState>>,
    Path(id): Path<i64>,
    user: CurrentUser,
    mut multipart: axum::extract::Multipart,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherEdit)?;
    // `&findb::Db` 不能跨 await 持有（!Sync），先在块内把发票号取出来
    let number = {
        let db = &user.db;
        findb::invoices::get(db, id)?
            .ok_or_else(|| AppError::not_found("发票不存在"))?
            .number
    };
    let mut name = String::new();
    let mut data: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::bad_request(format!("上传解析失败：{e}")))?
    {
        if field.name() == Some("file") {
            name = field.file_name().unwrap_or("attachment").to_string();
            let bytes = field
                .bytes()
                .await
                .map_err(|e| AppError::bad_request(format!("读取上传内容失败：{e}")))?;
            data = Some(bytes.to_vec());
            break;
        }
    }
    let data = data.ok_or_else(|| AppError::bad_request("缺少文件字段 file"))?;
    if data.is_empty() {
        return Err(AppError::bad_request("上传文件为空"));
    }
    if data.len() > findb::attach::MAX_FILE_SIZE {
        return Err(AppError::bad_request("文件超过 10MB 上限"));
    }
    let db = &user.db;
    let aid = findb::attach::add_invoice(db, id, &name, &data, user.username())?;
    db.log(
        user.username(),
        "发票",
        "上传附件",
        &format!("发票 {number} 附件#{aid} {name}"),
    )?;
    Ok(Json(json!({ "id": aid })))
}

pub(super) async fn get_tax_options(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::SysOption)?;
    let db = &user.db;
    Ok(Json(json!(findb::taxdecl::TaxOptions::load(db)?)))
}

pub(super) async fn save_tax_options(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Json(req): Json<findb::taxdecl::TaxOptions>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::SysOption)?;
    // 附加税率上限取 10%，不是 100%：教育费附加法定 3%、地方教育附加各省不超过 2%，
    // 10% 已经远高于任何合法情形，再高基本是「3% 误录成 30%」这类手误。
    // 不设上限的后果很直接：附加税费算成几十倍，申报表上一眼就是错的。
    const MAX_SURTAX_RATE: &str = "0.10";
    for (name, v) in [
        ("教育费附加", &req.edu_rate),
        ("地方教育附加", &req.local_edu_rate),
    ] {
        let m = fincore::Money::parse(v.trim())
            .map_err(|_| AppError::bad_request(format!("{name}税率无法解析：{v}")))?;
        if m.is_negative() {
            return Err(AppError::bad_request(format!("{name}税率不能为负：{v}")));
        }
        if m > fincore::Money::parse(MAX_SURTAX_RATE).unwrap() {
            return Err(AppError::bad_request(format!(
                "{name}税率应在 0（不征）到 {MAX_SURTAX_RATE}（10%）之间，收到：{v}"
            )));
        }
    }
    if !["general", "small"].contains(&req.taxpayer.as_str()) {
        return Err(AppError::bad_request(
            "纳税人身份只能是 general（一般纳税人）或 small（小规模纳税人）",
        ));
    }
    if !["city", "county", "other"].contains(&req.city_tax_zone.as_str()) {
        return Err(AppError::bad_request(
            "城建税适用地区只能是 city / county / other",
        ));
    }
    let db = &user.db;
    req.save(db)?;
    db.log(user.username(), "税务", "税务参数", "更新申报表参数")?;
    Ok(Json(json!({ "ok": true, "options": req })))
}

pub(super) async fn get_change_log(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let order_type = q.get("type").cloned().unwrap_or_else(|| "po".to_string());
    let order_id = q.get("id").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let rows = findb::scm2::change_log_list(db, &order_type, order_id)?;
    Ok(Json(serde_json::json!({ "rows": rows })))
}

pub(super) async fn get_tax_vat(
    State(state): State<Arc<WebState>>,
    user: CurrentUser,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let period = query_period(&state, &user, &q);
    let form = findb::taxdecl::vat_main_form(db, period)?;
    let opts = findb::taxdecl::TaxOptions::load(db)?;
    let company = db.options().company;
    let tax_no = db.options().tax_no;
    Ok(Json(json!({
        "form": form,
        "options": opts,
        "company": company,
        "tax_no": tax_no,
        // 「不代算」的项在 UI 上要能填回去（留痕，不参与计算）
        "manual_fields": ["上期留抵税额", "进项税额转出额", "附加税费减免", "留抵结转下期"],
    })))
}

// ===== 本域的请求/响应结构（从 handlers.rs 收进来，v1.8.59）=====

#[derive(Deserialize)]
pub(super) struct InvoiceFromPo {
    po_id: i64,
}

#[derive(Deserialize)]
pub(super) struct InvoiceFromSo {
    so_id: i64,
}

#[derive(Deserialize, Default)]
pub(super) struct InvoiceListQuery {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub keyword: String,
}

#[derive(Deserialize)]
pub(super) struct ShipmentReq {
    pub so_id: i64,
    #[serde(default)]
    pub period: i32,
    #[serde(default)]
    pub date: String,
    pub qty: String,
    #[serde(default)]
    pub memo: String,
    /// 仓库编码（留空 = 默认仓）
    #[serde(default)]
    pub warehouse: String,
}

#[derive(Deserialize)]
pub(super) struct SoPaymentReq {
    pub so_id: i64,
    #[serde(default)]
    pub period: i32,
    #[serde(default)]
    pub date: String,
    pub amount: String,
    #[serde(default)]
    pub memo: String,
}

#[derive(Deserialize)]
pub(super) struct SoInput {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    period: i32,
    #[serde(default)]
    date: String,
    #[serde(default)]
    customer_code: String,
    #[serde(default)]
    customer_name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    memo: String,
    #[serde(default)]
    lines: Vec<OrderLineInput>,
}

#[derive(Deserialize)]
pub(super) struct NoticeReq {
    qty: String,
    #[serde(default)]
    date: String,
    #[serde(default)]
    memo: String,
}
