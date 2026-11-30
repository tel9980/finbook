use super::*;

/// 附件的归属校验：挂凭证的看凭证归属，挂发票的看发票。
///
/// 一条附件只挂在凭证或发票之一（v64 起）。两个下载/删除入口都先过这里，
/// 否则「有报表权限」的人能靠附件 id 顺着枚举出别人账套里凭证的扫描件。
pub(super) fn attach_owner_label(
    user: &CurrentUser,
    a: &findb::attach::Attachment,
    deny: &str,
) -> Result<(String, String), AppError> {
    let db = &user.db;
    if let Some(vid) = a.voucher_id {
        let v =
            vouchers::get(db, vid)?.ok_or_else(|| AppError::NotFound("凭证不存在".to_string()))?;
        if !user.user.can_see_voucher(&v) {
            return Err(AppError::forbidden(deny.to_string()));
        }
        return Ok(("凭证".to_string(), v.voucher_no()));
    }
    if let Some(iid) = a.invoice_id {
        let inv = findb::invoices::get(db, iid)?
            .ok_or_else(|| AppError::NotFound("发票不存在".to_string()))?;
        return Ok(("发票".to_string(), inv.number.clone()));
    }
    // 两条 owner 都为空 = 数据坏了（迁移没跑或被手工改过）。宁可报错，
    // 也不要放行一个谁也说不清归属的文件。
    Err(AppError::forbidden(deny.to_string()))
}

pub(super) async fn download_attachment(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    user.require(Perm::Report)?;
    let db = &user.db;
    let a =
        findb::attach::get(db, id)?.ok_or_else(|| AppError::NotFound("附件不存在".to_string()))?;
    attach_owner_label(&user, &a, "无权查看该附件")?;
    let data = findb::attach::read(db, id)?;
    let ctype = match a.kind.to_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    };
    let encoded: String = a.name.bytes().map(|b| format!("%{b:02X}")).collect();
    let mut resp = data.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static(ctype),
    );
    if let Ok(v) = axum::http::HeaderValue::from_str(&format!(
        "inline; filename=\"{}\"; filename*=UTF-8''{}",
        a.name.replace('"', ""),
        encoded
    )) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

pub(super) async fn delete_attachment(
    State(_state): State<Arc<WebState>>,
    user: CurrentUser,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, AppError> {
    user.require(Perm::VoucherEdit)?;
    let db = &user.db;
    let a =
        findb::attach::get(db, id)?.ok_or_else(|| AppError::NotFound("附件不存在".to_string()))?;
    let (what, label) = attach_owner_label(&user, &a, "无权删除该附件")?;
    findb::attach::delete(db, id)?;
    db.log(
        user.username(),
        &what,
        "删除附件",
        &format!("{label} 附件#{id} {}", a.name),
    )?;
    Ok(Json(json!({ "ok": true })))
}
