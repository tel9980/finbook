//! 账套表结构
//!
//! 设计取舍：
//! - **金额一律存 TEXT**。SQLite 的 REAL 是 IEEE754 双精度，存钱会出精度事故；
//!   TEXT 存十进制字符串，配合 `Decimal` 解析，分毫不差。
//! - 凭证分录冗余了 `period` 字段，账簿汇总查询只需扫 `voucher_entry` 一张表，
//!   百万级数据量下也能在毫秒级出报表。
//! - 辅助核算维度数量不固定，用 `aux_key`（稳定排序串）+ `aux_json`（完整值）两个字段：
//!   前者用于 GROUP BY，后者用于还原展示。

use rusqlite::Connection;

use crate::DbError;

/// 当前 schema 版本
///
/// v1：核心闭环（科目 / 凭证 / 账簿 / 报表 / 期末）
/// v2：业务闭环与月度自动化（出纳对账 / 往来核销 / 固定资产 / 存货 / 工资 / 报销 /
///     预算 / 自动转账 / 期末调汇 / 附件 / 账户安全）
/// v3：自动转账补"对方科目"，支持计提类（来源科目只取数不转出）
/// v4：自定义报表独立建表（行 × 列 × 公式网格）
/// v5：账号设备绑定（user.device_id / device_name）
/// v6：供应链深化（采购订单 / 销售订单 / BOM / 生产订单）
/// v7：多栏账 / 工艺路线 / MRP / 预算多版本 / 审批流 / 报表附注 / 电子档案
/// v16：资金（票据 / 融资）+ 存货计价配置（全月一次 / 期末结价）
/// v17：用户权限逐项覆盖（user.deny_perms_json）
/// v34：凭证更正链（voucher.amends_id / amended_by / amend_reason）
/// v35：收货分行（po_receipt.item_code / warehouse）
/// v48：应收应付对账批次（arap_recon_batch / arap_recon_line）
/// v59：发票识别留痕（invoice.parse_* / raw_text / needs_review）+ 银行流水内容指纹
///     （bank_statement.statement_hash，重复导入同一段流水不再重复入账）
/// v60：科目明细期初查询的复合索引（voucher_entry(account_code, period)）；纯建索引不加列
/// v61：加工费报价的税率与取整（price_rule.tax_rate / tax_incl / round_mode / round_to）
/// v62：报价单多行明细（quotation_line 表）+ 单据级税与合计（quotation.total_*）、
///     有效期（valid_until）与取整（round_mode / round_to）
///
/// 抬版本号不是形式主义：`init` 的早退条件是
/// `version >= SCHEMA_VERSION && tables_complete`，而 `tables_complete`
/// **只核对表名、不核对列**。给老表加列时 `CREATE TABLE IF NOT EXISTS` 不生效，
/// 唯一出路就是让 `init` 走进迁移分支。漏了这一步：全新账套一切正常（DDL 里
/// 已含新列），只有**升级上来的旧账套**会在第一次用到新列时报 no such column。
pub const SCHEMA_VERSION: i64 = 66;

/// 建表语句
const DDL: &str = r#"
-- 账套元数据与参数
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- 会计科目
CREATE TABLE IF NOT EXISTS account (
    code        TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    category    TEXT NOT NULL,
    dir         TEXT NOT NULL,
    aux_mask    INTEGER NOT NULL DEFAULT 0,
    unit        TEXT,
    currency    TEXT,
    has_qty     INTEGER NOT NULL DEFAULT 0,
    is_cash     INTEGER NOT NULL DEFAULT 0,
    is_bank     INTEGER NOT NULL DEFAULT 0,
    cf_item     TEXT,
    bs_item     TEXT,
    pl_item     TEXT,
    disabled    INTEGER NOT NULL DEFAULT 0,
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_account_prefix ON account(code);

-- 辅助核算档案（客户/供应商/部门/职员/项目/存货/银行账户）
CREATE TABLE IF NOT EXISTS aux_entity (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL,
    code        TEXT NOT NULL,
    name        TEXT NOT NULL,
    parent_code TEXT,
    disabled    INTEGER NOT NULL DEFAULT 0,
    props_json  TEXT NOT NULL DEFAULT '{}',
    memo        TEXT NOT NULL DEFAULT '',
    UNIQUE(kind, code)
);
CREATE INDEX IF NOT EXISTS idx_aux_kind ON aux_entity(kind);

-- 期间状态（期末结账标记）
CREATE TABLE IF NOT EXISTS period_state (
    period    INTEGER PRIMARY KEY,
    closed    INTEGER NOT NULL DEFAULT 0,
    closed_at TEXT,
    closed_by TEXT
);

-- 期初余额
CREATE TABLE IF NOT EXISTS begin_balance (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    account_code TEXT NOT NULL,
    aux_key      TEXT NOT NULL DEFAULT '',
    aux_json     TEXT NOT NULL DEFAULT '{}',
    year_begin   TEXT NOT NULL DEFAULT '0',
    debit_accum  TEXT NOT NULL DEFAULT '0',
    credit_accum TEXT NOT NULL DEFAULT '0',
    qty_begin    TEXT,
    UNIQUE(account_code, aux_key)
);

-- 记账凭证
CREATE TABLE IF NOT EXISTS voucher (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    word        TEXT NOT NULL DEFAULT '记',
    no          INTEGER NOT NULL,
    attachments INTEGER NOT NULL DEFAULT 0,
    status      TEXT NOT NULL DEFAULT 'draft',
    prepared_by TEXT NOT NULL DEFAULT '',
    audited_by  TEXT,
    posted_by   TEXT,
    cashier     TEXT,
    source      TEXT NOT NULL DEFAULT 'manual',
    memo        TEXT NOT NULL DEFAULT '',
    -- 单据更正链（对标 ERPNext 的 Cancel → Amend）：已记账凭证不能改，
    -- 要改就作废原凭证 + 生成一张带链接的新凭证。原凭证标注「被谁更正」，
    -- 新凭证标注「更正自谁」+ 更正原因。
    --
    -- 刻意**不**放进 fincore 的 `Voucher` 结构：那是关联元数据、不是会计内容，
    -- 塞进去会波及全仓每一个 Voucher 构造点。
    amends_id      INTEGER NOT NULL DEFAULT 0,  -- 本凭证更正的是哪张（0=非更正凭证）
    amended_by     INTEGER NOT NULL DEFAULT 0,  -- 本凭证被哪张更正了（0=尚未被更正）
    amend_reason   TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT '',
    updated_at  TEXT NOT NULL DEFAULT '',
    UNIQUE(period, word, no)
);
CREATE INDEX IF NOT EXISTS idx_voucher_period ON voucher(period);
CREATE INDEX IF NOT EXISTS idx_voucher_date   ON voucher(date);
CREATE INDEX IF NOT EXISTS idx_voucher_status ON voucher(status);

-- 凭证分录
CREATE TABLE IF NOT EXISTS voucher_entry (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    voucher_id   INTEGER NOT NULL REFERENCES voucher(id) ON DELETE CASCADE,
    period       INTEGER NOT NULL,
    line         INTEGER NOT NULL,
    summary      TEXT NOT NULL DEFAULT '',
    account_code TEXT NOT NULL,
    aux_key      TEXT NOT NULL DEFAULT '',
    aux_json     TEXT NOT NULL DEFAULT '{}',
    debit        TEXT NOT NULL DEFAULT '0',
    credit       TEXT NOT NULL DEFAULT '0',
    qty          TEXT,
    price        TEXT,
    currency     TEXT,
    rate         TEXT,
    amount_for   TEXT,
    settle_type  TEXT,
    settle_no    TEXT,
    biz_date     TEXT,
    cf_item      TEXT
);
CREATE INDEX IF NOT EXISTS idx_entry_voucher ON voucher_entry(voucher_id);
CREATE INDEX IF NOT EXISTS idx_entry_account ON voucher_entry(account_code);
CREATE INDEX IF NOT EXISTS idx_entry_period  ON voucher_entry(period);
CREATE INDEX IF NOT EXISTS idx_entry_cf      ON voucher_entry(cf_item);
-- v60：科目明细「期初累计」专用。account_detail 的期初条件原先落在 JOIN 来的
-- voucher.period 上，命中单列 account_code 索引后要逐行回表取期间；本表 period
-- 是 voucher.period 的冗余副本（vouchers.rs 落库时同步写），改用复合索引后
-- 条件与索引同表同列，回表只发生在真正命中的行（3000 张凭证 12.94ms → 5.82ms）。
-- 两列都在建表 DDL 里，不依赖任何迁移新增列，故可以直接写在 DDL。
CREATE INDEX IF NOT EXISTS idx_entry_acct_period ON voucher_entry(account_code, period);

-- 用户
CREATE TABLE IF NOT EXISTS user (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    username      TEXT NOT NULL UNIQUE,
    display_name  TEXT NOT NULL DEFAULT '',
    password_hash TEXT NOT NULL DEFAULT '',
    role          TEXT NOT NULL DEFAULT 'accountant',
    disabled      INTEGER NOT NULL DEFAULT 0,
    extra_perms   TEXT NOT NULL DEFAULT '[]',
    memo          TEXT NOT NULL DEFAULT '',
    roles_json    TEXT NOT NULL DEFAULT '[]'
);

-- 操作日志
CREATE TABLE IF NOT EXISTS audit_log (
    id     INTEGER PRIMARY KEY AUTOINCREMENT,
    ts     TEXT NOT NULL,
    user   TEXT NOT NULL DEFAULT '',
    module TEXT NOT NULL DEFAULT '',
    action TEXT NOT NULL DEFAULT '',
    detail TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_log_ts ON audit_log(ts);

-- 现金流量项目
CREATE TABLE IF NOT EXISTS cash_flow_item (
    code     TEXT PRIMARY KEY,
    name     TEXT NOT NULL,
    grp      TEXT NOT NULL,
    dir      TEXT NOT NULL,
    disabled INTEGER NOT NULL DEFAULT 0
);

-- 自定义报表模板
CREATE TABLE IF NOT EXISTS report_def (
    key         TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    columns_json TEXT NOT NULL,
    lines_json  TEXT NOT NULL
);

-- 常用摘要
CREATE TABLE IF NOT EXISTS summary (
    text       TEXT PRIMARY KEY,
    use_count  INTEGER NOT NULL DEFAULT 0
);

-- 结算方式
CREATE TABLE IF NOT EXISTS settle_type (
    name TEXT PRIMARY KEY,
    sort INTEGER NOT NULL DEFAULT 0
);

-- 常用凭证模板
CREATE TABLE IF NOT EXISTS voucher_template (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    name     TEXT NOT NULL,
    memo     TEXT NOT NULL DEFAULT '',
    entries_json TEXT NOT NULL DEFAULT '[]',
    -- v2 扩展：周期性自动生成（null/'' 表示仅作为手工调用的模板）
    freq        TEXT NOT NULL DEFAULT '',          -- monthly / quarterly / yearly
    start_period INTEGER NOT NULL DEFAULT 0,
    end_period   INTEGER NOT NULL DEFAULT 0,
    last_period  INTEGER NOT NULL DEFAULT 0,
    active      INTEGER NOT NULL DEFAULT 0
);

-- ===========================================================================
-- v2：业务闭环与月度自动化
-- ===========================================================================

-- 凭证附件（扫描件 / 电子发票 / 合同）
CREATE TABLE IF NOT EXISTS attachment (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    -- v64 之前只给凭证挂附件，voucher_id 是 NOT NULL 的；发票也要挂附件，
    -- 于是它变成可空，并加了 invoice_id —— 两条 owner 列最多有一条非空。
    voucher_id  INTEGER REFERENCES voucher(id) ON DELETE CASCADE,
    invoice_id  INTEGER REFERENCES invoice(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL DEFAULT '',   -- 扩展名或 MIME 简写
    size        INTEGER NOT NULL DEFAULT 0,
    sha256      TEXT NOT NULL DEFAULT '',
    -- 小文件直接内联存 SQLite，大文件落同目录 .attachments/ 只存相对路径
    inline      INTEGER NOT NULL DEFAULT 1,
    data        BLOB,
    path        TEXT,
    added_by    TEXT NOT NULL DEFAULT '',
    added_at    TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_attach_voucher ON attachment(voucher_id);

-- 银行对账单（出纳模块）
CREATE TABLE IF NOT EXISTS bank_statement (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    period      INTEGER NOT NULL,
    account_code TEXT NOT NULL,      -- 对应的银行存款科目
    biz_date    TEXT NOT NULL,
    summary     TEXT NOT NULL DEFAULT '',
    settle_no   TEXT NOT NULL DEFAULT '',
    debit       TEXT NOT NULL DEFAULT '0',   -- 银行口径：进账
    credit      TEXT NOT NULL DEFAULT '0',   -- 银行口径：支出
    balance     TEXT NOT NULL DEFAULT '0',   -- 对账单上的余额
    -- 勾对上的凭证分录 id。分录被重写/删除时自动置空，避免留下悬空勾对
    entry_id    INTEGER REFERENCES voucher_entry(id) ON DELETE SET NULL,
    matched_at  TEXT,
    matched_by  TEXT,
    -- v59：行内容指纹（sha256，取「科目|日期|摘要|结算号|借方|贷方」）。
    -- 银行导出的流水常带重叠区间，同一段重复导入不应重复入账；比对指纹比
    -- 逐字段比日期/摘要可靠（同一笔业务的摘要措辞常被银行微调）。
    statement_hash TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_stmt_period ON bank_statement(period, account_code);
CREATE INDEX IF NOT EXISTS idx_stmt_entry  ON bank_statement(entry_id);

-- 往来核销记录
CREATE TABLE IF NOT EXISTS settle_record (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    period       INTEGER NOT NULL,
    account_code TEXT NOT NULL,
    aux_key      TEXT NOT NULL DEFAULT '',
    -- 被核销/核销方分录；分录被重写或删除时核销记录随之级联删除，
    -- 否则会留下指向已删分录的"幽灵核销"，让往来重新显示未核销
    from_entry   INTEGER NOT NULL REFERENCES voucher_entry(id) ON DELETE CASCADE,
    to_entry     INTEGER NOT NULL REFERENCES voucher_entry(id) ON DELETE CASCADE,
    amount       TEXT NOT NULL,      -- 本次核销金额（正数）
    settled_by   TEXT NOT NULL DEFAULT '',
    settled_at   TEXT NOT NULL DEFAULT '',
    UNIQUE(from_entry, to_entry)
);
CREATE INDEX IF NOT EXISTS idx_settle_entry ON settle_record(from_entry, to_entry);

-- 期初明细的核销记录（v58）：往来期初明细（arap_opening）是台账行，没有凭证分录，
-- 塞进 settle_record 会违反 from_entry 的外键，所以单开一张表。
-- 口径与 settle_record 对齐：opening_id 是「被核销方」（期初欠款单），
-- to_entry 是「核销方」（收款/付款分录）。金额在库里是 TEXT，Rust 侧定点累加。
CREATE TABLE IF NOT EXISTS opening_settle (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    period       INTEGER NOT NULL,
    account_code TEXT NOT NULL,
    aux_key      TEXT NOT NULL DEFAULT '',
    opening_id   INTEGER NOT NULL REFERENCES arap_opening(id) ON DELETE CASCADE,
    to_entry     INTEGER NOT NULL REFERENCES voucher_entry(id) ON DELETE CASCADE,
    amount       TEXT NOT NULL,
    settled_by   TEXT NOT NULL DEFAULT '',
    settled_at   TEXT NOT NULL DEFAULT '',
    UNIQUE(opening_id, to_entry)
);
CREATE INDEX IF NOT EXISTS idx_opening_settle_entry ON opening_settle(to_entry);

-- 固定资产卡片
CREATE TABLE IF NOT EXISTS fixed_asset (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    code          TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    category      TEXT NOT NULL DEFAULT '',
    spec          TEXT NOT NULL DEFAULT '',
    dept          TEXT NOT NULL DEFAULT '',      -- 使用部门（辅助档案 code）
    asset_account TEXT NOT NULL DEFAULT '1601',  -- 资产科目
    dep_account   TEXT NOT NULL DEFAULT '1602',  -- 累计折旧科目
    expense_account TEXT NOT NULL DEFAULT '6602',-- 折旧费用科目
    original_value TEXT NOT NULL DEFAULT '0',    -- 原值
    residual_rate  TEXT NOT NULL DEFAULT '0.05', -- 残值率
    life_months    INTEGER NOT NULL DEFAULT 60,  -- 预计使用月数
    method         TEXT NOT NULL DEFAULT 'straight', -- straight / ddb / sum_of_years / one_time / fifty_fifty
    start_period   INTEGER NOT NULL,             -- 开始计提期间
    disposed_period INTEGER,                     -- 清理期间
    dispose_amount TEXT,
    status         TEXT NOT NULL DEFAULT 'in_use', -- in_use / idle / disposed
    voucher_id     INTEGER,                      -- 入账凭证
    memo           TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_asset_status ON fixed_asset(status);

-- 折旧明细（每月一条）
CREATE TABLE IF NOT EXISTS asset_depreciation (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    asset_id   INTEGER NOT NULL REFERENCES fixed_asset(id) ON DELETE CASCADE,
    period     INTEGER NOT NULL,
    amount     TEXT NOT NULL,          -- 本期折旧额
    accum      TEXT NOT NULL,          -- 期末累计折旧
    net_value  TEXT NOT NULL,          -- 期末净值
    voucher_id INTEGER,                -- 生成的折旧凭证
    UNIQUE(asset_id, period)
);
CREATE INDEX IF NOT EXISTS idx_dep_period ON asset_depreciation(period);

-- ===========================================================================
-- v13：资产盘点 / 附属设备 / 减值
-- ===========================================================================

-- 资产盘点单
CREATE TABLE IF NOT EXISTS asset_count (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL UNIQUE,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    status      TEXT NOT NULL DEFAULT 'draft', -- draft / posted
    prepared_by TEXT NOT NULL DEFAULT '',
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_ac_period ON asset_count(period);

-- 盘点明细（账面状态 vs 实盘）
CREATE TABLE IF NOT EXISTS asset_count_line (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    ac_id       INTEGER NOT NULL REFERENCES asset_count(id) ON DELETE CASCADE,
    asset_id    INTEGER NOT NULL,
    found       INTEGER NOT NULL DEFAULT 1, -- 1=盘到 0=盘亏
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_acl ON asset_count_line(ac_id);

-- 资产附属设备
CREATE TABLE IF NOT EXISTS asset_accessory (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    asset_id    INTEGER NOT NULL REFERENCES fixed_asset(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    spec        TEXT NOT NULL DEFAULT '',
    qty         INTEGER NOT NULL DEFAULT 1,
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_acc ON asset_accessory(asset_id);

-- 资产减值
CREATE TABLE IF NOT EXISTS asset_impairment (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    asset_id    INTEGER NOT NULL REFERENCES fixed_asset(id) ON DELETE CASCADE,
    period      INTEGER NOT NULL,
    amount      TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT '',
    voucher_id  INTEGER
);
CREATE INDEX IF NOT EXISTS idx_imp ON asset_impairment(asset_id);

-- 固定资产变更历史（字段级：改前/改后/操作人）
CREATE TABLE IF NOT EXISTS asset_change (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    asset_id    INTEGER NOT NULL REFERENCES fixed_asset(id) ON DELETE CASCADE,
    ts          TEXT NOT NULL DEFAULT '',
    who         TEXT NOT NULL DEFAULT '',
    field       TEXT NOT NULL,
    old_value   TEXT NOT NULL DEFAULT '',
    new_value   TEXT NOT NULL DEFAULT '',
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_asset_change_asset ON asset_change(asset_id, id);

-- 汇率表（期末调汇）
CREATE TABLE IF NOT EXISTS fx_rate (
    period      INTEGER NOT NULL,
    currency    TEXT NOT NULL,
    rate        TEXT NOT NULL,   -- 1 外币 = ? 本位币
    PRIMARY KEY (period, currency)
);

-- 自动转账规则（期末一键批量生成凭证）
CREATE TABLE IF NOT EXISTS auto_transfer (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    sort        INTEGER NOT NULL DEFAULT 0,
    active      INTEGER NOT NULL DEFAULT 1,
    -- 转入方（贷方来源）：取数定义
    src_account TEXT NOT NULL DEFAULT '',
    src_aux     TEXT NOT NULL DEFAULT '',
    src_kind    TEXT NOT NULL DEFAULT 'end',  -- begin / debit / credit / end
    src_dir     TEXT NOT NULL DEFAULT 'auto', -- 取该方向的余额：debit / credit / auto
    ratio       TEXT NOT NULL DEFAULT '1',    -- 比例或固定金额
    ratio_mode  TEXT NOT NULL DEFAULT 'ratio',-- ratio 按比例 / amount 固定金额
    -- 转出方
    dst_account TEXT NOT NULL,
    dst_aux     TEXT NOT NULL DEFAULT '',
    dst_dir     TEXT NOT NULL DEFAULT 'debit',
    -- 对方科目：留空则用 src_account（结转类，把来源科目结平）；
    -- 填了则用对方科目（计提类，来源科目只取数不转出）
    offset_account TEXT NOT NULL DEFAULT '',
    summary     TEXT NOT NULL DEFAULT '',
    memo        TEXT NOT NULL DEFAULT ''
);

-- 存货出入库流水
CREATE TABLE IF NOT EXISTS stock_move (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    period      INTEGER NOT NULL,
    biz_date    TEXT NOT NULL,
    kind        TEXT NOT NULL,      -- purchase / sale / other_in / other_out / transfer / adjust
    item        TEXT NOT NULL,      -- 存货档案 code
    warehouse   TEXT NOT NULL DEFAULT '',
    batch_no    TEXT NOT NULL DEFAULT '',  -- v8: 批次号（批次管理）
    qty         TEXT NOT NULL,      -- 正数入库，负数出库
    price       TEXT NOT NULL DEFAULT '0',
    amount      TEXT NOT NULL DEFAULT '0',
    voucher_id  INTEGER,
    memo        TEXT NOT NULL DEFAULT '',
    qc_status   TEXT NOT NULL DEFAULT ''  -- v24: 质检状态：''可用 / pending待检 / quarantine隔离
);
CREATE INDEX IF NOT EXISTS idx_stock_period ON stock_move(period, item);
CREATE INDEX IF NOT EXISTS idx_stock_item ON stock_move(item, biz_date);

-- 仓库主数据（v30；建账/升级自动种默认仓「01 主仓」，见迁移链）
CREATE TABLE IF NOT EXISTS warehouse (
    code        TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    is_default  INTEGER NOT NULL DEFAULT 0,
    disabled    INTEGER NOT NULL DEFAULT 0,
    memo        TEXT NOT NULL DEFAULT ''
);

-- 工资表
CREATE TABLE IF NOT EXISTS payroll (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    period      INTEGER NOT NULL,
    employee    TEXT NOT NULL,          -- 职员档案 code
    dept        TEXT NOT NULL DEFAULT '',
    gross       TEXT NOT NULL DEFAULT '0',  -- 应发合计
    social      TEXT NOT NULL DEFAULT '0',  -- 社保个人部分
    housing     TEXT NOT NULL DEFAULT '0',  -- 公积金个人部分
    deduction   TEXT NOT NULL DEFAULT '0',  -- 其他扣款
    additional  TEXT NOT NULL DEFAULT '0',  -- 专项附加扣除
    tax_base    TEXT NOT NULL DEFAULT '0',  -- 计税基数
    tax         TEXT NOT NULL DEFAULT '0',  -- 个人所得税
    net         TEXT NOT NULL DEFAULT '0',  -- 实发
    -- 企业承担部分
    social_co   TEXT NOT NULL DEFAULT '0',
    housing_co  TEXT NOT NULL DEFAULT '0',
    voucher_id  INTEGER,
    memo        TEXT NOT NULL DEFAULT '',
    UNIQUE(period, employee)
);
CREATE INDEX IF NOT EXISTS idx_payroll_period ON payroll(period);

-- 费用报销单
CREATE TABLE IF NOT EXISTS expense_claim (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    period      INTEGER NOT NULL,
    no          TEXT NOT NULL,
    biz_date    TEXT NOT NULL,
    applicant   TEXT NOT NULL,      -- 申请人（职员 code）
    dept        TEXT NOT NULL DEFAULT '',
    reason      TEXT NOT NULL DEFAULT '',
    amount      TEXT NOT NULL DEFAULT '0',
    status      TEXT NOT NULL DEFAULT 'draft',  -- draft/submitted/approved/rejected/paid
    items_json  TEXT NOT NULL DEFAULT '[]',     -- 明细：[{expense_account,amount,memo}]
    approver    TEXT NOT NULL DEFAULT '',
    approved_at TEXT,
    payer       TEXT NOT NULL DEFAULT '',
    paid_at     TEXT,
    voucher_id  INTEGER,
    created_at  TEXT NOT NULL DEFAULT '',
    UNIQUE(period, no)
);
CREATE INDEX IF NOT EXISTS idx_claim_period ON expense_claim(period, status);

-- 预算
CREATE TABLE IF NOT EXISTS budget (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    period      INTEGER NOT NULL,
    account_code TEXT NOT NULL,
    dept        TEXT NOT NULL DEFAULT '',
    amount      TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT '',
    version     TEXT NOT NULL DEFAULT '',   -- v7: 预算版本（''=默认/当前）
    UNIQUE(period, account_code, dept, version)
);
CREATE INDEX IF NOT EXISTS idx_budget_period ON budget(period);

-- 用户自定义报表（UFO 风格：单元格 = 公式）
CREATE TABLE IF NOT EXISTS custom_report (
    key         TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    columns_json TEXT NOT NULL DEFAULT '[]',
    lines_json  TEXT NOT NULL DEFAULT '[]',
    updated_at  TEXT NOT NULL DEFAULT ''
);

-- 登录失败记录（账户锁定）
CREATE TABLE IF NOT EXISTS login_attempt (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    username TEXT NOT NULL,
    ts       TEXT NOT NULL,
    ok       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_attempt_user ON login_attempt(username, ts);

-- 发票管理（进项/销项发票台账）
CREATE TABLE IF NOT EXISTS invoice (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL DEFAULT 'in',      -- in=进项 / out=销项
    code        TEXT NOT NULL DEFAULT '',        -- 发票代码
    number      TEXT NOT NULL,                   -- 发票号码
    date        TEXT NOT NULL,                   -- 开票日期
    buyer       TEXT NOT NULL DEFAULT '',        -- 购买方名称
    seller      TEXT NOT NULL DEFAULT '',        -- 销售方名称
    amount_tax  TEXT NOT NULL DEFAULT '0',       -- 价税合计
    amount      TEXT NOT NULL DEFAULT '0',       -- 不含税金额
    tax         TEXT NOT NULL DEFAULT '0',       -- 税额
    tax_rate    TEXT NOT NULL DEFAULT '0',       -- 税率
    status      TEXT NOT NULL DEFAULT 'pending', -- pending=待认证 / verified=已认证 / rejected=已作废
    memo        TEXT NOT NULL DEFAULT '',
    attach_id   INTEGER NOT NULL DEFAULT 0,      -- 关联凭证附件（可选）
    -- 下列 8 列为 v59 发票识别留痕（手工录入时全为空/默认值）
    parse_channel TEXT NOT NULL DEFAULT '',      -- xml/json/pdf/text/qr/image/manual
    raw_text    TEXT NOT NULL DEFAULT '',        -- 解析时的原文（截断，仅诊断用）
    engine      TEXT NOT NULL DEFAULT '',        -- 识别引擎：xml/json/pdf/qr/qr+ocr/none
    confidence  TEXT NOT NULL DEFAULT '0',       -- 识别置信度 0~1（TEXT 存十进制，不用 REAL）
    needs_review INTEGER NOT NULL DEFAULT 0,     -- 1=置信度不足或缺交易对手，需人工复核
    buyer_tax_no  TEXT NOT NULL DEFAULT '',      -- 购买方纳税人识别号
    seller_tax_no TEXT NOT NULL DEFAULT '',      -- 销售方纳税人识别号
    item_summary  TEXT NOT NULL DEFAULT '',      -- 货物/项目名称汇总
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT '',
    updated_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_invoice_kind ON invoice(kind, date);

-- 采购订单
CREATE TABLE IF NOT EXISTS purchase_order (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    period          INTEGER NOT NULL,
    no              TEXT NOT NULL UNIQUE,
    date            TEXT NOT NULL,
    supplier_code   TEXT NOT NULL DEFAULT '',
    supplier_name   TEXT NOT NULL DEFAULT '',
    status          TEXT NOT NULL DEFAULT 'draft',
    total_amount    TEXT NOT NULL DEFAULT '0',
    total_tax       TEXT NOT NULL DEFAULT '0',
    prepared_by     TEXT NOT NULL DEFAULT '',
    memo            TEXT NOT NULL DEFAULT '',
    created_at      TEXT NOT NULL DEFAULT '',
    updated_at      TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_po_period ON purchase_order(period, status);

-- 采购订单行
CREATE TABLE IF NOT EXISTS po_line (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    po_id       INTEGER NOT NULL REFERENCES purchase_order(id) ON DELETE CASCADE,
    item_code   TEXT NOT NULL,
    item_name   TEXT NOT NULL DEFAULT '',
    qty_ordered TEXT NOT NULL DEFAULT '0',
    unit_price  TEXT NOT NULL DEFAULT '0',
    tax_rate    TEXT NOT NULL DEFAULT '0',
    amount      TEXT NOT NULL DEFAULT '0',
    tax_amount  TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT ''
);

-- 销售订单
CREATE TABLE IF NOT EXISTS sales_order (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    period          INTEGER NOT NULL,
    no              TEXT NOT NULL UNIQUE,
    date            TEXT NOT NULL,
    customer_code   TEXT NOT NULL DEFAULT '',
    customer_name   TEXT NOT NULL DEFAULT '',
    status          TEXT NOT NULL DEFAULT 'draft',
    total_amount    TEXT NOT NULL DEFAULT '0',
    total_tax       TEXT NOT NULL DEFAULT '0',
    prepared_by     TEXT NOT NULL DEFAULT '',
    memo            TEXT NOT NULL DEFAULT '',
    created_at      TEXT NOT NULL DEFAULT '',
    updated_at      TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_so_period ON sales_order(period, status);

-- 销售订单行
CREATE TABLE IF NOT EXISTS so_line (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    so_id       INTEGER NOT NULL REFERENCES sales_order(id) ON DELETE CASCADE,
    item_code   TEXT NOT NULL,
    item_name   TEXT NOT NULL DEFAULT '',
    qty_ordered TEXT NOT NULL DEFAULT '0',
    unit_price  TEXT NOT NULL DEFAULT '0',
    tax_rate    TEXT NOT NULL DEFAULT '0',
    amount      TEXT NOT NULL DEFAULT '0',
    tax_amount  TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT ''
);

-- BOM（物料清单）
CREATE TABLE IF NOT EXISTS bom (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    parent_code TEXT NOT NULL,
    child_code  TEXT NOT NULL,
    version     TEXT NOT NULL DEFAULT '',  -- v9: BOM 版本
    qty         TEXT NOT NULL DEFAULT '1',
    loss_rate   TEXT NOT NULL DEFAULT '0',
    seq         INTEGER NOT NULL DEFAULT 0,
    UNIQUE(parent_code, child_code, version)
);
CREATE INDEX IF NOT EXISTS idx_bom_parent ON bom(parent_code);

-- 生产订单
CREATE TABLE IF NOT EXISTS production_order (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    no              TEXT NOT NULL UNIQUE,
    period          INTEGER NOT NULL,
    date            TEXT NOT NULL,
    item_code       TEXT NOT NULL,
    item_name       TEXT NOT NULL,
    planned_qty     TEXT NOT NULL DEFAULT '0',
    completed_qty   TEXT NOT NULL DEFAULT '0',
    status          TEXT NOT NULL DEFAULT 'draft',
    work_center     TEXT NOT NULL DEFAULT '',
    so_id           INTEGER NOT NULL DEFAULT 0, -- 来源销售订单（0=独立建单）
    prepared_by     TEXT NOT NULL DEFAULT '',
    memo            TEXT NOT NULL DEFAULT '',
    order_kind      TEXT NOT NULL DEFAULT 'inhouse', -- inhouse 自制 / outsourcing 委外
    supplier_code   TEXT NOT NULL DEFAULT '',
    supplier_name   TEXT NOT NULL DEFAULT '',
    plan_start      TEXT NOT NULL DEFAULT '',   -- 细排计划开工日（链6）
    plan_end        TEXT NOT NULL DEFAULT '',   -- 细排计划完工日（链6）
    routing_version TEXT NOT NULL DEFAULT '',   -- v42: 按哪一版工艺排产（'' = 默认版本）
    created_at      TEXT NOT NULL DEFAULT '',
    updated_at      TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_prod_period ON production_order(period, status);

-- MPS 主生产计划（链6：成品维度净算建议 —— 需求-现有-在制=计划）
CREATE TABLE IF NOT EXISTS mps_plan (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    run_at     TEXT NOT NULL,
    item_code  TEXT NOT NULL,
    item_name  TEXT NOT NULL DEFAULT '',
    demand     TEXT NOT NULL DEFAULT '0',
    on_hand    TEXT NOT NULL DEFAULT '0',
    wip        TEXT NOT NULL DEFAULT '0',
    planned    TEXT NOT NULL DEFAULT '0',
    source     TEXT NOT NULL DEFAULT '',
    due_date   TEXT NOT NULL DEFAULT '',
    status     TEXT NOT NULL DEFAULT 'open', -- open / converted
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_mps_run ON mps_plan(run_at);

-- 往来期初明细（按单据，平台迁移导入 v2）：影子挂账——进账龄展示、不参与 FIFO 核销
CREATE TABLE IF NOT EXISTS arap_opening (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    kind       TEXT NOT NULL,                 -- ar 应收 / ap 应付
    party_code TEXT NOT NULL,
    party_name TEXT NOT NULL DEFAULT '',
    doc_no     TEXT NOT NULL DEFAULT '',
    doc_date   TEXT NOT NULL,
    amount     TEXT NOT NULL,
    memo       TEXT NOT NULL DEFAULT '',
    created_by TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_arap_kind ON arap_opening(kind, party_code);

-- 催款单 / 对账函（应收催收闭环：按客商快照未核销明细 + 期初影子挂账）
CREATE TABLE IF NOT EXISTS dunning (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL DEFAULT '',
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    kind        TEXT NOT NULL DEFAULT 'ar',   -- ar 催款 / ap 对账函
    account     TEXT NOT NULL DEFAULT '',
    party_code  TEXT NOT NULL,
    party_name  TEXT NOT NULL DEFAULT '',
    amount      TEXT NOT NULL DEFAULT '0',
    item_count  INTEGER NOT NULL DEFAULT 0,
    status      TEXT NOT NULL DEFAULT 'draft', -- draft/sent/settled/cancelled
    memo        TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT '',
    sent_at     TEXT NOT NULL DEFAULT '',
    detail_json TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX IF NOT EXISTS idx_dunning_party ON dunning(kind, party_code, status);

-- 往来对账单（v33：对标金蝶「客户对账单」，与催款单不同——按期间出对账单）
-- 快照口径：创建时算好期初/本期发生/期末与明细行并落库，之后改凭证不影响已发出的对账单
CREATE TABLE IF NOT EXISTS ar_statement (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    no            TEXT NOT NULL DEFAULT '',
    kind          TEXT NOT NULL DEFAULT 'ar',  -- ar 应收对账单 / ap 应付对账单
    account       TEXT NOT NULL DEFAULT '',
    party_code    TEXT NOT NULL,
    party_name    TEXT NOT NULL DEFAULT '',
    period_from   INTEGER NOT NULL,
    period_to     INTEGER NOT NULL,
    begin_balance TEXT NOT NULL DEFAULT '0',   -- 期初余额（正=客户欠款）
    period_debit  TEXT NOT NULL DEFAULT '0',   -- 本期增加（借方发生）
    period_credit TEXT NOT NULL DEFAULT '0',   -- 本期减少（贷方发生）
    end_balance   TEXT NOT NULL DEFAULT '0',   -- 期末 = 期初 + 借 - 贷
    line_count    INTEGER NOT NULL DEFAULT 0,
    status        TEXT NOT NULL DEFAULT 'draft', -- draft/sent/confirmed/cancelled
    memo          TEXT NOT NULL DEFAULT '',
    created_by    TEXT NOT NULL DEFAULT '',
    created_at    TEXT NOT NULL DEFAULT '',
    sent_at       TEXT NOT NULL DEFAULT '',
    confirmed_by  TEXT NOT NULL DEFAULT '',   -- 客户回签确认人
    confirmed_at  TEXT NOT NULL DEFAULT '',
    lines_json    TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX IF NOT EXISTS idx_ar_statement_party
    ON ar_statement(kind, party_code, period_to, status);

-- 应收应付对账批次（v48：先录对方金额、对好账再落账）
-- 与 ar_statement（我方发给对方的对账单）不同：这里放的是**对方回给我们的数**。
-- 一个批次 = 一次月度/季度对账作业，明细逐户存「对方金额 / 账面余额 / 差额」。
-- 「对账中」的批次完全不进报表；确认后只生成一张**草稿**调整凭证。
CREATE TABLE IF NOT EXISTS arap_recon_batch (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    kind           TEXT NOT NULL DEFAULT 'ar',   -- ar 应收 / ap 应付
    account        TEXT NOT NULL DEFAULT '',     -- 算账面余额用的科目（可非末级，如 1122）
    post_account   TEXT NOT NULL DEFAULT '',     -- 调账凭证用的末级科目（如 112201）
    title          TEXT NOT NULL DEFAULT '',
    period         INTEGER NOT NULL,
    status         TEXT NOT NULL DEFAULT 'open', -- open / confirmed / cancelled
    memo           TEXT NOT NULL DEFAULT '',
    adjust_account TEXT NOT NULL DEFAULT '',     -- 差额对方科目
    voucher_id     INTEGER,                      -- 确认时生成的调整凭证（草稿）
    created_by     TEXT NOT NULL DEFAULT '',
    created_at     TEXT NOT NULL DEFAULT '',
    confirmed_by   TEXT NOT NULL DEFAULT '',
    confirmed_at   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_arap_recon_batch
    ON arap_recon_batch(kind, period, status);

CREATE TABLE IF NOT EXISTS arap_recon_line (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    batch_id   INTEGER NOT NULL,
    party_code TEXT NOT NULL DEFAULT '',
    party_name TEXT NOT NULL DEFAULT '',
    claim      TEXT NOT NULL DEFAULT '0',        -- 对方对账单上的金额
    book       TEXT NOT NULL DEFAULT '0',        -- 账面余额（已记账凭证 + 往来期初）
    diff       TEXT NOT NULL DEFAULT '0',        -- claim − book
    disputed   INTEGER NOT NULL DEFAULT 0,       -- 1 = 有争议，确认时跳过
    note       TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_arap_recon_line ON arap_recon_line(batch_id, party_code);

-- 导出计划任务（v32：每日定时写 CSV 到 books_dir/exports/）
CREATE TABLE IF NOT EXISTS export_schedule (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL,
    period_mode TEXT NOT NULL DEFAULT 'current', -- current / last
    at_time     TEXT NOT NULL DEFAULT '08:00',   -- 每日执行时刻 HH:MM
    enabled     INTEGER NOT NULL DEFAULT 1,
    last_run    TEXT NOT NULL DEFAULT '',        -- 最近执行日期 YYYY-MM-DD（当日去重）
    memo        TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT ''
);

-- 生产成本归集表
CREATE TABLE IF NOT EXISTS prod_cost (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    po_id       INTEGER NOT NULL REFERENCES production_order(id) ON DELETE CASCADE,
    cost_type   TEXT NOT NULL,
    amount      TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_pc_po ON prod_cost(po_id);

-- ===========================================================================
-- v9：BOM 增强（替代料 / 变更历史）
-- ===========================================================================

-- BOM 替代料（某子件可被替代料替换）
CREATE TABLE IF NOT EXISTS bom_substitute (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    parent_code  TEXT NOT NULL,
    child_code   TEXT NOT NULL,
    substitute   TEXT NOT NULL,        -- 替代料代码
    ratio        TEXT NOT NULL DEFAULT '1', -- 替代比例（1 份原物料 = ratio 份替代料）
    priority     INTEGER NOT NULL DEFAULT 0,
    UNIQUE(parent_code, child_code, substitute)
);
CREATE INDEX IF NOT EXISTS idx_bom_sub ON bom_substitute(parent_code, child_code);

-- BOM 变更历史（审计追溯）
CREATE TABLE IF NOT EXISTS bom_change_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    parent_code TEXT NOT NULL,
    action      TEXT NOT NULL,         -- save / delete / add_sub / del_sub
    detail      TEXT NOT NULL DEFAULT '',
    changed_by  TEXT NOT NULL DEFAULT '',
    changed_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_bom_log ON bom_change_log(parent_code);

-- ===========================================================================
-- v11：采购深化（请购单 / 到货 / 付款 / 历史价格）
-- ===========================================================================

-- 采购请购单
CREATE TABLE IF NOT EXISTS purchase_req (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL UNIQUE,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    item_code   TEXT NOT NULL,
    item_name   TEXT NOT NULL DEFAULT '',
    qty         TEXT NOT NULL DEFAULT '0',
    status      TEXT NOT NULL DEFAULT 'draft', -- draft / approved / ordered / cancelled
    requester   TEXT NOT NULL DEFAULT '',
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_pr_period ON purchase_req(period);

-- 采购到货记录
CREATE TABLE IF NOT EXISTS po_receipt (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    po_id       INTEGER NOT NULL,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    qty         TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT '',
    -- 收货**分行**：item_code 指明这批货是哪一行；'' = 整单收货（兼容旧数据）
    --
    -- 早先只有一个总数量，于是部分收货时说不清「这批货是哪些行的」，
    -- 金额只能按订购量占比折算：两张行各 100 件、单价含税 11，实际收 100 件
    -- （全是第一行），折算摊成 550，而实际是 1100 —— 差一半。
    -- 这个折算同时是暂估封顶的额度来源，所以折算错 = 守卫拿错额度去拦。
    --
    -- 用物料编码而**不是** po_line.id：`po_save` 会 DELETE FROM po_line 再重插，
    -- 行 id 每次编辑都会变，引用它会让历史收货在订单被编辑后指向别的行。
    -- 代价是同一张 PO 内物料编码必须唯一 —— `po_save` 会强制校验。
    item_code   TEXT NOT NULL DEFAULT '',
    -- 收进哪个仓库（ERPNext / Odoo 的 Purchase Receipt 都是行级带仓库）
    warehouse   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_po_rcpt ON po_receipt(po_id);
-- 注意：`idx_po_rcpt_item(po_id, item_code)` **不能**写在 DDL 里。
-- `CREATE TABLE IF NOT EXISTS` 对已存在的表不生效，所以旧账套上 `po_receipt`
-- 保持 v1 的旧结构（没有 item_code），紧接着的 CREATE INDEX 引用一个不存在的列
-- → DDL 失败 → 整个 init 事务回滚 → 迁移静默不生效，版本号永远停在旧值。
-- 那个索引在 `init` 里、**加列之后**建（紧跟 `migrate_generic(MIGRATE_V5)`）。

-- ===========================================================================
-- 到岸成本（Landed Cost）
--
-- 运费/关税/保险/清关费摊进存货成本。**不改原采购入库单**（改了就得连带重算
-- 税额与已对账金额），而是单独立单、追加一条 kind=adjust 的存货流水。
-- ===========================================================================
CREATE TABLE IF NOT EXISTS landed_cost (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    no              TEXT NOT NULL UNIQUE,
    period          INTEGER NOT NULL,
    date            TEXT NOT NULL,
    supplier_code   TEXT NOT NULL DEFAULT '',
    supplier_name   TEXT NOT NULL DEFAULT '',
    basis           TEXT NOT NULL DEFAULT 'amount',   -- qty/amount/weight/manual
    freight         TEXT NOT NULL DEFAULT '0',
    duty            TEXT NOT NULL DEFAULT '0',
    insurance       TEXT NOT NULL DEFAULT '0',
    clearing        TEXT NOT NULL DEFAULT '0',
    other           TEXT NOT NULL DEFAULT '0',
    dr_account      TEXT NOT NULL DEFAULT '',          -- 借方（入存货部分）
    cr_account      TEXT NOT NULL DEFAULT '',          -- 贷方（付款方）
    bank_account    TEXT NOT NULL DEFAULT '',          -- 付款账户（贷方核算银行账户时必填）
    expense_account TEXT NOT NULL DEFAULT '',          -- 货已出清时转费用的借方
    status          TEXT NOT NULL DEFAULT 'draft',     -- draft/posted
    voucher_id      INTEGER NOT NULL DEFAULT 0,
    memo            TEXT NOT NULL DEFAULT '',
    prepared_by     TEXT NOT NULL DEFAULT '',
    created_at      TEXT NOT NULL DEFAULT '',
    updated_at      TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_lcv_period ON landed_cost(period, status);

CREATE TABLE IF NOT EXISTS landed_cost_item (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    lcv_id        INTEGER NOT NULL REFERENCES landed_cost(id) ON DELETE CASCADE,
    po_id         INTEGER NOT NULL,          -- 摊到哪张采购订单的货上
    item_code     TEXT NOT NULL,
    item_name     TEXT NOT NULL DEFAULT '',
    qty           TEXT NOT NULL DEFAULT '0', -- 分摊权重：数量
    weight        TEXT NOT NULL DEFAULT '0', -- 分摊权重：重量
    amount        TEXT NOT NULL DEFAULT '0', -- 分摊权重：货值
    manual_amount TEXT NOT NULL DEFAULT '0', -- 手工指定时的分摊额
    allocated     TEXT NOT NULL DEFAULT '0', -- 算出来的分摊额
    to_stock      TEXT NOT NULL DEFAULT '0', -- 实际入存货（受结存价值封顶）
    to_expense    TEXT NOT NULL DEFAULT '0', -- 转费用（货已出清）
    memo          TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_lcvi_lcv ON landed_cost_item(lcv_id);
CREATE INDEX IF NOT EXISTS idx_lcvi_item ON landed_cost_item(item_code);

-- 采购付款记录
CREATE TABLE IF NOT EXISTS po_payment (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    po_id       INTEGER NOT NULL,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    amount      TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_po_pay ON po_payment(po_id);

-- 采购历史价格（供应商 × 物料）
CREATE TABLE IF NOT EXISTS price_history (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    item_code     TEXT NOT NULL,
    supplier_code TEXT NOT NULL DEFAULT '',
    unit_price    TEXT NOT NULL DEFAULT '0',
    date          TEXT NOT NULL,
    UNIQUE(item_code, supplier_code, date)
);
CREATE INDEX IF NOT EXISTS idx_ph ON price_history(item_code, supplier_code);

-- ===========================================================================
-- v12：销售深化（报价单 / 发货 / 收款）
-- ===========================================================================

-- 销售报价单（v12 单行版；v62 起为「一单多行」的单据头，明细在 quotation_line）
CREATE TABLE IF NOT EXISTS quotation (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL UNIQUE,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    customer_code TEXT NOT NULL DEFAULT '',
    customer_name TEXT NOT NULL DEFAULT '',
    item_code   TEXT NOT NULL,
    item_name   TEXT NOT NULL DEFAULT '',
    qty         TEXT NOT NULL DEFAULT '0',
    unit_price  TEXT NOT NULL DEFAULT '0',
    status      TEXT NOT NULL DEFAULT 'draft', -- draft / approved / converted / cancelled
    prepared_by TEXT NOT NULL DEFAULT '',
    memo        TEXT NOT NULL DEFAULT '',
    -- v62：单据级金额与税。明细为空时（历史单行单）这些列沿用旧 item_/qty/unit_price。
    total_amount TEXT NOT NULL DEFAULT '0',  -- 不含税合计
    total_tax    TEXT NOT NULL DEFAULT '0',  -- 税额合计
    total_incl   TEXT NOT NULL DEFAULT '0',  -- 价税合计（已取整）
    valid_until  TEXT NOT NULL DEFAULT '',   -- 报价有效期，空 = 长期有效
    round_mode   TEXT NOT NULL DEFAULT '',   -- 单据级取整口径，空 = 不取整
    round_to     TEXT NOT NULL DEFAULT '0.01'
);
CREATE INDEX IF NOT EXISTS idx_quo_period ON quotation(period);

-- v62：报价单明细行（一单多行，行业务字段与 so_line 对齐并额外带口径/规格/取整）
CREATE TABLE IF NOT EXISTS quotation_line (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    quo_id     INTEGER NOT NULL REFERENCES quotation(id) ON DELETE CASCADE,
    line_no    INTEGER NOT NULL DEFAULT 0,
    item_code  TEXT NOT NULL DEFAULT '',
    item_name  TEXT NOT NULL DEFAULT '',
    spec       TEXT NOT NULL DEFAULT '',
    calc_unit  TEXT NOT NULL DEFAULT '',
    process    TEXT NOT NULL DEFAULT '',
    qty        TEXT NOT NULL DEFAULT '0',
    calc_qty   TEXT NOT NULL DEFAULT '0',
    rule_id    INTEGER NOT NULL DEFAULT 0,
    unit_price TEXT NOT NULL DEFAULT '0',
    tax_rate   TEXT NOT NULL DEFAULT '0',
    tax_incl   INTEGER NOT NULL DEFAULT 0,
    round_mode TEXT NOT NULL DEFAULT '',
    round_to   TEXT NOT NULL DEFAULT '0.01',
    amount     TEXT NOT NULL DEFAULT '0',
    tax_amount TEXT NOT NULL DEFAULT '0',
    total      TEXT NOT NULL DEFAULT '0',
    memo       TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_quo_line ON quotation_line(quo_id, line_no);

-- 销售发货记录
CREATE TABLE IF NOT EXISTS so_shipment (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    so_id       INTEGER NOT NULL,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    qty         TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_so_ship ON so_shipment(so_id);

-- 销售收款记录
CREATE TABLE IF NOT EXISTS so_payment (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    so_id       INTEGER NOT NULL,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    amount      TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_so_pay ON so_payment(so_id);

-- ===========================================================================
-- v7：多栏账 / 工艺路线 / MRP / 预算多版本 / 审批流 / 报表附注 / 电子档案
-- ===========================================================================

-- 工艺路线（一个产品一条路线，含多道工序）
CREATE TABLE IF NOT EXISTS routing (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    item_code   TEXT NOT NULL,              -- 产成品存货 code
    version     TEXT NOT NULL DEFAULT '',   -- v10: 工艺版本
    seq         INTEGER NOT NULL DEFAULT 0, -- 工序顺序
    op_code     TEXT NOT NULL DEFAULT '',   -- 工序编码
    op_name     TEXT NOT NULL DEFAULT '',   -- 工序名称
    work_center TEXT NOT NULL DEFAULT '',   -- 工作中心
    std_hours   TEXT NOT NULL DEFAULT '0',  -- 标准工时（小时）
    rate        TEXT NOT NULL DEFAULT '0',  -- 小时费率（人工/制造费用）
    qc_required INTEGER NOT NULL DEFAULT 0, -- v31: 工序检验点（完工前需录工序检验单）
    UNIQUE(item_code, version, seq)
);
CREATE INDEX IF NOT EXISTS idx_routing_item ON routing(item_code, version);

-- 工序检验单（v31：合格/返修/报废/让步接收；报废同步扣减计划量）
CREATE TABLE IF NOT EXISTS prod_qc (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL DEFAULT '',
    prod_id     INTEGER NOT NULL,
    item_code   TEXT NOT NULL,
    qty_insp    TEXT NOT NULL DEFAULT '0',
    qty_pass    TEXT NOT NULL DEFAULT '0',
    qty_fail    TEXT NOT NULL DEFAULT '0',
    disposition TEXT NOT NULL DEFAULT '',   -- rework 返修 / scrap 报废 / concession 让步接收
    result      TEXT NOT NULL DEFAULT 'pass', -- pass/partial/fail
    date        TEXT NOT NULL,
    inspector   TEXT NOT NULL DEFAULT '',
    memo        TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_prod_qc_prod ON prod_qc(prod_id);

-- 生产订单工序进度（报工记录）
CREATE TABLE IF NOT EXISTS prod_op (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    po_id       INTEGER NOT NULL REFERENCES production_order(id) ON DELETE CASCADE,
    routing_id  INTEGER NOT NULL DEFAULT 0,
    op_name     TEXT NOT NULL DEFAULT '',
    work_center TEXT NOT NULL DEFAULT '',
    worker      TEXT NOT NULL DEFAULT '',   -- v10: 派工工人
    qty_done    TEXT NOT NULL DEFAULT '0',  -- 累计完工数量
    hours       TEXT NOT NULL DEFAULT '0',  -- 累计实际工时
    status      TEXT NOT NULL DEFAULT 'pending', -- pending / in_progress / done
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_prod_op ON prod_op(po_id);

-- 存货计划参数（MRP 用）
CREATE TABLE IF NOT EXISTS item_plan (
    item_code    TEXT PRIMARY KEY,          -- 存货档案 code
    safety_stock TEXT NOT NULL DEFAULT '0', -- 安全库存
    lead_days    INTEGER NOT NULL DEFAULT 0,-- 采购/生产提前期（天）
    lot_size     TEXT NOT NULL DEFAULT '0'  -- 最小批量（0=按净需求）
);

-- MRP 运算结果快照
CREATE TABLE IF NOT EXISTS mrp_result (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    run_at      TEXT NOT NULL DEFAULT '',   -- 运算时间
    item_code   TEXT NOT NULL,
    item_name   TEXT NOT NULL DEFAULT '',
    level       INTEGER NOT NULL DEFAULT 0, -- BOM 层级（0=产成品）
    gross_req   TEXT NOT NULL DEFAULT '0',  -- 毛需求
    on_hand     TEXT NOT NULL DEFAULT '0',  -- 现有库存
    net_req     TEXT NOT NULL DEFAULT '0',  -- 净需求
    planned_qty TEXT NOT NULL DEFAULT '0',  -- 计划量（套用批量后）
    action      TEXT NOT NULL DEFAULT '',   -- produce / purchase / none
    source      TEXT NOT NULL DEFAULT ''    -- 需求来源说明（如 SO-xxx / MO-xxx）
);
CREATE INDEX IF NOT EXISTS idx_mrp_run ON mrp_result(run_at);

-- 预算版本
CREATE TABLE IF NOT EXISTS budget_version (
    key         TEXT PRIMARY KEY,           -- 版本编码
    name        TEXT NOT NULL,              -- 版本名称（如 2026年初稿/调整版）
    is_current  INTEGER NOT NULL DEFAULT 0, -- 是否当前生效版本
    created_at  TEXT NOT NULL DEFAULT '',
    memo        TEXT NOT NULL DEFAULT ''
);

-- 报表附注
CREATE TABLE IF NOT EXISTS report_note (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    report_key  TEXT NOT NULL,              -- balance_sheet / income_statement / cash_flow
    period      INTEGER NOT NULL,
    seq         INTEGER NOT NULL DEFAULT 0,
    title       TEXT NOT NULL DEFAULT '',
    content     TEXT NOT NULL DEFAULT '',
    updated_by  TEXT NOT NULL DEFAULT '',
    updated_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_note_report ON report_note(report_key, period);

-- 审批流实例（通用单据审批：报销单/采购订单/销售订单/生产订单等）
CREATE TABLE IF NOT EXISTS approval (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    biz_kind    TEXT NOT NULL,              -- claim / po / so / prod
    biz_id      INTEGER NOT NULL,
    title       TEXT NOT NULL DEFAULT '',
    applicant   TEXT NOT NULL DEFAULT '',
    current_node INTEGER NOT NULL DEFAULT 0,-- 当前节点序号（从 1 起）
    status      TEXT NOT NULL DEFAULT 'pending', -- pending / approved / rejected / cancelled
    created_at  TEXT NOT NULL DEFAULT '',
    finished_at TEXT,
    UNIQUE(biz_kind, biz_id)
);
CREATE INDEX IF NOT EXISTS idx_approval_biz ON approval(biz_kind, biz_id);

-- 审批流节点记录
CREATE TABLE IF NOT EXISTS approval_step (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    approval_id INTEGER NOT NULL REFERENCES approval(id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    approver    TEXT NOT NULL DEFAULT '',
    action      TEXT NOT NULL DEFAULT '',   -- approve / reject（空=未处理）
    comment     TEXT NOT NULL DEFAULT '',
    acted_at    TEXT
);
CREATE INDEX IF NOT EXISTS idx_apstep ON approval_step(approval_id);

-- 会计电子档案（凭证/账簿/报表的归档快照，含哈希防篡改）
CREATE TABLE IF NOT EXISTS e_archive (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    period      INTEGER NOT NULL,
    kind        TEXT NOT NULL,              -- voucher / ledger / report / balance
    title       TEXT NOT NULL DEFAULT '',
    file_no     TEXT NOT NULL DEFAULT '',   -- 档案号（如 2026-01-记-001）
    content_hash TEXT NOT NULL DEFAULT '',  -- 内容 SHA-256
    payload     TEXT NOT NULL DEFAULT '',   -- JSON 快照
    archived_by TEXT NOT NULL DEFAULT '',
    archived_at TEXT NOT NULL DEFAULT '',
    sealed      INTEGER NOT NULL DEFAULT 1, -- 归档即封存，不可改
    UNIQUE(period, kind, file_no)
);
CREATE INDEX IF NOT EXISTS idx_archive_period ON e_archive(period, kind);

-- ===========================================================================
-- v8：库存盘点 / 批次管理
-- ===========================================================================

-- 库存盘点单（盘盈盘亏）
CREATE TABLE IF NOT EXISTS stock_count (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL UNIQUE,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    warehouse   TEXT NOT NULL DEFAULT '',
    status      TEXT NOT NULL DEFAULT 'draft', -- draft / posted
    prepared_by TEXT NOT NULL DEFAULT '',
    memo        TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT '',
    UNIQUE(no)
);
CREATE INDEX IF NOT EXISTS idx_sc_period ON stock_count(period);

-- 盘点单明细（账面数 vs 实盘数）
CREATE TABLE IF NOT EXISTS stock_count_line (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    sc_id       INTEGER NOT NULL REFERENCES stock_count(id) ON DELETE CASCADE,
    item        TEXT NOT NULL,
    book_qty    TEXT NOT NULL DEFAULT '0',
    count_qty   TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_scl ON stock_count_line(sc_id);

-- ===========================================================================
-- v14：库存深度（序列号 / 多单位换算 / 库存状态）
-- ===========================================================================

-- 存货序列号（一码一物，唯一）
CREATE TABLE IF NOT EXISTS item_serial (
    serial     TEXT PRIMARY KEY,
    item       TEXT NOT NULL,
    batch_no   TEXT NOT NULL DEFAULT '',
    status     TEXT NOT NULL DEFAULT 'in', -- in=在库 / out=已出库 / scrapped=报废
    in_date    TEXT NOT NULL DEFAULT '',
    out_date   TEXT,
    memo       TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_serial_item ON item_serial(item, status);

-- 存货多单位换算（1 主单位 = factor 辅助单位）
CREATE TABLE IF NOT EXISTS item_unit (
    item       TEXT PRIMARY KEY,
    base_unit  TEXT NOT NULL DEFAULT '',   -- 主单位（如 个）
    alt_unit   TEXT NOT NULL DEFAULT '',   -- 辅助单位（如 箱）
    factor     TEXT NOT NULL DEFAULT '1'   -- 1 主单位 = factor 辅助单位
);

-- ===========================================================================
-- v15：采购/销售深度（暂估 / 对账 / 配额 / 订单变更）
-- ===========================================================================

-- 采购暂估（入库先暂估、发票后冲回）
CREATE TABLE IF NOT EXISTS po_estimate (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    po_id       INTEGER NOT NULL,
    period      INTEGER NOT NULL,
    item        TEXT NOT NULL,
    est_amount  TEXT NOT NULL DEFAULT '0', -- 暂估金额
    settled     INTEGER NOT NULL DEFAULT 0 -- 是否已冲回
);
CREATE INDEX IF NOT EXISTS idx_pe_po ON po_estimate(po_id);

-- 供应商配额（配额期间 × 供应商 × 物料）
CREATE TABLE IF NOT EXISTS supplier_quota (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    period        INTEGER NOT NULL,
    supplier_code TEXT NOT NULL,
    item          TEXT NOT NULL,
    quota_qty     TEXT NOT NULL DEFAULT '0',
    used_qty      TEXT NOT NULL DEFAULT '0',
    UNIQUE(period, supplier_code, item)
);

-- 订单变更历史（采购/销售订单共用的追溯日志）
CREATE TABLE IF NOT EXISTS order_change_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    order_type  TEXT NOT NULL,             -- po / so
    order_id    INTEGER NOT NULL,
    field       TEXT NOT NULL DEFAULT '',
    old_value   TEXT NOT NULL DEFAULT '',
    new_value   TEXT NOT NULL DEFAULT '',
    changed_by  TEXT NOT NULL DEFAULT '',
    changed_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_ocl ON order_change_log(order_type, order_id);

-- ===========================================================================
-- v16：资金（票据 / 融资）+ 存货计价配置
-- ===========================================================================

-- 票据（应收票据 / 应付票据）
CREATE TABLE IF NOT EXISTS bill (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL DEFAULT 'receivable', -- receivable=应收 / payable=应付
    no          TEXT NOT NULL DEFAULT '',
    period      INTEGER NOT NULL,
    issue_date  TEXT NOT NULL,             -- 出票日
    due_date    TEXT NOT NULL,             -- 到期日
    counterpart TEXT NOT NULL DEFAULT '',  -- 对方单位
    bank        TEXT NOT NULL DEFAULT '',  -- 承兑银行
    amount      TEXT NOT NULL DEFAULT '0', -- 票面金额
    status      TEXT NOT NULL DEFAULT 'in_hand', -- in_hand/endorsed/discounted/matured/paid
    handled_date TEXT,                     -- 背书/贴现/兑付日期
    memo        TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_bill_kind ON bill(kind, status);

-- 融资（借款台账）
CREATE TABLE IF NOT EXISTS loan (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL DEFAULT 'borrow', -- borrow=借款 / lend=放款
    no          TEXT NOT NULL DEFAULT '',
    bank        TEXT NOT NULL DEFAULT '',  -- 对方金融机构 / 单位
    principal   TEXT NOT NULL DEFAULT '0', -- 本金
    rate_pct    TEXT NOT NULL DEFAULT '0', -- 年利率（%）
    start_date  TEXT NOT NULL,             -- 起息日
    end_date    TEXT NOT NULL,             -- 到期日
    status      TEXT NOT NULL DEFAULT 'active', -- active / settled
    memo        TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_loan_kind ON loan(kind, status);

-- 现金盘点（出纳：账面 vs 实盘，差异生成盘盈盘亏凭证）
CREATE TABLE IF NOT EXISTS cash_count (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    period       INTEGER NOT NULL,
    date         TEXT NOT NULL,             -- 盘点日期
    account_code TEXT NOT NULL DEFAULT '1001',
    book_amount  TEXT NOT NULL DEFAULT '0', -- 盘点时账面余额快照（借正，仅已记账口径）
    counted      TEXT NOT NULL DEFAULT '0', -- 实盘金额
    diff         TEXT NOT NULL DEFAULT '0', -- 差异 = 实盘 − 账面（正=盘盈 负=盘亏）
    memo         TEXT NOT NULL DEFAULT '',
    voucher_id   INTEGER,                   -- 盘盈盘亏凭证
    created_by   TEXT NOT NULL DEFAULT '',
    created_at   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_cash_count_period ON cash_count(period, date);

-- 日清标记（出纳日记账：某科目某日已核对）
CREATE TABLE IF NOT EXISTS day_clear (
    account_code TEXT NOT NULL,
    date         TEXT NOT NULL,             -- YYYY-MM-DD
    cleared_by   TEXT NOT NULL DEFAULT '',
    cleared_at   TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (account_code, date)
);

-- 支票登记簿（出纳备查簿：开出/作废；账务由凭证体现，本表不入账）
CREATE TABLE IF NOT EXISTS check_register (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    no           TEXT NOT NULL DEFAULT '',  -- 支票号
    kind         TEXT NOT NULL DEFAULT 'transfer', -- cash=现金支票 / transfer=转账支票
    bank_account TEXT NOT NULL DEFAULT '',  -- 付款银行科目（如 100201）
    payee        TEXT NOT NULL DEFAULT '',  -- 收款人
    amount       TEXT NOT NULL DEFAULT '0',
    issued_date  TEXT NOT NULL DEFAULT '',  -- 开出日期
    status       TEXT NOT NULL DEFAULT 'issued', -- issued=已开出 / void=已作废
    memo         TEXT NOT NULL DEFAULT '',
    created_by   TEXT NOT NULL DEFAULT '',
    created_at   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_check_status ON check_register(status, issued_date);

-- 员工借支（出纳：预借 → 支付 → 冲账核销）
CREATE TABLE IF NOT EXISTS advance (
    id                INTEGER PRIMARY KEY AUTOINCREMENT,
    no                TEXT NOT NULL DEFAULT '',
    period            INTEGER NOT NULL,
    date              TEXT NOT NULL,        -- 借支日期
    employee          TEXT NOT NULL DEFAULT '', -- 借支人
    purpose           TEXT NOT NULL DEFAULT '', -- 事由
    amount            TEXT NOT NULL DEFAULT '0', -- 借支金额
    pay_account       TEXT NOT NULL DEFAULT '1001', -- 支付账户
    status            TEXT NOT NULL DEFAULT 'approved', -- approved/paid/settled
    paid_date         TEXT,
    paid_voucher_id   INTEGER,              -- 支付凭证（借 其他应收款 / 贷 资金）
    settle_date       TEXT,
    settle_voucher_id INTEGER,              -- 核销凭证（借 费用 + 退回 / 贷 其他应收款）
    expense_account   TEXT NOT NULL DEFAULT '660201', -- 冲账费用科目
    memo              TEXT NOT NULL DEFAULT '',
    created_by        TEXT NOT NULL DEFAULT '',
    created_at        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_advance_status ON advance(status, date);

-- 出纳交接班（对标金蝶出纳交接：交班快照现金/银行结存、在库票据、未日清账户，接班人确认）
CREATE TABLE IF NOT EXISTS cash_shift (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    period          INTEGER NOT NULL,
    date            TEXT NOT NULL,
    from_user       TEXT NOT NULL,
    to_user         TEXT NOT NULL DEFAULT '',
    cash_balance    TEXT NOT NULL DEFAULT '0',
    bank_balance    TEXT NOT NULL DEFAULT '0',
    bill_count      INTEGER NOT NULL DEFAULT 0,
    bill_amount     TEXT NOT NULL DEFAULT '0',
    uncleared       INTEGER NOT NULL DEFAULT 0,
    memo            TEXT NOT NULL DEFAULT '',
    status          TEXT NOT NULL DEFAULT 'open',   -- open/confirmed/cancelled
    created_at      TEXT NOT NULL DEFAULT '',
    confirmed_by    TEXT NOT NULL DEFAULT '',
    confirmed_at    TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_cash_shift_date ON cash_shift(date, status);

-- 收付款单（对标金蝶收款单/付款单：出纳资金动作 → 凭证 + 自动核销）
CREATE TABLE IF NOT EXISTS receipt_doc (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    no           TEXT NOT NULL DEFAULT '',
    period       INTEGER NOT NULL,
    date         TEXT NOT NULL,
    kind         TEXT NOT NULL DEFAULT 'receipt', -- receipt=收款 / payment=付款
    fund_account TEXT NOT NULL DEFAULT '100201',
    party        TEXT NOT NULL DEFAULT '',       -- 往来单位辅助编码
    bank         TEXT NOT NULL DEFAULT '',       -- 资金账户辅助：银行编码 B01/B02 或 WECHAT
    cross_party  TEXT NOT NULL DEFAULT '',       -- 跨方对冲单位（收款=供应商、付款=客户）
    cross_amount TEXT NOT NULL DEFAULT '0',      -- 跨方对冲金额
    amount       TEXT NOT NULL DEFAULT '0',
    memo         TEXT NOT NULL DEFAULT '',
    voucher_id   INTEGER,
    status       TEXT NOT NULL DEFAULT 'audited', -- draft 待审 / audited 已审（历史单据均有凭证）
    created_by   TEXT NOT NULL DEFAULT '',
    created_at   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_receipt_doc_period ON receipt_doc(period, kind);

-- 资金调拨单（账户间转账：借 转入 / 贷 转出；对标金蝶「资金调拨单」）
-- 与 receipt_doc 同构（建单草稿 → 审核出凭证 → 撤审/删除链），区别：无往来单位、不核销。
CREATE TABLE IF NOT EXISTS fund_transfer (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    no           TEXT NOT NULL DEFAULT '',
    period       INTEGER NOT NULL,
    date         TEXT NOT NULL,
    from_account TEXT NOT NULL DEFAULT '',      -- 转出资金账户（末级，如 100201）
    to_account   TEXT NOT NULL DEFAULT '',      -- 转入资金账户（末级，如 1001）
    bank         TEXT NOT NULL DEFAULT '',      -- 资金账户辅助：银行编码 B01/B02 或 WECHAT
    amount       TEXT NOT NULL DEFAULT '0',
    memo         TEXT NOT NULL DEFAULT '',
    voucher_id   INTEGER,
    status       TEXT NOT NULL DEFAULT 'draft', -- draft 待审核 / audited 已审核
    created_by   TEXT NOT NULL DEFAULT '',
    created_at   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_fund_transfer_period ON fund_transfer(period);

-- 往来对冲单（应收 ↔ 应付相互抵销：借 应付 / 贷 应收，两端各自 FIFO 核销）
-- 与 fund_transfer / receipt_doc 同构（建单草稿 → 审核出凭证 → 撤审/删除链）。
CREATE TABLE IF NOT EXISTS arap_offset (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    no           TEXT NOT NULL DEFAULT '',
    period       INTEGER NOT NULL,
    date         TEXT NOT NULL,
    customer     TEXT NOT NULL DEFAULT '',      -- 应收方客户辅助编码
    supplier     TEXT NOT NULL DEFAULT '',      -- 应付方供应商辅助编码
    ar_account   TEXT NOT NULL DEFAULT '',      -- 应收科目（默认账套配置 ar）
    ap_account   TEXT NOT NULL DEFAULT '',      -- 应付科目（默认账套配置 ap）
    amount       TEXT NOT NULL DEFAULT '0',
    memo         TEXT NOT NULL DEFAULT '',
    voucher_id   INTEGER,
    status       TEXT NOT NULL DEFAULT 'draft', -- draft 待审核 / audited 已审核
    created_by   TEXT NOT NULL DEFAULT '',
    created_at   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_arap_offset_period ON arap_offset(period);

-- 存货盘点单（账面按仓库快照 + 实盘录入 → 应用生成其他入库/出库流水与盘盈盘亏凭证）
CREATE TABLE IF NOT EXISTS inv_count (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL DEFAULT '',
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    warehouse   TEXT NOT NULL DEFAULT '',   -- 空 = 全部仓库合计
    memo        TEXT NOT NULL DEFAULT '',
    status      TEXT NOT NULL DEFAULT 'draft', -- draft 草稿 / applied 已应用
    voucher_id  INTEGER,
    applied_at  TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS inv_count_line (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    count_id  INTEGER NOT NULL,
    item      TEXT NOT NULL,
    batch_no  TEXT NOT NULL DEFAULT '',
    book_qty  TEXT NOT NULL DEFAULT '0',
    count_qty TEXT NOT NULL DEFAULT '0',
    memo      TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_inv_count ON inv_count(period, status);
CREATE INDEX IF NOT EXISTS idx_inv_count_line ON inv_count_line(count_id);

-- 存货批次主数据（对标金蝶批号/保质期管理；批次余额 = stock_move 按 (item,batch_no) 汇总）
CREATE TABLE IF NOT EXISTS stock_batch (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    item            TEXT NOT NULL,
    batch_no        TEXT NOT NULL,
    production_date TEXT NOT NULL DEFAULT '',
    expiry_date     TEXT NOT NULL DEFAULT '',   -- = 生产日期 + 保质期天数（存货档案属性）
    warehouse       TEXT NOT NULL DEFAULT '',
    location        TEXT NOT NULL DEFAULT '',   -- 初始库位（库位主数据 code）
    memo            TEXT NOT NULL DEFAULT '',
    created_by      TEXT NOT NULL DEFAULT '',
    created_at      TEXT NOT NULL DEFAULT '',
    UNIQUE (item, batch_no)
);
-- 库位主数据（对标金蝶货位：存储/拣货/隔离）
CREATE TABLE IF NOT EXISTS stock_location (
    id   INTEGER PRIMARY KEY AUTOINCREMENT,
    code TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'storage', -- storage 存储 / pick 拣货 / quarantine 隔离
    memo TEXT NOT NULL DEFAULT ''
);

-- 单据下推勾稽（对标金蝶 源单→目标单 追溯；执行类子单据靠各自外键，不入本表）
CREATE TABLE IF NOT EXISTS doc_link (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    src_type   TEXT NOT NULL,    -- req / po / so / quote ...
    src_id     INTEGER NOT NULL,
    dst_type   TEXT NOT NULL,
    dst_id     INTEGER NOT NULL,
    memo       TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT '',
    UNIQUE (src_type, src_id, dst_type, dst_id)
);
CREATE INDEX IF NOT EXISTS idx_doc_link_dst ON doc_link(dst_type, dst_id);

-- 质检单（对标金蝶来料检验：合格留库，不合格自动按订单单价退货冲减库存）
CREATE TABLE IF NOT EXISTS qc_order (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    po_id      INTEGER NOT NULL,
    item       TEXT NOT NULL DEFAULT '',
    qty_insp   TEXT NOT NULL DEFAULT '0',
    qty_pass   TEXT NOT NULL DEFAULT '0',
    qty_fail   TEXT NOT NULL DEFAULT '0',
    result     TEXT NOT NULL DEFAULT 'pass',  -- pass / fail / partial
    inspector  TEXT NOT NULL DEFAULT '',
    date       TEXT NOT NULL DEFAULT '',
    memo       TEXT NOT NULL DEFAULT '',
    created_by TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_qc_po ON qc_order(po_id);

-- 发货通知单（对标金蝶发货通知：订单确认后的备货指令，出库后自动完成）
CREATE TABLE IF NOT EXISTS ship_notice (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    so_id      INTEGER NOT NULL,
    qty        TEXT NOT NULL,
    date       TEXT NOT NULL DEFAULT '',
    status     TEXT NOT NULL DEFAULT 'pending', -- pending / shipped
    -- 已按通知出库的数量：发货时按通知顺序逐条占用，占满才置 shipped。
    -- 老账套升级后默认 '0'；历史已置 shipped 的通知由 v57 迁移补齐为 qty。
    qty_done   TEXT NOT NULL DEFAULT '0',
    memo       TEXT NOT NULL DEFAULT '',
    created_by TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_sn_so ON ship_notice(so_id);

-- 可视化工作流（对标金蝶审批流设计器）：流程定义 + 节点 + 连线 + 运行实例
CREATE TABLE IF NOT EXISTS workflow_flow (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT NOT NULL,
    biz_type   TEXT NOT NULL,                -- quotation / purchase_req / claim / receipt
    status     TEXT NOT NULL DEFAULT 'draft', -- draft / published
    created_by TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS workflow_node (
    id           TEXT NOT NULL,          -- 客户端节点 id（如 n1）
    flow_id      INTEGER NOT NULL,
    type         TEXT NOT NULL,          -- start / approve / condition / message
    name         TEXT NOT NULL DEFAULT '',
    participants TEXT NOT NULL DEFAULT '[]',  -- 允许角色 code JSON 数组（空 = 有审批权即可）
    strategy     TEXT NOT NULL DEFAULT 'all', -- 会签策略 all/any（v1 单人通过即过，字段存档）
    reject_to    TEXT NOT NULL DEFAULT '',    -- 显式驳回目标节点（优先于 reject 连线）
    seq          INTEGER NOT NULL DEFAULT 0,
    x            REAL NOT NULL DEFAULT 0,
    y            REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (flow_id, id)
);
CREATE TABLE IF NOT EXISTS workflow_edge (
    id        TEXT NOT NULL,             -- 客户端边 id
    flow_id   INTEGER NOT NULL,
    from_node TEXT NOT NULL,
    to_node   TEXT NOT NULL,
    kind      TEXT NOT NULL DEFAULT 'normal', -- normal / reject
    condition TEXT NOT NULL DEFAULT '',
    seq       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (flow_id, id)
);
CREATE TABLE IF NOT EXISTS workflow_instance (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    flow_id      INTEGER NOT NULL,
    biz_type     TEXT NOT NULL,
    biz_id       INTEGER NOT NULL,
    current_node TEXT NOT NULL DEFAULT '',
    status       TEXT NOT NULL DEFAULT 'running', -- running / approved / rejected
    log_json     TEXT NOT NULL DEFAULT '[]',      -- 运行轨迹 [{node,action,who,at}]
    created_at   TEXT NOT NULL DEFAULT '',
    UNIQUE (biz_type, biz_id)                     -- 一单一个活动实例
);
CREATE INDEX IF NOT EXISTS idx_wf_flow_biz ON workflow_flow(biz_type, status);

-- po_line / so_line 缺索引（采购/销售列表每单都会全表扫）
CREATE INDEX IF NOT EXISTS idx_po_line_po ON po_line(po_id);
CREATE INDEX IF NOT EXISTS idx_so_line_so ON so_line(so_id);

-- stock_move 缺索引（批次/仓库/备注/类型/质检/凭证号）
CREATE INDEX IF NOT EXISTS idx_stock_move_batch ON stock_move(batch_no);
CREATE INDEX IF NOT EXISTS idx_stock_move_wh ON stock_move(warehouse);
CREATE INDEX IF NOT EXISTS idx_stock_move_memo ON stock_move(memo);
CREATE INDEX IF NOT EXISTS idx_stock_move_kind ON stock_move(kind);
CREATE INDEX IF NOT EXISTS idx_stock_move_qc ON stock_move(qc_status);
CREATE INDEX IF NOT EXISTS idx_stock_move_voucher ON stock_move(voucher_id);

-- voucher_entry 缺索引（辅助核算 / 核销类型单号）
CREATE INDEX IF NOT EXISTS idx_entry_aux ON voucher_entry(aux_key);
CREATE INDEX IF NOT EXISTS idx_entry_settle ON voucher_entry(settle_type, settle_no);

-- settle_record 缺索引（科目/辅助核算）
CREATE INDEX IF NOT EXISTS idx_settle_acct ON settle_record(account_code);
CREATE INDEX IF NOT EXISTS idx_settle_aux ON settle_record(aux_key);

-- doc_link 缺反向索引（上游单据→下游单据）
CREATE INDEX IF NOT EXISTS idx_doc_link_src ON doc_link(src_type, src_id);

-- workflow_instance 缺 flow_id 索引
CREATE INDEX IF NOT EXISTS idx_wf_inst_flow ON workflow_instance(flow_id);

-- voucher 缺索引（制单人 / 备注）
CREATE INDEX IF NOT EXISTS idx_voucher_prepared ON voucher(prepared_by);
CREATE INDEX IF NOT EXISTS idx_voucher_memo ON voucher(memo);

-- invoice 缺 status 索引
CREATE INDEX IF NOT EXISTS idx_invoice_status ON invoice(status);

-- arap_opening 缺 doc_no 索引（幂等判重）
CREATE INDEX IF NOT EXISTS idx_arap_opening_doc ON arap_opening(kind, party_code, doc_no);

-- inv_count 缺 warehouse 索引
CREATE INDEX IF NOT EXISTS idx_inv_count_wh ON inv_count(warehouse);

-- aux_entity 缺 name 索引（模糊搜索）
CREATE INDEX IF NOT EXISTS idx_aux_name ON aux_entity(name);

-- purchase_order / sales_order / purchase_req / quotation 缺单号/名称索引
CREATE INDEX IF NOT EXISTS idx_po_no ON purchase_order(no);
CREATE INDEX IF NOT EXISTS idx_po_supplier ON purchase_order(supplier_name);
CREATE INDEX IF NOT EXISTS idx_so_no ON sales_order(no);
CREATE INDEX IF NOT EXISTS idx_so_customer ON sales_order(customer_name);
CREATE INDEX IF NOT EXISTS idx_pr_no ON purchase_req(no);
CREATE INDEX IF NOT EXISTS idx_pr_item ON purchase_req(item_name);
CREATE INDEX IF NOT EXISTS idx_quo_no ON quotation(no);

-- 存货计价方式配置（按存货档案 code）
CREATE TABLE IF NOT EXISTS item_cost_method (
    item          TEXT PRIMARY KEY,
    method        TEXT NOT NULL DEFAULT 'moving_average', -- moving_average/fifo/specific/standard/month_average
    standard_cost TEXT NOT NULL DEFAULT '0'
);

-- 客供料台账（受托加工的客户来料：只记数量，不进存货、不出凭证）
CREATE TABLE IF NOT EXISTS consign_doc (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL,                       -- 单号 LR/JH/TL/SH + 期间 + 序号
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    customer    TEXT NOT NULL,                       -- 客户档案 code
    kind        TEXT NOT NULL,                       -- in 来料 / out 交货 / return 退料 / loss 损耗核销
    so_id       INTEGER NOT NULL DEFAULT 0,          -- v45: 交货单可挂销售订单（受托加工的活是哪一单）
    so_no       TEXT NOT NULL DEFAULT '',            -- v45: 订单号快照，方便单据上直接看
    memo        TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT '',
    UNIQUE(no)
);
CREATE INDEX IF NOT EXISTS idx_consign_doc_cust ON consign_doc(customer);
CREATE INDEX IF NOT EXISTS idx_consign_doc_period ON consign_doc(period);

CREATE TABLE IF NOT EXISTS consign_line (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    doc_id      INTEGER NOT NULL,
    item        TEXT NOT NULL,                       -- 物料 code（客户料号也行，只要前后一致）
    item_name   TEXT NOT NULL DEFAULT '',
    unit        TEXT NOT NULL DEFAULT '',             -- ㎡/件/kg 自由文本
    qty         TEXT NOT NULL DEFAULT '0',            -- Decimal 文本，绝不写 SUM()
    batch_no    TEXT NOT NULL DEFAULT '',             -- 批次号（空 = 不分批次）
    memo        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_consign_line_doc ON consign_line(doc_id);
CREATE INDEX IF NOT EXISTS idx_consign_line_item ON consign_line(item);

-- 加工费计价规则（按面积/件计价 + 最低收费 + 加急费）
CREATE TABLE IF NOT EXISTS price_rule (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    name          TEXT NOT NULL,
    item_code     TEXT NOT NULL DEFAULT '',          -- 空 = 任意物料
    customer_code TEXT NOT NULL DEFAULT '',          -- 空 = 任意客户
    unit          TEXT NOT NULL DEFAULT '件',
    unit_price    TEXT NOT NULL DEFAULT '0',
    min_charge    TEXT NOT NULL DEFAULT '0',         -- 最低收费，0 = 不设
    rush_fee      TEXT NOT NULL DEFAULT '0',         -- 加急固定加价
    rush_rate     TEXT NOT NULL DEFAULT '0',         -- 加急加价率（%）
    effective_from TEXT NOT NULL DEFAULT '',         -- v49: 生效日期（'' = 立即）
    disabled      INTEGER NOT NULL DEFAULT 0,
    memo          TEXT NOT NULL DEFAULT '',
    -- v61：报价的税与取整。来料加工报价天天被问「含税多少」、「零头抹掉没」，
    -- 这两件事以前只能心算，算错了还得回头改单。
    tax_rate      TEXT NOT NULL DEFAULT '0',         -- 税率，小数（0.13 = 13%）
    tax_incl      INTEGER NOT NULL DEFAULT 0,        -- 单价是含税价（1）还是不含税（0）
    round_mode    TEXT NOT NULL DEFAULT '',          -- ''/down 抹零/round 四舍五入/up 进位
    round_to      TEXT NOT NULL DEFAULT '0.01'       -- 取整步长（元）：0.01/0.1/1/10
);

-- 加工费调价历史（v53）：一次改价一条，记改前改后
--
-- 为什么不留「靠 price_rule 的生效日自己看历史」：价改了以后旧行要么被覆盖、要么
-- 变成另一条规则，谁在什么时候把 0.2 改成 0.15 就查不出来了。而这正是小厂最容易
-- 吵起来的地方 —— 客户说「上个月不是这个价」，谁也拿不出凭据。
CREATE TABLE IF NOT EXISTS price_change (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    at            TEXT NOT NULL DEFAULT '',       -- 2026-11-09 14:03:11
    who           TEXT NOT NULL DEFAULT '',
    action        TEXT NOT NULL DEFAULT '',       -- 新增 / 改价 / 停用 / 启用 / 删除
    rule_id       INTEGER NOT NULL DEFAULT 0,
    name          TEXT NOT NULL DEFAULT '',
    item_code     TEXT NOT NULL DEFAULT '',
    customer_code TEXT NOT NULL DEFAULT '',
    unit          TEXT NOT NULL DEFAULT '',
    process       TEXT NOT NULL DEFAULT '',
    effective_from TEXT NOT NULL DEFAULT '',
    old_price     TEXT NOT NULL DEFAULT '',       -- 改前的单价（新增时为空）
    new_price     TEXT NOT NULL DEFAULT '',
    memo          TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_price_change_item ON price_change(item_code, id);

-- 物料计价口径与折算系数（v49）：1 个库存单位 = factor 个计价单位
--
-- 为什么不能塞进 item_unit：那张表是「1 主单位 = factor 辅助单位」的**一对**关系，
-- 而氧化厂的现实是同一个工件同时要按 只 / 米 / kg / ㎡ 报价 ——
-- 300 只 = 300 × 0.0234 ㎡，1 米型材 = 1.85 kg。四五个口径并存是常态。
CREATE TABLE IF NOT EXISTS item_calc_unit (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    item_code   TEXT NOT NULL,
    calc_unit   TEXT NOT NULL,                       -- ㎡ / 米 / kg / 只 …（与 price_rule.unit 对应）
    factor      TEXT NOT NULL DEFAULT '0',           -- 1 库存单位 = factor 计价单位
    scale       INTEGER NOT NULL DEFAULT 2,          -- 折算后保留几位（0-4）
    disabled    INTEGER NOT NULL DEFAULT 0,
    memo        TEXT NOT NULL DEFAULT '',
    UNIQUE(item_code, calc_unit)
);

-- 计件单价（工序报工的完工量 × 单价）
CREATE TABLE IF NOT EXISTS piece_rate (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    version     TEXT NOT NULL DEFAULT '',   -- v41: 工艺版本（'' = 不限版本）
    item_code   TEXT NOT NULL DEFAULT '',            -- 空 = 任意物料
    op_name     TEXT NOT NULL DEFAULT '',            -- 空 = 任意工序
    rate        TEXT NOT NULL DEFAULT '0',
    disabled    INTEGER NOT NULL DEFAULT 0,
    memo        TEXT NOT NULL DEFAULT ''
);

-- 报工流水：prod_op 只有累计值、没有期间，按期间算计件工资要靠这张表
CREATE TABLE IF NOT EXISTS prod_op_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    op_id       INTEGER NOT NULL,
    po_id       INTEGER NOT NULL DEFAULT 0,
    po_no       TEXT NOT NULL DEFAULT '',
    item_code   TEXT NOT NULL DEFAULT '',
    item_name   TEXT NOT NULL DEFAULT '',
    op_name     TEXT NOT NULL DEFAULT '',
    worker      TEXT NOT NULL DEFAULT '',
    routing_version TEXT NOT NULL DEFAULT '',  -- v41: 报工时这道工序所在的工艺版本
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL DEFAULT '',
    qty         TEXT NOT NULL DEFAULT '0',
    hours       TEXT NOT NULL DEFAULT '0'
);
CREATE INDEX IF NOT EXISTS idx_prod_op_log_period ON prod_op_log(period, worker);

-- 挂具/工装台账（氧化厂的挂具：只记数量与使用次数，不进存货、不出凭证）
CREATE TABLE IF NOT EXISTS tool_item (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    code        TEXT NOT NULL,                       -- 挂具编号（档案主键）
    name        TEXT NOT NULL DEFAULT '',
    tool_kind   TEXT NOT NULL DEFAULT '挂具',        -- 挂具/挂篮/夹具（自由文本，行业说法不一样）
    spec        TEXT NOT NULL DEFAULT '',            -- 规格（适配工件尺寸）
    unit        TEXT NOT NULL DEFAULT '套',
    life_times  INTEGER NOT NULL DEFAULT 0,          -- 额定使用次数，0=不限
    disabled    INTEGER NOT NULL DEFAULT 0,
    memo        TEXT NOT NULL DEFAULT '',
    UNIQUE(code)
);

CREATE TABLE IF NOT EXISTS tool_move (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    no          TEXT NOT NULL,                       -- 单号 GJ-{G/L/H/B}-期间-序号
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    tool_code   TEXT NOT NULL,
    customer    TEXT NOT NULL DEFAULT '',            -- 客户专用挂具（可空=通用）
    kind        TEXT NOT NULL,                       -- buy 购置 / issue 领用 / back 归还 / scrap 报废
    qty         TEXT NOT NULL DEFAULT '0',
    times       INTEGER NOT NULL DEFAULT 0,          -- 本次归还折合使用次数（寿命累计用）
    memo        TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT '',
    UNIQUE(no)
);
CREATE INDEX IF NOT EXISTS idx_tool_move_code ON tool_move(tool_code);
CREATE INDEX IF NOT EXISTS idx_tool_move_period ON tool_move(period);

-- v43: 返工件成本单。返工件是「已经做过、要再做一遍」的活，
-- 它的材料/工时不该混进原订单的成本里，否则原单单位成本虚高、差异分析也对不上。
CREATE TABLE IF NOT EXISTS rework_order(
    id          INTEGER PRIMARY KEY,
    no          TEXT NOT NULL,
    period      INTEGER NOT NULL,
    date        TEXT NOT NULL,
    po_id       INTEGER NOT NULL DEFAULT 0,          -- 原生产订单
    po_no       TEXT NOT NULL DEFAULT '',
    item_code   TEXT NOT NULL DEFAULT '',
    item_name   TEXT NOT NULL DEFAULT '',
    qty         TEXT NOT NULL DEFAULT '0',           -- 返工数量（成品件数）
    reason      TEXT NOT NULL DEFAULT '',            -- 返工原因（自由文本，给不识分类的人写备注）
    reason_code TEXT NOT NULL DEFAULT '',            -- v44: 原因分类（指向 rework_reason.code）
    dept        TEXT NOT NULL DEFAULT '',            -- v44: 责任部门/班组
    status      TEXT NOT NULL DEFAULT 'open',        -- open 进行中 / closed 已结案
    memo        TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT '',
    UNIQUE(no)
);
CREATE INDEX IF NOT EXISTS idx_rework_period ON rework_order(period);
CREATE INDEX IF NOT EXISTS idx_rework_po ON rework_order(po_id);
CREATE TABLE IF NOT EXISTS rework_cost(
    id          INTEGER PRIMARY KEY,
    rw_id       INTEGER NOT NULL,
    cost_type   TEXT NOT NULL,                       -- material 材料 / labor 人工 / overhead 制造费用
    amount      TEXT NOT NULL DEFAULT '0',
    memo        TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_rework_cost_rw ON rework_cost(rw_id);
-- v44: 返工原因分类字典。自由文本没法按原因汇总（「槽液不好」和「槽液」是两行），
-- 所以要一张小字典把原因规范化；责任部门同理，用文本但按值分组。
CREATE TABLE IF NOT EXISTS rework_reason(
    id          INTEGER PRIMARY KEY,
    code        TEXT NOT NULL,                       -- 分类编码（SLUG/YJ/KH…）
    name        TEXT NOT NULL DEFAULT '',
    disabled    INTEGER NOT NULL DEFAULT 0,
    memo        TEXT NOT NULL DEFAULT '',
    UNIQUE(code)
);
-- v46: 月份利润分析表的行（厂里自己那张表的样子）。
--
-- 小厂不按会计准则的科目结构看利润，他们看的是一张固定的费用清单：
-- 厂租、电费、水费、化工、染料封闭剂、工资、包装材料、货车运输费……
-- 这些名目在标准科目表里对不上（「化工」不是一个科目），所以把「行」
-- 做成数据：每行挂若干科目编码，金额 = 这些科目本期发生额之和。
-- 要改口径就改这一行的科目，不用改代码。
CREATE TABLE IF NOT EXISTS profit_sheet_row(
    id          INTEGER PRIMARY KEY,
    seq         INTEGER NOT NULL,                    -- 序号（照抄厂里那张表）
    label       TEXT NOT NULL,                       -- 科目（行名）
    hint        TEXT NOT NULL DEFAULT '',            -- 备注（含哪些内容）
    kind        TEXT NOT NULL DEFAULT 'expense',     -- revenue / expense
    accounts    TEXT NOT NULL DEFAULT '',            -- 挂的科目编码，逗号分隔
    disabled    INTEGER NOT NULL DEFAULT 0,
    UNIQUE(seq)
);

-- ===========================================================================
-- v47：电费/水费充值台账（充值只是预付，抄表才转成本）
-- ===========================================================================
CREATE TABLE IF NOT EXISTS meter_reading (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL DEFAULT 'electric',
    meter_no    TEXT NOT NULL DEFAULT '',
    period      INTEGER NOT NULL,
    read_date   TEXT NOT NULL,
    qty         TEXT NOT NULL DEFAULT '0',
    unit_price  TEXT NOT NULL DEFAULT '0',
    amount_incl TEXT NOT NULL DEFAULT '0',
    tax_rate    TEXT NOT NULL DEFAULT '0.13',
    voucher_id  INTEGER NOT NULL DEFAULT 0,
    memo        TEXT NOT NULL DEFAULT '',
    created_by  TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_meter_period ON meter_reading(period, kind);

"#;

/// v1 → v2 需要新增到既有表上的列
///
/// 老账套升级时 `CREATE TABLE IF NOT EXISTS` 不会补列，所以要显式 ALTER。
/// 每条都先探测列是否存在，重复执行安全。
const MIGRATE_V2: &[(&str, &str, &str)] = &[
    ("user", "pwd_changed_at", "TEXT NOT NULL DEFAULT ''"),
    ("user", "must_change_pwd", "INTEGER NOT NULL DEFAULT 0"),
    ("user", "locked_until", "TEXT"),
    ("user", "last_login_at", "TEXT NOT NULL DEFAULT ''"),
    ("user", "data_scope_json", "TEXT NOT NULL DEFAULT '{}'"),
    ("voucher_template", "freq", "TEXT NOT NULL DEFAULT ''"),
    (
        "voucher_template",
        "start_period",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "voucher_template",
        "end_period",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "voucher_template",
        "last_period",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("voucher_template", "active", "INTEGER NOT NULL DEFAULT 0"),
];

/// v2 → v3：自动转账补对方科目
const MIGRATE_V3: &[(&str, &str, &str)] = &[
    (
        "auto_transfer",
        "offset_account",
        "TEXT NOT NULL DEFAULT ''",
    ),
    ("payroll", "additional", "TEXT NOT NULL DEFAULT '0'"),
];

/// v4 → v5：账号设备绑定
const MIGRATE_V5: &[(&str, &str, &str)] = &[
    ("user", "device_id", "TEXT NOT NULL DEFAULT ''"),
    ("user", "device_name", "TEXT NOT NULL DEFAULT ''"),
];

/// **v35 新增的列**（`SCHEMA_VERSION` = 35 这一版引入的）。
///
/// 为什么单独成一张表，而不是继续塞进 `MIGRATE_V6`：
/// 那张清单是**累积**的（v6 时代到 v34 的列都在里面），机器没法从中区分
/// 「这一版新增的列」和「早就存在的列」—— 而这两者的风险完全不同。
///
/// 风险规则（已两次在生产咬人，务必读）：
///
/// > `CREATE TABLE IF NOT EXISTS` 对**已存在**的表不生效。所以老账套上
/// > `po_receipt` 保持旧结构（没有 `item_code`），而 DDL 里紧跟着的
/// > `CREATE INDEX ... (po_id, item_code)` 引用了一个不存在的列
/// > → DDL 报错 → 整个 `init` 事务回滚 → **迁移静默不生效**、版本号停在旧值
/// > → 账套随后被新代码按新结构查询，首个收货请求报 `no such column: item_code`。
///
/// 全新账套不会暴露（表由 DDL 新建、自带新列），所以全量测试与 E2E 全绿也照样漏
/// —— **只有升级上来的旧账套会炸**。
///
/// 因此本清单有两个配套约束，由测试强制（见 `mod tests`）：
/// 1. **DDL 里不得有索引引用本清单里的列** —— 索引必须建在 `migrate_generic` 之后
/// 2. 老结构账套跑 `init` 必须成功补齐本清单的列与索引
///
/// 每次抬 `SCHEMA_VERSION` 时，把新列加到这里。
const MIGRATE_V35: &[(&str, &str, &str)] = &[
    // 收货分行。旧数据 item_code='' 表示「整单收货」，金额仍按订购量占比
    // 折算（与升级前完全一致），新数据可精确到行。
    //
    // 代价：同一张 PO 内物料编码必须唯一 —— `po_save` 会强制校验。
    // 用物料编码而**不是** po_line.id：`po_save` 会 DELETE FROM po_line 再重插，
    // 行 id 每次编辑都会变，引用它会让历史收货在订单被编辑后指向别的行。
    ("po_receipt", "item_code", "TEXT NOT NULL DEFAULT ''"),
    // 收进哪个仓库（ERPNext / Odoo 的 Purchase Receipt 都是行级带仓库）
    ("po_receipt", "warehouse", "TEXT NOT NULL DEFAULT ''"),
];

/// V36：性能优化索引（见 schema.rs DDL 新增 CREATE INDEX）
/// 这些索引对应的列大多是早已存在的（如 po_id/so_id/batch_no 等），
/// 只需在旧账套上补建索引即可；不新增列，故清单为空。
const MIGRATE_V36: &[(&str, &str, &str)] = &[];

/// V37：资金账户辅助编码（bank=B01/B02/WECHAT 等），给 receipt_doc/fund_transfer
/// 加 bank 列，以支持多银行+微信作为现金。
const MIGRATE_V37: &[(&str, &str, &str)] = &[
    ("receipt_doc", "bank", "TEXT NOT NULL DEFAULT ''"),
    ("fund_transfer", "bank", "TEXT NOT NULL DEFAULT ''"),
];

/// V38：收付款单跨方对冲（cross_party/cross_amount），给 receipt_doc
/// 加跨方往来单位与金额列，以支持客户付款/付供应商不一一对应、对冲相抵。
const MIGRATE_V38: &[(&str, &str, &str)] = &[
    ("receipt_doc", "cross_party", "TEXT NOT NULL DEFAULT ''"),
    ("receipt_doc", "cross_amount", "TEXT NOT NULL DEFAULT '0'"),
];

/// V41：计件单价分工艺版本。
///
/// `piece_rate` 原来只有「物料 + 工序名」，工艺改版（同物料同工序换了单价）以后，
/// 老订单的报工与新版报工会按同一条单价算 —— 要么多算要么少算。加了 `version`
/// 之后规则可以钉到具体版本，留空仍是「不限版本」。
///
/// `prod_op_log` 同步记下报工那一刻的工艺版本，否则事后无法判断这条流水该按哪版单价算。
const MIGRATE_V41: &[(&str, &str, &str)] = &[
    ("piece_rate", "version", "TEXT NOT NULL DEFAULT ''"),
    ("prod_op_log", "routing_version", "TEXT NOT NULL DEFAULT ''"),
];

/// V42：生产订单记下「按哪一版工艺排产」。
///
/// 同一物料可以有多版工艺（见 MIGRATE_V41 的计件单价分版本）。在建单那一刻
/// 选了哪一版，工序清单就按哪一版生成、报工流水的版本也跟着定下来。不记这一列，
/// 事后重生成工序只能退回默认版本，报工记的版本就与当初排产的那一版对不上。
/// v44：返工单补「原因分类」与「责任部门」，让返工成本能按原因/部门汇总
/// **v49 新增的列**：单价生效日期。
///
/// 加这一列是为了「提前录下一版价」：客户 3 月 1 日调价，2 月里就能录进去，
/// 旧单仍按旧价 —— 判定靠 `effective_from`，不靠人去记住改回来。
const MIGRATE_V49: &[(&str, &str, &str)] =
    &[("price_rule", "effective_from", "TEXT NOT NULL DEFAULT ''")];

/// v50：单价规则加「工艺档」（普通氧化 / 硬质氧化 / 导电氧化 / 本色 / 黑色……）。
///
/// 同一物料、同一客户、同一口径，换个表面处理就是另一个价 —— 没有这一列，
/// 只能靠规则名称区分，矩阵里看着像重复录入，报价时还挑不出来。
/// 空串 = 不分档（老数据与「所有档位同价」都用它）。
const MIGRATE_V50: &[(&str, &str, &str)] = &[("price_rule", "process", "TEXT NOT NULL DEFAULT ''")];

/// v51：单价规则加「规格档」（按尺寸分段定价）。
///
/// 氧化厂常见：「规格 200cm 以下 0.2 元/件，200cm 以上 1.5 元/米」—— 短件按件、
/// 长料按米，**连计价口径都跟着变**。所以区间和口径要一起存在规则上：
///
/// - `band_dim`：拿哪一维比（`max` 最长边 / `min` 最短边 / `first` 第一维 / `area` 面积）；
///   空串 = 不分档。
/// - `band_from` / `band_to`：区间上下限，单位 **cm**，空串 = 不限（「200 以下」只填 to）。
///
/// 判定含端点：`band_to = '200'` 表示 200 及以下，与客户说的「含 200」一致。
const MIGRATE_V51: &[(&str, &str, &str)] = &[
    ("price_rule", "band_dim", "TEXT NOT NULL DEFAULT ''"),
    ("price_rule", "band_from", "TEXT NOT NULL DEFAULT ''"),
    ("price_rule", "band_to", "TEXT NOT NULL DEFAULT ''"),
];

/// v52：加工费按**数量**分档（500 件以下一个价、以上一个价）。
///
/// 与 `band_*`（按规格分档）并列，判定时两条都参与：规格档看「这一件多大」，
/// 数量档看「这一批多少」—— 小批量要调机、大批量摊薄，本来就是两个维度。
/// 空串 = 不限，含端点；比较对象是**计价数量**（要乘单价的那个数）。
const MIGRATE_V52: &[(&str, &str, &str)] = &[
    ("price_rule", "qty_from", "TEXT NOT NULL DEFAULT ''"),
    ("price_rule", "qty_to", "TEXT NOT NULL DEFAULT ''"),
];

/// v54：报价单记下「这个价是怎么算出来的」（规格 / 口径 / 工艺档 / 计价数量 / 用了哪条价）。
///
/// `unit_price` 早就在单子上，但那只是一个数。客户问「这 0.28 怎么来的」，
/// 得答得出「按 1250*250*3 折成 0.3125 ㎡，用 12 元/㎡ 那条价」——
/// 而且价目表以后怎么调，这张单子上的数都不该跟着变（报价单是当时的口头承诺）。
const MIGRATE_V54: &[(&str, &str, &str)] = &[
    ("quotation", "spec", "TEXT NOT NULL DEFAULT ''"),
    ("quotation", "calc_unit", "TEXT NOT NULL DEFAULT ''"),
    ("quotation", "process", "TEXT NOT NULL DEFAULT ''"),
    ("quotation", "calc_qty", "TEXT NOT NULL DEFAULT ''"),
    ("quotation", "rule_id", "INTEGER NOT NULL DEFAULT 0"),
];

/// v59：发票识别留痕 + 银行流水内容指纹。
///
/// 背景：电子发票（PDF / XML / 图片二维码）与银行流水（CSV）都从外部文件带进来，
/// 以前只能靠人手誊一遍。补齐这两组列之后：
/// - 发票知道「这条记录是解析来的还是手填的、原文是什么、识别引擎和置信度多少、
///   要不要人工复核」，出问题时能回溯，不用怀疑账里凭空多了张票；
/// - 银行流水有了内容指纹，重叠区间重复导入同一段流水不会重复入账（银行导出
///   常常带前后几天重叠）。
///
/// 全部是纯加列，没有索引引用它们——所以 `MIGRATE_V59` 放 `migrate_generic` 里
/// 照常补列即可，不需要在 `init` 里另建索引。
///
/// 幂等：列已存在就跳过（全新账套 DDL 已含这些列）。
const MIGRATE_V59: &[(&str, &str, &str)] = &[
    ("invoice", "parse_channel", "TEXT NOT NULL DEFAULT ''"),
    ("invoice", "raw_text", "TEXT NOT NULL DEFAULT ''"),
    ("invoice", "engine", "TEXT NOT NULL DEFAULT ''"),
    ("invoice", "confidence", "TEXT NOT NULL DEFAULT '0'"),
    ("invoice", "needs_review", "INTEGER NOT NULL DEFAULT 0"),
    ("invoice", "buyer_tax_no", "TEXT NOT NULL DEFAULT ''"),
    ("invoice", "seller_tax_no", "TEXT NOT NULL DEFAULT ''"),
    ("invoice", "item_summary", "TEXT NOT NULL DEFAULT ''"),
    (
        "bank_statement",
        "statement_hash",
        "TEXT NOT NULL DEFAULT ''",
    ),
];

/// v60 → v61：加工费报价补「税」与「取整」四个字段
///
/// 来料加工的报价单每天都在回答两个问题：「含税一共多少」「零头抹了没」。
/// 以前这两件事都不在账里 —— 报价只是「数量 × 单价」，税率靠嘴说，
/// 抹零靠手算，算错了要回头改单，而且改完谁也说不清当初怎么算的。
///
/// 四列都是纯加列、没有索引引用它们，所以走 `migrate_generic` 即可。
/// `round_to` 默认 `0.01`：`round_mode` 非空时它才是步长；模式为空时
/// 一律不取整（见 `processfee::apply_round`），所以默认值不影响老规则。
const MIGRATE_V61: &[(&str, &str, &str)] = &[
    ("price_rule", "tax_rate", "TEXT NOT NULL DEFAULT '0'"),
    ("price_rule", "tax_incl", "INTEGER NOT NULL DEFAULT 0"),
    ("price_rule", "round_mode", "TEXT NOT NULL DEFAULT ''"),
    ("price_rule", "round_to", "TEXT NOT NULL DEFAULT '0.01'"),
];

/// v61 → v62：报价单多行明细 + 单据级税与合计。
///
/// 纯加列（不进 `MIGRATE_V35` 那套），所以走 `migrate_generic`；
/// `quotation_line` 表的建表与索引在 `migrate_v62` 里兜旧账套。
const MIGRATE_V62: &[(&str, &str, &str)] = &[
    ("quotation", "total_amount", "TEXT NOT NULL DEFAULT '0'"),
    ("quotation", "total_tax", "TEXT NOT NULL DEFAULT '0'"),
    ("quotation", "total_incl", "TEXT NOT NULL DEFAULT '0'"),
    ("quotation", "valid_until", "TEXT NOT NULL DEFAULT ''"),
    ("quotation", "round_mode", "TEXT NOT NULL DEFAULT ''"),
    ("quotation", "round_to", "TEXT NOT NULL DEFAULT '0.01'"),
];

const MIGRATE_V45: &[(&str, &str, &str)] = &[
    ("consign_doc", "so_id", "INTEGER NOT NULL DEFAULT 0"),
    ("consign_doc", "so_no", "TEXT NOT NULL DEFAULT ''"),
];

const MIGRATE_V44: &[(&str, &str, &str)] = &[
    ("rework_order", "reason_code", "TEXT NOT NULL DEFAULT ''"),
    ("rework_order", "dept", "TEXT NOT NULL DEFAULT ''"),
];

const MIGRATE_V42: &[(&str, &str, &str)] = &[(
    "production_order",
    "routing_version",
    "TEXT NOT NULL DEFAULT ''",
)];

/// v5 → v6：供应链深化（采购订单 / 销售订单 / BOM / 生产订单）
const MIGRATE_V6: &[(&str, &str, &str)] = &[
    // 采购订单表
    ("purchase_order", "id", "INTEGER PRIMARY KEY AUTOINCREMENT"),
    ("purchase_order", "no", "TEXT NOT NULL UNIQUE"),
    (
        "purchase_order",
        "supplier_code",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "purchase_order",
        "supplier_name",
        "TEXT NOT NULL DEFAULT ''",
    ),
    ("purchase_order", "status", "TEXT NOT NULL DEFAULT 'draft'"),
    (
        "purchase_order",
        "total_amount",
        "TEXT NOT NULL DEFAULT '0'",
    ),
    ("purchase_order", "total_tax", "TEXT NOT NULL DEFAULT '0'"),
    ("purchase_order", "prepared_by", "TEXT NOT NULL DEFAULT ''"),
    ("purchase_order", "memo", "TEXT NOT NULL DEFAULT ''"),
    ("purchase_order", "created_at", "TEXT NOT NULL DEFAULT ''"),
    ("purchase_order", "updated_at", "TEXT NOT NULL DEFAULT ''"),
    // 采购订单行表
    ("po_line", "id", "INTEGER PRIMARY KEY AUTOINCREMENT"),
    ("po_line", "po_id", "INTEGER NOT NULL"),
    ("po_line", "item_code", "TEXT NOT NULL"),
    ("po_line", "item_name", "TEXT NOT NULL DEFAULT ''"),
    ("po_line", "qty_ordered", "TEXT NOT NULL DEFAULT '0'"),
    ("po_line", "unit_price", "TEXT NOT NULL DEFAULT '0'"),
    ("po_line", "tax_rate", "TEXT NOT NULL DEFAULT '0'"),
    ("po_line", "amount", "TEXT NOT NULL DEFAULT '0'"),
    ("po_line", "tax_amount", "TEXT NOT NULL DEFAULT '0'"),
    ("po_line", "memo", "TEXT NOT NULL DEFAULT ''"),
    // 到岸成本表
    ("landed_cost", "id", "INTEGER PRIMARY KEY AUTOINCREMENT"),
    ("landed_cost", "no", "TEXT NOT NULL UNIQUE"),
    ("landed_cost", "period", "INTEGER NOT NULL"),
    ("landed_cost", "date", "TEXT NOT NULL"),
    ("landed_cost", "supplier_code", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "supplier_name", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "basis", "TEXT NOT NULL DEFAULT 'amount'"),
    ("landed_cost", "freight", "TEXT NOT NULL DEFAULT '0'"),
    ("landed_cost", "duty", "TEXT NOT NULL DEFAULT '0'"),
    ("landed_cost", "insurance", "TEXT NOT NULL DEFAULT '0'"),
    ("landed_cost", "clearing", "TEXT NOT NULL DEFAULT '0'"),
    ("landed_cost", "other", "TEXT NOT NULL DEFAULT '0'"),
    ("landed_cost", "dr_account", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "cr_account", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "bank_account", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "expense_account", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "status", "TEXT NOT NULL DEFAULT 'draft'"),
    ("landed_cost", "voucher_id", "INTEGER NOT NULL DEFAULT 0"),
    ("landed_cost", "memo", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "prepared_by", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "created_at", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost", "updated_at", "TEXT NOT NULL DEFAULT ''"),
    // 凭证更正链：voucher 是 v1 老表，不在迁移清单里，所以这里要显式补。
    // 不补的话旧账套上 `amend` 会直接报「no such column: amends_id」——
    // 而 CREATE TABLE IF NOT EXISTS 不会给已存在的表加列。
    // （注：v34 加的列，见 SCHEMA_VERSION 的历史；v35 的列在 MIGRATE_V35）
    ("voucher", "amends_id", "INTEGER NOT NULL DEFAULT 0"),
    ("voucher", "amended_by", "INTEGER NOT NULL DEFAULT 0"),
    ("voucher", "amend_reason", "TEXT NOT NULL DEFAULT ''"),
    // 到岸成本明细
    (
        "landed_cost_item",
        "id",
        "INTEGER PRIMARY KEY AUTOINCREMENT",
    ),
    ("landed_cost_item", "lcv_id", "INTEGER NOT NULL"),
    ("landed_cost_item", "po_id", "INTEGER NOT NULL"),
    ("landed_cost_item", "item_code", "TEXT NOT NULL"),
    ("landed_cost_item", "item_name", "TEXT NOT NULL DEFAULT ''"),
    ("landed_cost_item", "qty", "TEXT NOT NULL DEFAULT '0'"),
    ("landed_cost_item", "weight", "TEXT NOT NULL DEFAULT '0'"),
    ("landed_cost_item", "amount", "TEXT NOT NULL DEFAULT '0'"),
    (
        "landed_cost_item",
        "manual_amount",
        "TEXT NOT NULL DEFAULT '0'",
    ),
    ("landed_cost_item", "allocated", "TEXT NOT NULL DEFAULT '0'"),
    ("landed_cost_item", "to_stock", "TEXT NOT NULL DEFAULT '0'"),
    (
        "landed_cost_item",
        "to_expense",
        "TEXT NOT NULL DEFAULT '0'",
    ),
    ("landed_cost_item", "memo", "TEXT NOT NULL DEFAULT ''"),
    // 销售订单表
    ("sales_order", "id", "INTEGER PRIMARY KEY AUTOINCREMENT"),
    ("sales_order", "no", "TEXT NOT NULL UNIQUE"),
    ("sales_order", "customer_code", "TEXT NOT NULL DEFAULT ''"),
    ("sales_order", "customer_name", "TEXT NOT NULL DEFAULT ''"),
    ("sales_order", "status", "TEXT NOT NULL DEFAULT 'draft'"),
    ("sales_order", "total_amount", "TEXT NOT NULL DEFAULT '0'"),
    ("sales_order", "total_tax", "TEXT NOT NULL DEFAULT '0'"),
    ("sales_order", "prepared_by", "TEXT NOT NULL DEFAULT ''"),
    ("sales_order", "memo", "TEXT NOT NULL DEFAULT ''"),
    ("sales_order", "created_at", "TEXT NOT NULL DEFAULT ''"),
    ("sales_order", "updated_at", "TEXT NOT NULL DEFAULT ''"),
    // 销售订单行表
    ("so_line", "id", "INTEGER PRIMARY KEY AUTOINCREMENT"),
    ("so_line", "so_id", "INTEGER NOT NULL"),
    ("so_line", "item_code", "TEXT NOT NULL"),
    ("so_line", "item_name", "TEXT NOT NULL DEFAULT ''"),
    ("so_line", "qty_ordered", "TEXT NOT NULL DEFAULT '0'"),
    ("so_line", "unit_price", "TEXT NOT NULL DEFAULT '0'"),
    ("so_line", "tax_rate", "TEXT NOT NULL DEFAULT '0'"),
    ("so_line", "amount", "TEXT NOT NULL DEFAULT '0'"),
    ("so_line", "tax_amount", "TEXT NOT NULL DEFAULT '0'"),
    ("so_line", "memo", "TEXT NOT NULL DEFAULT ''"),
    // BOM表
    ("bom", "id", "INTEGER PRIMARY KEY AUTOINCREMENT"),
    ("bom", "parent_code", "TEXT NOT NULL"),
    ("bom", "child_code", "TEXT NOT NULL"),
    ("bom", "qty", "TEXT NOT NULL DEFAULT '1'"),
    ("bom", "loss_rate", "TEXT NOT NULL DEFAULT '0'"),
    ("bom", "seq", "INTEGER NOT NULL DEFAULT 0"),
    // 生产订单表
    (
        "production_order",
        "id",
        "INTEGER PRIMARY KEY AUTOINCREMENT",
    ),
    ("production_order", "no", "TEXT NOT NULL UNIQUE"),
    ("production_order", "item_code", "TEXT NOT NULL"),
    ("production_order", "item_name", "TEXT NOT NULL"),
    (
        "production_order",
        "planned_qty",
        "TEXT NOT NULL DEFAULT '0'",
    ),
    (
        "production_order",
        "completed_qty",
        "TEXT NOT NULL DEFAULT '0'",
    ),
    (
        "production_order",
        "status",
        "TEXT NOT NULL DEFAULT 'draft'",
    ),
    (
        "production_order",
        "work_center",
        "TEXT NOT NULL DEFAULT ''",
    ),
    // 来源销售订单：0 = 独立建单（备货/MRP 建议）。有了它才能回答
    // 「这批货是哪张销售订单要的」——否则产销之间在数据上是断的，
    // 生产完了也只能靠人肉记忆去对上订单。
    ("production_order", "so_id", "INTEGER NOT NULL DEFAULT 0"),
    (
        "production_order",
        "prepared_by",
        "TEXT NOT NULL DEFAULT ''",
    ),
    ("production_order", "memo", "TEXT NOT NULL DEFAULT ''"),
    ("production_order", "created_at", "TEXT NOT NULL DEFAULT ''"),
    ("production_order", "updated_at", "TEXT NOT NULL DEFAULT ''"),
];

/// v6 → v7：深度制造（工艺路线 / MRP / 工序报工）+ 管理会计（预算多版本 /
/// 报表附注 / 审批流 / 电子档案）。这些全是新表，DDL 的 IF NOT EXISTS 已覆盖。
/// 唯一需要迁移的是 budget 表：UNIQUE 约束从 (period,account,dept) 扩展为
/// (period,account,dept,version)，SQLite 的 ALTER 改不了约束，必须重建表。
///
/// 其他 v7 新表（routing / prod_op / item_plan / mrp_result / budget_version /
/// report_note / approval / approval_step / e_archive）由 DDL 的
/// `CREATE TABLE IF NOT EXISTS` 在 init 时自动创建。
/// v6 → v7：重建 budget 表以支持多版本
fn migrate_v7(conn: &Connection) -> Result<(), DbError> {
    if column_exists(conn, "budget", "version")? {
        return Ok(()); // 已是新结构
    }
    conn.execute_batch(
        "CREATE TABLE budget_new (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            period      INTEGER NOT NULL,
            account_code TEXT NOT NULL,
            dept        TEXT NOT NULL DEFAULT '',
            amount      TEXT NOT NULL DEFAULT '0',
            memo        TEXT NOT NULL DEFAULT '',
            version     TEXT NOT NULL DEFAULT '',
            UNIQUE(period, account_code, dept, version)
         );
         INSERT INTO budget_new(id,period,account_code,dept,amount,memo,version)
             SELECT id,period,account_code,dept,amount,memo,'' FROM budget;
         DROP TABLE budget;
         ALTER TABLE budget_new RENAME TO budget;
         CREATE INDEX IF NOT EXISTS idx_budget_period ON budget(period);",
    )?;
    Ok(())
}

/// v7 → v8：库存盘点表（新表，DDL 覆盖）+ stock_move 补批次列
const MIGRATE_V8: &[(&str, &str, &str)] = &[("stock_move", "batch_no", "TEXT NOT NULL DEFAULT ''")];

/// v16 → v17：用户权限逐项覆盖（deny_perms_json）
const MIGRATE_V17: &[(&str, &str, &str)] =
    &[("user", "deny_perms_json", "TEXT NOT NULL DEFAULT '[]'")];

/// v18 → v19：资金台账挂凭证（票据/融资与总账联动，出纳资金台账可追溯到账务）
const MIGRATE_V19: &[(&str, &str, &str)] = &[
    ("bill", "voucher_id", "INTEGER"),
    ("loan", "voucher_id", "INTEGER"),
    ("loan", "settle_voucher_id", "INTEGER"),
    ("loan", "settle_date", "TEXT"),
];

/// v19 → v20：工资发放/社保缴纳凭证回链（发放状态可见）
const MIGRATE_V20: &[(&str, &str, &str)] = &[
    ("payroll", "paid_voucher_id", "INTEGER"),
    ("payroll", "social_voucher_id", "INTEGER"),
];

/// v20 → v21：兼任岗位（多角色）。有效权限 = 主岗位 + roles_json 并集 − deny。
const MIGRATE_V21: &[(&str, &str, &str)] = &[("user", "roles_json", "TEXT NOT NULL DEFAULT '[]'")];

/// v21 → v22：收付款单审核流（历史单据均已生成凭证 → 默认 'audited'）；
/// 存货盘点两张新表由 DDL 直接建（每次 migrate 都会执行 CREATE IF NOT EXISTS）。
const MIGRATE_V22: &[(&str, &str, &str)] =
    &[("receipt_doc", "status", "TEXT NOT NULL DEFAULT 'audited'")];

/// v22 → v23：委外加工（生产订单加 委外类型 与 供应商 两组列）
const MIGRATE_V23: &[(&str, &str, &str)] = &[
    (
        "production_order",
        "order_kind",
        "TEXT NOT NULL DEFAULT 'inhouse'",
    ),
    (
        "production_order",
        "supplier_code",
        "TEXT NOT NULL DEFAULT ''",
    ),
    (
        "production_order",
        "supplier_name",
        "TEXT NOT NULL DEFAULT ''",
    ),
];

/// v23 → v24：来料检验状态机（stock_move.qc_status：''可用 / pending待检 / quarantine隔离）
const MIGRATE_V24: &[(&str, &str, &str)] =
    &[("stock_move", "qc_status", "TEXT NOT NULL DEFAULT ''")];

/// v24 → v25：批次盘点（inv_count_line.batch_no：空 = 整仓口径，向后兼容）
const MIGRATE_V25: &[(&str, &str, &str)] =
    &[("inv_count_line", "batch_no", "TEXT NOT NULL DEFAULT ''")];

/// v30 → v31：工序检验点（routing.qc_required；prod_qc 为纯新表走 DDL）
const MIGRATE_V31: &[(&str, &str, &str)] =
    &[("routing", "qc_required", "INTEGER NOT NULL DEFAULT 0")];

/// v25 → v26：细排计划日期（production_order.plan_start/plan_end）
const MIGRATE_V26: &[(&str, &str, &str)] = &[
    ("production_order", "plan_start", "TEXT NOT NULL DEFAULT ''"),
    ("production_order", "plan_end", "TEXT NOT NULL DEFAULT ''"),
];

/// v8 → v9：BOM 表 UNIQUE 从 (parent,child) 扩展为 (parent,child,version)，
fn migrate_v9(conn: &Connection) -> Result<(), DbError> {
    if column_exists(conn, "bom", "version")? {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE bom_new (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            parent_code TEXT NOT NULL,
            child_code  TEXT NOT NULL,
            version     TEXT NOT NULL DEFAULT '',
            qty         TEXT NOT NULL DEFAULT '1',
            loss_rate   TEXT NOT NULL DEFAULT '0',
            seq         INTEGER NOT NULL DEFAULT 0,
            UNIQUE(parent_code, child_code, version)
         );
         INSERT INTO bom_new(id,parent_code,child_code,version,qty,loss_rate,seq)
             SELECT id,parent_code,child_code,'',qty,loss_rate,seq FROM bom;
         DROP TABLE bom;
         ALTER TABLE bom_new RENAME TO bom;
         CREATE INDEX IF NOT EXISTS idx_bom_parent ON bom(parent_code);",
    )?;
    Ok(())
}

/// v9 → v10 补列：prod_op 派工工人。
///
/// 与 [`migrate_v10`] 的 routing 重建是**两件互不依赖的事**，必须各自独立判存：
/// 早先把补列挂在 `if column_exists(conn,"routing","version") { return }` 之后，
/// 于是 `routing.version` 已存在的账套永远拿不到 `prod_op.worker`，
/// 之后每个 `prod_op_*` 查询都报 "no such column: worker"。
const MIGRATE_V10: &[(&str, &str, &str)] = &[("prod_op", "worker", "TEXT NOT NULL DEFAULT ''")];

/// v9 → v10：routing 表 UNIQUE 从 (item_code,seq) 扩展为 (item_code,version,seq)，需重建。
fn migrate_v10(conn: &Connection) -> Result<(), DbError> {
    if column_exists(conn, "routing", "version")? {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE routing_new (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            item_code   TEXT NOT NULL,
            version     TEXT NOT NULL DEFAULT '',
            seq         INTEGER NOT NULL DEFAULT 0,
            op_code     TEXT NOT NULL DEFAULT '',
            op_name     TEXT NOT NULL DEFAULT '',
            work_center TEXT NOT NULL DEFAULT '',
            std_hours   TEXT NOT NULL DEFAULT '0',
            rate        TEXT NOT NULL DEFAULT '0',
            UNIQUE(item_code, version, seq)
         );
         INSERT INTO routing_new(id,item_code,version,seq,op_code,op_name,work_center,std_hours,rate)
             SELECT id,item_code,'',seq,op_code,op_name,work_center,std_hours,rate FROM routing;
         DROP TABLE routing;
         ALTER TABLE routing_new RENAME TO routing;
         CREATE INDEX IF NOT EXISTS idx_routing_item ON routing(item_code, version);",
    )?;
    Ok(())
}

/// 表上是否已有引用指定列的 FOREIGN KEY（迁移判存用）
fn has_fk(conn: &Connection, table: &str, column: &str) -> Result<bool, DbError> {
    let mut st = conn.prepare(&format!("PRAGMA foreign_key_list({table})"))?;
    let mut rows = st.query([])?;
    while let Some(r) = rows.next()? {
        if r.get::<_, String>(3)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// v17 → v18：给核销与银行勾对补外键。
///
/// `settle_record.from_entry/to_entry`、`bank_statement.entry_id` 指向
/// `voucher_entry(id)`，但此前没有外键：凭证保存会整表 DELETE 再插入分录，
/// 删除凭证会级联删分录——两处引用都会变成指向不存在行的"悬空引用"，
/// 表现为核销静默消失、银行流水显示已勾对但挂空。
/// SQLite 不支持 ALTER 加外键，只能重建表。
fn migrate_v18(conn: &Connection) -> Result<(), DbError> {
    let bank_done = has_fk(conn, "bank_statement", "entry_id")?;
    let settle_done = has_fk(conn, "settle_record", "from_entry")?;
    if bank_done && settle_done {
        return Ok(());
    }
    // 重建前先清掉历史悬空引用，否则带外键的新表会拒绝那些行
    conn.execute_batch(
        "UPDATE bank_statement SET entry_id=NULL, matched_at=NULL, matched_by=NULL
           WHERE entry_id IS NOT NULL
             AND entry_id NOT IN (SELECT id FROM voucher_entry);
         DELETE FROM settle_record
           WHERE from_entry NOT IN (SELECT id FROM voucher_entry)
              OR to_entry NOT IN (SELECT id FROM voucher_entry);",
    )?;
    if !bank_done {
        conn.execute_batch(
            "CREATE TABLE bank_statement_new (
                id           INTEGER PRIMARY KEY AUTOINCREMENT,
                period       INTEGER NOT NULL,
                account_code TEXT NOT NULL,
                biz_date     TEXT NOT NULL,
                summary      TEXT NOT NULL DEFAULT '',
                settle_no    TEXT NOT NULL DEFAULT '',
                debit        TEXT NOT NULL DEFAULT '0',
                credit       TEXT NOT NULL DEFAULT '0',
                balance      TEXT NOT NULL DEFAULT '0',
                entry_id     INTEGER REFERENCES voucher_entry(id) ON DELETE SET NULL,
                matched_at   TEXT,
                matched_by   TEXT
             );
             INSERT INTO bank_statement_new SELECT * FROM bank_statement;
             DROP TABLE bank_statement;
             ALTER TABLE bank_statement_new RENAME TO bank_statement;
             CREATE INDEX IF NOT EXISTS idx_stmt_period ON bank_statement(period, account_code);
             CREATE INDEX IF NOT EXISTS idx_stmt_entry  ON bank_statement(entry_id);",
        )?;
    }
    if !settle_done {
        conn.execute_batch(
            "CREATE TABLE settle_record_new (
                id           INTEGER PRIMARY KEY AUTOINCREMENT,
                period       INTEGER NOT NULL,
                account_code TEXT NOT NULL,
                aux_key      TEXT NOT NULL DEFAULT '',
                from_entry   INTEGER NOT NULL REFERENCES voucher_entry(id) ON DELETE CASCADE,
                to_entry     INTEGER NOT NULL REFERENCES voucher_entry(id) ON DELETE CASCADE,
                amount       TEXT NOT NULL,
                settled_by   TEXT NOT NULL DEFAULT '',
                settled_at   TEXT NOT NULL DEFAULT '',
                UNIQUE(from_entry, to_entry)
             );
             INSERT INTO settle_record_new SELECT * FROM settle_record;
             DROP TABLE settle_record;
             ALTER TABLE settle_record_new RENAME TO settle_record;
             CREATE INDEX IF NOT EXISTS idx_settle_entry ON settle_record(from_entry, to_entry);",
        )?;
    }
    Ok(())
}

/// DDL 里声明的全部表名（进程内解析一次并缓存）。
fn ddl_tables() -> &'static [String] {
    static TABLES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    TABLES.get_or_init(|| {
        const MARK: &str = "CREATE TABLE IF NOT EXISTS ";
        let mut out = Vec::new();
        let mut rest = DDL;
        while let Some(i) = rest.find(MARK) {
            let after = &rest[i + MARK.len()..];
            let name: String = after
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '(')
                .collect();
            if name.is_empty() {
                break;
            }
            out.push(name.clone());
            rest = &after[name.len()..];
        }
        out
    })
}

/// DDL 声明的表是否都已存在。
///
/// 不能只凭 SCHEMA_VERSION 判断：历史上 `invoice`（5e1efc1）和 `prod_cost`
/// （9b84d95）都是只往 DDL 加表、没升版本号，靠每次 open 跑 DDL 才补上。
/// 这条查询是只读的，不占写锁。
fn tables_complete(conn: &Connection) -> Result<bool, DbError> {
    let mut st = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
    let have: std::collections::HashSet<String> = st
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    Ok(ddl_tables().iter().all(|t| have.contains(t)))
}

/// 连接级 PRAGMA：每次打开连接都要设，与 schema 迁移无关。
///
/// 抽出成独立函数，是为了让「已确认迁移过的账套」重开连接时也能设到这些设置
/// （busy_timeout / foreign_keys / synchronous 是每连接生效的）。
///
/// busy_timeout 必须排在 journal_mode 之前：切 WAL 要拿排他锁，此时若
/// busy_timeout 仍是默认 0，并发的 Db::open 会直接失败而不是等锁。
/// 注意：PRAGMA 不能在事务内执行，必须在开启事务之前单独完成。
pub fn apply_pragmas(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         -- 每 1000 个页面自动做一次检查点，防止 WAL 文件无限增长
         PRAGMA wal_autocheckpoint = 1000;
         -- 缓存 32 MB（默认 2 MB），大幅降低全表扫描的磁盘 I/O
         PRAGMA cache_size = -32000;
         -- 启用 mmap I/O（256 MB），减少系统调用与页缓存拷贝
         PRAGMA mmap_size = 268435456;
         -- 临时表/排序用内存，避免临时 B-tree 落盘
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

/// 初始化 schema（幂等）
///
/// 快速路径：版本已是最新、且 DDL 声明的表都在，就不开任何写事务直接返回。
/// Web 端每个请求都会 `Db::open` 一次，若每次都跑一遍 DDL（BEGIN IMMEDIATE），
/// 连纯读请求也在抢写锁，并发下会退化成 SQLITE_BUSY。
pub fn init(conn: &Connection) -> Result<(), DbError> {
    // WAL 让服务器上多个进程/多个用户可以同时打开同一个账套文件；
    // busy_timeout 让并发写入时等待而不是立刻报 database is locked。
    apply_pragmas(conn)?;
    if version(conn) >= SCHEMA_VERSION && tables_complete(conn)? {
        return Ok(());
    }
    // DDL + 全部迁移放进一个事务：任一环节失败整体回滚。
    // 否则 migrate_v7/v9/v10 的「建新表 → DROP TABLE → 改名」中途崩溃会把账套表搞丢。
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let res = (|| -> Result<(), DbError> {
        conn.execute_batch(DDL)?;
        let v: i64 = version(conn);
        if v < 2 {
            migrate_v2(conn)?;
        }
        if v < 3 {
            migrate_v3(conn)?;
        }
        if v < SCHEMA_VERSION {
            migrate_generic(conn, MIGRATE_V5)?;
            migrate_generic(conn, MIGRATE_V6)?;
            migrate_v7(conn)?;
            migrate_generic(conn, MIGRATE_V8)?;
            migrate_v9(conn)?;
            migrate_v10(conn)?;
            migrate_generic(conn, MIGRATE_V10)?;
            migrate_generic(conn, MIGRATE_V17)?;
            migrate_v18(conn)?;
            migrate_generic(conn, MIGRATE_V19)?;
            migrate_generic(conn, MIGRATE_V20)?;
            migrate_generic(conn, MIGRATE_V21)?;
            migrate_generic(conn, MIGRATE_V22)?;
            migrate_generic(conn, MIGRATE_V23)?;
            migrate_generic(conn, MIGRATE_V24)?;
            migrate_generic(conn, MIGRATE_V25)?;
            migrate_generic(conn, MIGRATE_V26)?;
            migrate_generic(conn, MIGRATE_V31)?;
            // v35 的列。放在所有老清单**之后**，这样「本次新增的列」只有这一处来源，
            // 配套测试才能机器校验（见 MIGRATE_V35 的文档注释）。
            migrate_generic(conn, MIGRATE_V35)?;
            // v36 只补索引（不加列），紧跟在 v35 之后即可
            migrate_generic(conn, MIGRATE_V36)?;
            // v37：补 bank 列到 receipt_doc/fund_transfer（多银行+微信）
            migrate_generic(conn, MIGRATE_V37)?;
            // v38：补 cross_party/cross_amount 列到 receipt_doc（跨方对冲）
            migrate_generic(conn, MIGRATE_V38)?;
            // v41：计件单价分工艺版本（piece_rate.version / prod_op_log.routing_version）
            migrate_generic(conn, MIGRATE_V41)?;
            // v42：生产订单记下按哪一版工艺排产
            migrate_generic(conn, MIGRATE_V42)?;
            migrate_generic(conn, MIGRATE_V44)?;
            migrate_generic(conn, MIGRATE_V45)?;
            // v49：单价生效日期（纯加列，没有索引引用它）
            migrate_generic(conn, MIGRATE_V49)?;
            migrate_generic(conn, MIGRATE_V50)?;
            migrate_generic(conn, MIGRATE_V51)?;
            migrate_generic(conn, MIGRATE_V52)?;
            // v54：报价单记下按什么算的价（纯加列）
            migrate_generic(conn, MIGRATE_V54)?;
            // v55：删冗余列 so_line.qty_shipped / po_line.qty_received（建表后从未回写，
            // 执行进度读时从 so_shipment / po_receipt 实时汇总）
            migrate_v55(conn)?;
            // v56：删订单级冗余列 sales_order.shipped_amount / purchase_order.received_amount
            // （读路径早已实时汇总，落库值从未被用到）
            migrate_v56(conn)?;
            // v57：发货通知加 qty_done（逐条数量对齐），历史 shipped 通知补齐
            migrate_v57(conn)?;
            // v58：期初明细核销表 opening_settle（表由 DDL 建，这里只兜底旧账套）
            migrate_v58(conn)?;
            // v59：发票识别留痕 + 银行流水内容指纹（纯加列，无索引引用）
            migrate_generic(conn, MIGRATE_V59)?;
            // v60：科目明细期初查询的复合索引（纯建索引，两列都不来自任何迁移清单）
            migrate_v60(conn)?;
            // v61：加工费报价的税率与取整规则（纯加列，无索引引用）
            migrate_generic(conn, MIGRATE_V61)?;
            // v62：报价单多行明细 + 单据级税与合计（加列 + 新表；表与索引在函数内建）
            migrate_generic(conn, MIGRATE_V62)?;
            migrate_v62(conn)?;
            // v63：按吨记价的折算系数统一成「米重 kg/支」（纯数据迁移，无加列）
            migrate_v63(conn)?;
            // v64：附件扩到能挂发票（重建表：voucher_id 变可空 + 加 invoice_id）
            migrate_v64(conn)?;
            // v65：发票号码唯一（历史重号先改名，再建 (kind, number) 唯一索引）
            migrate_v65(conn)?;
            migrate_v66(conn)?;
            // ↓↓↓ 引用 MIGRATE_V35 新增列的索引一律放这里 ↓↓↓
            //
            // 两条教训，都是生产事故级的：
            //
            // ① **不能写进 DDL**。`CREATE TABLE IF NOT EXISTS` 对已存在的表不生效，
            //    旧账套上的 `po_receipt` 保持 v1 旧结构（没有 `item_code`）。DDL 里紧跟
            //    着建索引就引用了不存在的列 → DDL 报错 → 整个 `init` 事务回滚 →
            //    迁移**静默不生效**、版本号停在旧值；账套随后被按新代码打开，首个
            //    收货/退货请求报 `no such column: item_code`。
            //    全新账套不会暴露（表由 DDL 新建、自带新列），所以全量测试与 E2E 全绿
            //    也照样漏 —— 只有**升级上来的旧账套**会炸。
            // ② **必须放在真正加列的那个清单之后**，而不是「看起来相邻」的位置。
            //    早先插在 MIGRATE_V5 之后 / MIGRATE_V6 之前，同样炸，只是炸在 `init`
            //    内部而不是 DDL，报错信息几乎一样，很有迷惑性。
            //
            // 通用规则：**引用迁移新增列的索引一律建在 `migrate_generic` 之后**，
            // 且要确认那几列确实属于它后面那个清单。
            // 有测试 `no_ddl_index_may_reference_a_current_migration_column` 强制这条。
            conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_po_rcpt_item ON po_receipt(po_id, item_code)",
                [],
            )?;
            // ↑↑↑ 新增索引放这里 ↑↑↑
            // v30：仓库主数据种默认仓（建表在 DDL；老账套升级即得，幂等）
            conn.execute(
                "INSERT OR IGNORE INTO warehouse(code,name,is_default,disabled,memo)
                 VALUES('01','主仓',1,0,'')",
                [],
            )?;
            conn.execute(
                "INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version', ?1)",
                rusqlite::params![SCHEMA_VERSION.to_string()],
            )?;

            // ---- 已记账凭证不可静默改删（对标 accounted 的 enforcement triggers）----
            // 应用层的 status.can_edit / validate_delete 是「正常路径」守卫；
            // 这里是 DB 级最后防线：任何绕过应用直写 SQLite 的代码（导入、脚本、
            // 插件、手工改账）都改不动已记账凭证的会计内容。
            //
            // 拦的是「会计内容」：期间/日期/字/附件/来源/摘要 + 分录金额科目。
            // 放行的合法流转：反记账 status posted→draft/audited、更正链
            // amends_id/amended_by/amend_reason、经办人字段 prepared_by/cashier/
            // audited_by/posted_by（属生态归因元数据，数据范围/签字都要用）、
            // 重排凭证号 no、作废/取消作废 status→void/void→draft、updated_at
            // —— 这些都不改钱。
            // clear_vouchers 清库前会先把 posted 改成 draft（见 lib.rs）。
            // IF NOT EXISTS 幂等：老账套每次 init 都补装，不会重复建。
            conn.execute_batch(
                "CREATE TRIGGER IF NOT EXISTS trg_voucher_posted_update BEFORE UPDATE ON voucher
                 WHEN OLD.status='posted' AND (
                     NEW.period<>OLD.period OR NEW.date<>OLD.date OR NEW.word<>OLD.word
                     OR NEW.attachments<>OLD.attachments
                     OR NEW.source<>OLD.source OR NEW.memo<>OLD.memo
                 )
                 BEGIN SELECT RAISE(ABORT, '已记账凭证不可修改会计内容，请先反记账'); END;
                 CREATE TRIGGER IF NOT EXISTS trg_voucher_posted_delete BEFORE DELETE ON voucher
                 WHEN OLD.status='posted'
                 BEGIN SELECT RAISE(ABORT, '已记账凭证不可删除，请先反记账'); END;
                 CREATE TRIGGER IF NOT EXISTS trg_voucher_entry_posted_update
                 BEFORE UPDATE ON voucher_entry
                 WHEN (SELECT status FROM voucher WHERE id=OLD.voucher_id)='posted'
                 BEGIN SELECT RAISE(ABORT, '已记账凭证的分录不可修改，请先反记账'); END;
                 CREATE TRIGGER IF NOT EXISTS trg_voucher_entry_posted_delete
                 BEFORE DELETE ON voucher_entry
                 WHEN (SELECT status FROM voucher WHERE id=OLD.voucher_id)='posted'
                 BEGIN SELECT RAISE(ABORT, '已记账凭证的分录不可删除，请先反记账'); END;",
            )?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => {
            conn.execute_batch("COMMIT;")?;
            // 刚加完列/索引，`sqlite_stat1` 里的基数与索引清单全是旧的：
            // 刷新一次统计，优化器才会用上新索引（v60 的复合索引尤其依赖它）。
            // 放在 COMMIT 之后：ANALYZE 会写 sqlite_stat* 表，不该和迁移共用一个事务
            // ——迁移回滚时统计被一起回滚反而是对的，但迁移成功时把它留在事务里
            // 会拉长写锁持有时间（账套越大越明显）。
            // 失败不算致命：统计缺失只影响优化选择，不影响正确性。
            let _ = conn.execute_batch("ANALYZE;");
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(e)
        }
    }
}

/// v1 → v2：给既有表补列
/// v54 → v55：删冗余列 `so_line.qty_shipped` / `po_line.qty_received`
///
/// 这两列建表后从未被任何代码回写（发货/收货只往 `so_shipment` / `po_receipt`
/// 插行），读路径早已改为从这两张流水表实时汇总。留着只会让 `so_get`/`po_get`
/// 这类单张读误以为能直接读列，返回 stale/0 的进度，进而让「未发量」校验失效。
/// 幂等：列已不存在就跳过（全新账套 DDL 已不含这两列）。
fn migrate_v55(conn: &Connection) -> Result<(), DbError> {
    for (table, col) in [("so_line", "qty_shipped"), ("po_line", "qty_received")] {
        if column_exists(conn, table, col)? {
            conn.execute(&format!("ALTER TABLE {table} DROP COLUMN {col}"), [])?;
        }
    }
    Ok(())
}

/// v55 → v56：删订单级冗余列 `sales_order.shipped_amount` / `purchase_order.received_amount`
///
/// 与 v55 删的两行级列同一个病根：这两个订单级列建表后虽会被 `so_save`/`po_save`
/// 回写，但读路径（`so_list`/`so_get`/`po_list`/`po_get`）早已改为从 `so_shipment` /
/// `po_receipt` 实时汇总后覆盖，落库值从未被真正用到。留着只会误导「单张读列」
/// 的旧代码路径。幂等：列已不存在就跳过（全新账套 DDL 已不含这两列）。
fn migrate_v56(conn: &Connection) -> Result<(), DbError> {
    for (table, col) in [
        ("sales_order", "shipped_amount"),
        ("purchase_order", "received_amount"),
    ] {
        if column_exists(conn, table, col)? {
            conn.execute(&format!("ALTER TABLE {table} DROP COLUMN {col}"), [])?;
        }
    }
    Ok(())
}

/// v56 → v57：发货通知加 `qty_done`（逐条数量对齐）
///
/// 老账套的通知只有 pending/shipped 两态、没有「已发多少」。补列之后：
/// - 仍在 pending 的通知：`qty_done` 留 `'0'`（还没发，语义正确）；
/// - 已经是 shipped 的：老语义是「出库即完成整条通知」，所以 `qty_done = qty`，
///   否则这些历史通知会显示成「已发货 0 / 10」，看着像数据坏了。
///
/// 幂等：列已存在就跳过补列，但补齐 `qty_done` 的 UPDATE 仍会跑——它只命中
/// `qty_done='0' AND status='shipped'` 的行，重复执行无副作用。
fn migrate_v57(conn: &Connection) -> Result<(), DbError> {
    if !column_exists(conn, "ship_notice", "qty_done")? {
        conn.execute(
            "ALTER TABLE ship_notice ADD COLUMN qty_done TEXT NOT NULL DEFAULT '0'",
            [],
        )?;
    }
    conn.execute(
        "UPDATE ship_notice SET qty_done=qty WHERE status='shipped' AND qty_done='0'",
        [],
    )?;
    Ok(())
}

/// v62 → v63：按吨记价的折算系数改成「米重 kg/支」口径。
///
/// v63 之前，按「吨」记价的面板上没有任何约定，录的人只能自己把一支 0.158 kg
/// 换算成 0.000158 吨填进去；也有人直接填 0.158（以为是 kg），还有人填 158。
/// 这一版把口径统一成 **其中存 kg/支、乘法时 ÷1000**（见 `processfee::usable_factor`），
/// 已经按吨录成 0.000158 这种量级的（< 1 且有 6 位以上小数）就地 ×1000 换成 kg，
/// 数量级明显不是米的（>= 1）保持原样不动 —— 那是别的口径的系数或历史脏数据，
/// 猜错了会静默差 1000 倍，宁可留着让人在界面上核对。
/// v63 → v64：附件从「只能挂凭证」扩到「也能挂发票」。
///
/// `voucher_id` 原来是 `NOT NULL REFERENCES voucher(id)`，发票想挂附件根本
/// 插不进去（voucher_id 填 0 会被外键直接挡掉）。SQLite 不支持 ALTER 改约束，
/// 只能重建表：`voucher_id` 变可空，另加 `invoice_id`（同样级联）。
///
/// 两条 owner 列**最多一条非空**，由 `attach::add_*` 保证；数据库层不设
/// CHECK —— 老账套里 voucher_id 全有值，加 CHECK 会让重建时 INSERT 全部失败。
/// v65：发票号码唯一（kind + number 唯一索引），先把历史重号改名腾位。
///
/// **为什么现在才加**：号码查重原先只靠应用层（`invoices::insert` 会查
/// `check_duplicate`），但应用层挡不住并发与「绕过接口直接写库」，而重号发票
/// 会让进项税多抵一次、成本多算一遍，且**不破坏任何平衡关系**——只能靠号码
/// 本身发现。加唯一索引是最后一道闸。
///
/// **为什么要先改名**：历史账套里可能已经有重号（此前根本没拦）。直接建唯一
/// 索引会让 `init` 整体失败，账套打不开。所以先把第 2 条起的重号改成
/// `{原号}-{id}`，并在备注里写明「迁移改号」，让人知道这不是原始票号。
/// v66：`asset_impairment` 增加 `voucher_id`。
///
/// 固定资产减值过去只记一张明细表、**不出凭证** —— 于是「1603 固定资产减值准备」
/// 永远没有贷方，清理资产时按 `impairment_sum` 去借 1603 就把它借成了借方余额，
/// 资产减值损失（6701）也从未进过利润表。金额虽然算得对，账却是错的。
/// 加这一列让减值与凭证一一对应；老数据留 NULL，由 `backfill` 决定是否补凭证。
fn migrate_v66(conn: &Connection) -> Result<(), DbError> {
    if column_exists(conn, "asset_impairment", "voucher_id")? {
        return Ok(());
    }
    conn.execute_batch("ALTER TABLE asset_impairment ADD COLUMN voucher_id INTEGER;")?;
    Ok(())
}

fn migrate_v65(conn: &Connection) -> Result<(), DbError> {
    // 幂等判据：唯一索引已存在
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='uidx_invoice_kind_no'",
        [],
        |r| r.get(0),
    )?;
    if exists > 0 {
        return Ok(());
    }
    // 1) 历史重号改名：按 id 顺序保留第一条，其余改成「原号-id」
    let mut rows: Vec<(i64, String, String)> = Vec::new();
    {
        let mut st = conn.prepare(
            "SELECT id, kind, number FROM invoice
              WHERE id NOT IN (SELECT MIN(id) FROM invoice GROUP BY kind, number)",
        )?;
        let it = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for x in it {
            rows.push(x?);
        }
    }
    for (id, _kind, number) in rows {
        conn.execute(
            "UPDATE invoice SET number=?2, memo=trim(memo || ' [迁移改号：原号 ' || ?3 || ']')
              WHERE id=?1",
            rusqlite::params![id, format!("{number}-{id}"), number],
        )?;
    }
    // 2) 旧的单列索引换成 (kind, number) 唯一索引
    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_invoice_number;
         CREATE UNIQUE INDEX IF NOT EXISTS uidx_invoice_kind_no ON invoice(kind, number);",
    )?;
    Ok(())
}

fn migrate_v64(conn: &Connection) -> Result<(), DbError> {
    // 幂等判据：invoice_id 这一列在不在（新表必有，老表必无）
    if column_exists(conn, "attachment", "invoice_id")? {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE attachment_new (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            voucher_id  INTEGER REFERENCES voucher(id) ON DELETE CASCADE,
            invoice_id  INTEGER REFERENCES invoice(id) ON DELETE CASCADE,
            name        TEXT NOT NULL,
            kind        TEXT NOT NULL DEFAULT '',
            size        INTEGER NOT NULL DEFAULT 0,
            sha256      TEXT NOT NULL DEFAULT '',
            inline      INTEGER NOT NULL DEFAULT 1,
            data        BLOB,
            path        TEXT,
            added_by    TEXT NOT NULL DEFAULT '',
            added_at    TEXT NOT NULL DEFAULT ''
         );
         INSERT INTO attachment_new(
            id,voucher_id,invoice_id,name,kind,size,sha256,inline,data,path,added_by,added_at)
         SELECT id,voucher_id,NULL,name,kind,size,sha256,inline,data,path,added_by,added_at
           FROM attachment;
         DROP TABLE attachment;
         ALTER TABLE attachment_new RENAME TO attachment;
         CREATE INDEX IF NOT EXISTS idx_attach_voucher ON attachment(voucher_id);
         CREATE INDEX IF NOT EXISTS idx_attach_invoice ON attachment(invoice_id);",
    )?;
    Ok(())
}

fn migrate_v63(conn: &Connection) -> Result<(), DbError> {
    let mut rows: Vec<(i64, String)> = Vec::new();
    {
        let mut st = conn.prepare(
            "SELECT id, factor FROM item_calc_unit WHERE calc_unit IN ('吨','t','吨价')",
        )?;
        let it = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for x in it {
            rows.push(x?);
        }
    }
    for (id, factor) in rows {
        let f = fincore::Money::parse_or_zero(&factor);
        // 只动「明显是按吨录的」（0 < f < 1）。按 kg 录的米重（0.158）也落在这个区间，
        // 但它一旦是本版之后录的就该保持；用小数位数区分不可靠，所以统一按
        // 「六位以上小数 = 按吨录的」来判 —— 0.000158 有 6 位，0.158 只有 3 位。
        let digits = factor
            .split('.')
            .nth(1)
            .map(|x| x.trim_end_matches('0').len())
            .unwrap_or(0);
        if f.is_positive() && f < fincore::Money::ONE && digits >= 6 {
            let kg = (f * fincore::Money::parse_or_zero("1000")).round_dp(6);
            conn.execute(
                "UPDATE item_calc_unit SET factor=?1, scale=MAX(scale,6) WHERE id=?2",
                rusqlite::params![kg.fmt_exact(), id],
            )?;
        } else if f.is_positive()
            && f < fincore::Money::ONE
            && f >= fincore::Money::parse_or_zero("0.0001")
        {
            // 已经是 kg/支 量级（0.0001-1 之间但不是按吨的六位小数），保持，只把位数提到 6
            conn.execute(
                "UPDATE item_calc_unit SET scale=MAX(scale,6) WHERE id=?1",
                rusqlite::params![id],
            )?;
        }
    }
    Ok(())
}

/// v57 → v58：期初明细参与核销。
///
/// 新表由 DDL 建（`CREATE TABLE IF NOT EXISTS` 对旧账套同样生效），这里只需要
/// 兜住一种情况：旧账套已经建过 `arap_opening`，但没有 `opening_settle`——
/// DDL 会在 `init` 里补上，所以本函数保持幂等空转即可。留着它是为了迁移链完整
/// （每一步都有名字，出问题能定位是哪一版）。
fn migrate_v58(conn: &Connection) -> Result<(), DbError> {
    if !column_exists(conn, "opening_settle", "opening_id")? {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS opening_settle (
                id           INTEGER PRIMARY KEY AUTOINCREMENT,
                period       INTEGER NOT NULL,
                account_code TEXT NOT NULL,
                aux_key      TEXT NOT NULL DEFAULT '',
                opening_id   INTEGER NOT NULL REFERENCES arap_opening(id) ON DELETE CASCADE,
                to_entry     INTEGER NOT NULL REFERENCES voucher_entry(id) ON DELETE CASCADE,
                amount       TEXT NOT NULL,
                settled_by   TEXT NOT NULL DEFAULT '',
                settled_at   TEXT NOT NULL DEFAULT '',
                UNIQUE(opening_id, to_entry)
             );
             CREATE INDEX IF NOT EXISTS idx_opening_settle_entry ON opening_settle(to_entry);",
        )?;
    }
    Ok(())
}

/// v59 → v60：科目明细「期初」查询的复合索引
///
/// `account_detail` 的期初累计长这样：
///
/// ```sql
/// SELECT e.debit, e.credit FROM voucher_entry e
/// JOIN voucher v ON v.id = e.voucher_id
/// WHERE e.account_code = ?1 AND v.period < ?2 AND v.status = 'posted'
/// ```
///
/// 旧结构只有单列 `idx_entry_account(account_code)`，命中该索引后要把该科目
/// **全部期间**的分录逐条回表拿 `v.period` 再过滤。换成本表冗余列
/// `voucher_entry.period`（`vouchers.rs` 插入时绑的就是 `v.period.ymm()`）
/// 配合 `(account_code, period)` 复合索引，条件与索引用同一张表同一批列，
/// 回表只发生在真正命中的行上（实测 3000 张凭证 12.94ms → 5.82ms）。
///
/// 只建索引、不加列；写在这里而不是 DDL 里，是因为 DDL 的
/// `CREATE TABLE IF NOT EXISTS` 对旧账套不生效（见 `init` 里的大段注释），
/// 且这条索引不引用任何迁移新增列，放在 migrate 链尾也不会踩那个坑。
fn migrate_v60(conn: &Connection) -> Result<(), DbError> {
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_entry_acct_period ON voucher_entry(account_code, period)",
        [],
    )?;
    Ok(())
}

/// v61 → v62：报价单从「一行」变成「一单多行」。
///
/// 两件事：
/// 1. `quotation` 补单据级金额/税/有效期/取整六列（纯加列）；
/// 2. 新建 `quotation_line` 明细表——建表语句写在 DDL 里，这里只兜旧账套
///    （`CREATE TABLE IF NOT EXISTS` 对新账套由 DDL 建，对老账套此处补建）。
///
/// **索引必须在这里建，不能写进 DDL。** 老账套的 `quotation` DDL 不生效，只有走
/// 迁移分支才会补列；若把 `idx_quo_line` 之类引用新列的索引写进 DDL，一旦
/// 引用的是本迁移新增的列，整个 `init` 事务会回滚（见 `init` 里那段事故注释）。
fn migrate_v62(conn: &Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS quotation_line (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            quo_id     INTEGER NOT NULL REFERENCES quotation(id) ON DELETE CASCADE,
            line_no    INTEGER NOT NULL DEFAULT 0,
            item_code  TEXT NOT NULL DEFAULT '',
            item_name  TEXT NOT NULL DEFAULT '',
            spec       TEXT NOT NULL DEFAULT '',
            calc_unit  TEXT NOT NULL DEFAULT '',
            process    TEXT NOT NULL DEFAULT '',
            qty        TEXT NOT NULL DEFAULT '0',
            calc_qty   TEXT NOT NULL DEFAULT '0',
            rule_id    INTEGER NOT NULL DEFAULT 0,
            unit_price TEXT NOT NULL DEFAULT '0',
            tax_rate   TEXT NOT NULL DEFAULT '0',
            tax_incl   INTEGER NOT NULL DEFAULT 0,
            round_mode TEXT NOT NULL DEFAULT '',
            round_to   TEXT NOT NULL DEFAULT '0.01',
            amount     TEXT NOT NULL DEFAULT '0',
            tax_amount TEXT NOT NULL DEFAULT '0',
            total      TEXT NOT NULL DEFAULT '0',
            memo       TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_quo_line ON quotation_line(quo_id, line_no);",
    )?;
    Ok(())
}

fn migrate_v2(conn: &Connection) -> Result<(), DbError> {
    migrate_generic(conn, MIGRATE_V2)
}

/// v2 → v3
fn migrate_v3(conn: &Connection) -> Result<(), DbError> {
    migrate_generic(conn, MIGRATE_V3)
}

/// 按清单补列（幂等）
fn migrate_generic(conn: &Connection, list: &[(&str, &str, &str)]) -> Result<(), DbError> {
    for (table, col, decl) in list {
        if column_exists(conn, table, col)? {
            continue;
        }
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"), [])?;
    }
    Ok(())
}

/// 判断某表是否已存在某列
fn column_exists(conn: &Connection, table: &str, col: &str) -> Result<bool, DbError> {
    let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = st.query_map([], |r| r.get::<_, String>(1))?;
    for name in rows {
        if name?.eq_ignore_ascii_case(col) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 读取 schema 版本
pub fn version(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM meta WHERE key='schema_version'",
        [],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：`prod_op.worker` 的迁移不能挂在 `migrate_v10` 的 `routing.version` 守卫之后。
    ///
    /// 老写法是「routing 重建 + 补 worker」串在一个 `if column_exists(routing.version)
    /// { return }` 里：`routing.version` 已存在的账套直接早退，永远拿不到 worker 列，
    /// 之后每个 `prod_op_*` 查询都报 "no such column: worker"。
    /// 这里走真实的 `init` 迁移链，验证的是"接线"而不只是两个函数各自正确。
    #[test]
    fn prod_op_worker_migrated_even_when_routing_version_exists() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        // 造出「routing 已有 version、prod_op 缺 worker、版本号未到最新」的存量账套
        conn.execute_batch(
            "ALTER TABLE prod_op DROP COLUMN worker;
             INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','9');",
        )
        .unwrap();
        assert!(!column_exists(&conn, "prod_op", "worker").unwrap());
        assert!(column_exists(&conn, "routing", "version").unwrap());

        init(&conn).unwrap();

        assert!(
            column_exists(&conn, "prod_op", "worker").unwrap(),
            "routing 迁移早退时也必须补上 prod_op.worker（回归前 init 跑完仍缺这一列）"
        );
        // 幂等：再跑一次不报错
        init(&conn).unwrap();
        assert!(column_exists(&conn, "prod_op", "worker").unwrap());
    }

    /// 旧账套（v33）升级后必须拿到凭证更正链三列。
    ///
    /// 回归背景：`voucher` 是 v1 就有的老表，给它加列时
    /// `CREATE TABLE IF NOT EXISTS` 不生效（表已存在），唯一出路是 `init` 走进
    /// 迁移分支。而 `init` 的早退条件是
    /// `version >= SCHEMA_VERSION && tables_complete`，且 `tables_complete`
    /// **只核对表名、不核对列** —— 于是漏抬 `SCHEMA_VERSION` 时：
    /// 全新账套一切正常（DDL 里已含新列），只有升级上来的旧账套会在第一次
    /// 点「更正」时炸 `no such column: amends_id`。
    ///
    /// ⚠ 这条用例只覆盖「列」。**索引**是另一种翻车方式，见下一条。
    ///
    /// 取出某张表上的所有索引名。
    fn indexes_of(conn: &Connection, table: &str) -> Vec<String> {
        let mut st = conn
            .prepare(&format!("PRAGMA index_list({table})"))
            .unwrap();
        st.query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    }

    /// 取出某个索引覆盖的列。
    fn index_columns(conn: &Connection, idx: &str) -> Vec<String> {
        let mut st = conn.prepare(&format!("PRAGMA index_info({idx})")).unwrap();
        st.query_map([], |r| r.get::<_, String>(2))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    }

    /// **规则 1（静态）**：DDL 里不得有索引引用 `MIGRATE_V35` 的列。
    ///
    /// 这条规则来自一次生产事故：`idx_po_rcpt_item ON po_receipt(po_id, item_code)`
    /// 曾写在 DDL 里，而 `item_code` 是同一次升级才加的列。
    /// `CREATE TABLE IF NOT EXISTS` 对**已存在**的旧表不生效 → 旧账套上
    /// `po_receipt` 没有 `item_code` → 紧跟的 `CREATE INDEX` 引用不存在的列 →
    /// DDL 报错 → 整个 `init` 事务回滚 → 迁移静默不生效、版本号停在旧值 →
    /// 账套随后被新代码按新结构查询，首个收货请求报 `no such column: item_code`。
    ///
    /// 全新账套不会暴露（表由 DDL 新建、自带新列），所以全量测试与 E2E 全绿
    /// 也照样漏 —— **只有升级上来的旧账套会炸**。所以把规则交给机器查，
    /// 而不是靠人记住。
    ///
    /// 以后抬 `SCHEMA_VERSION` 时：把新列加进 `MIGRATE_V35`，
    /// 引用它们的索引建在 `init` 里（本测试会拦住写进 DDL 的做法）。
    #[test]
    fn no_ddl_index_may_reference_a_current_migration_column() {
        let mut checked = 0usize;
        let mut violations: Vec<String> = Vec::new();

        // DDL 里按 `;` 切语句；含 `INDEX` 且前面有 `CREATE` 的就是建索引语句。
        for stmt in DDL.split(';') {
            let s = stmt.trim();
            let up = s.to_ascii_uppercase();
            let Some(p) = up.find("INDEX") else { continue };
            if !up[..p].contains("CREATE") {
                continue;
            }
            // 形如 `CREATE [UNIQUE] INDEX ... ON <table>(<cols>)`
            let Some(lo) = s.find('(') else { continue };
            let Some(hi) = s[lo..].find(')').map(|k| lo + k) else {
                continue;
            };
            let table = s[..lo]
                .split_whitespace()
                .last()
                .unwrap_or("")
                .to_ascii_lowercase();
            if table.is_empty() {
                continue;
            }
            checked += 1;
            for c in s[lo + 1..hi].split(',') {
                let col = c
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                for (t, cc, _) in MIGRATE_V35 {
                    if *t == table && cc.eq_ignore_ascii_case(&col) {
                        violations.push(format!("{table}.{col}"));
                    }
                }
            }
        }

        assert!(
            checked > 10,
            "解析到的索引只有 {checked} 条，说明 DDL 解析器失效了（测试会变成空跑）"
        );
        assert!(
            violations.is_empty(),
            "DDL 里有索引引用了本次迁移新增的列：{violations:?}。\n\
             这些列在升级上来的旧账套上还不存在，CREATE INDEX 会失败 → \
             整个 init 事务回滚 → 迁移静默不生效。\n\
             正确做法：把索引建在 init 里、migrate_generic(MIGRATE_V35) 之后。"
        );
    }

    /// **v64 专项**：附件表从「只能挂凭证」重建成「凭证或发票」。
    ///
    /// `SQLite` 不支持 ALTER 改 NOT NULL / 加外键，所以 v64 是重建表。
    /// 重建最容易出的两种事故，都由这条用例守：
    /// ①`INSERT INTO attachment_new SELECT ...` 的列序或列数对不上 → 存量附件
    ///   全部丢失（用户眼里是「我的扫描件都没了」）；
    /// ②重建后忘了补索引 → 每次查凭证附件全表扫描（附件多了会明显卡）。
    #[test]
    fn v64_rebuilds_attachment_without_losing_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        // 造一张「v63 形态」的附件表：voucher_id NOT NULL、没有 invoice_id
        conn.execute_batch(
            "DROP TABLE attachment;
             CREATE TABLE attachment (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                voucher_id  INTEGER NOT NULL REFERENCES voucher(id) ON DELETE CASCADE,
                name        TEXT NOT NULL,
                kind        TEXT NOT NULL DEFAULT '',
                size        INTEGER NOT NULL DEFAULT 0,
                sha256      TEXT NOT NULL DEFAULT '',
                inline      INTEGER NOT NULL DEFAULT 1,
                data        BLOB,
                path        TEXT,
                added_by    TEXT NOT NULL DEFAULT '',
                added_at    TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX idx_attach_voucher ON attachment(voucher_id);
             INSERT INTO voucher(id,period,date,word,no,attachments,status,prepared_by,
                created_at,updated_at)
             VALUES(7,202601,'2026-01-05','记',1,1,'posted','u','','');
             INSERT INTO attachment(voucher_id,name,kind,size,sha256,inline,data,path,
                added_by,added_at)
             VALUES(7,'scan.png','png',3,'abc',1,X'010203',NULL,'u','2026-01-06');",
        )
        .unwrap();
        assert!(!column_exists(&conn, "attachment", "invoice_id").unwrap());

        migrate_v64(&conn).expect("附件表重建必须成功");

        // ①数据没丢
        let (name, size, data): (String, i64, Vec<u8>) = conn
            .query_row(
                "SELECT name,size,data FROM attachment WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(name, "scan.png", "存量附件名不能变");
        assert_eq!(size, 3);
        assert_eq!(data, vec![1u8, 2, 3], "内联内容必须原样搬过来");
        let vid: Option<i64> = conn
            .query_row("SELECT voucher_id FROM attachment WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(vid, Some(7), "原来的凭证归属要保留");
        let iid: Option<i64> = conn
            .query_row("SELECT invoice_id FROM attachment WHERE id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(iid, None, "老附件不该凭空挂上一张发票");

        // ②invoice_id 可空、voucher_id 也可空（发票侧要能插进去）
        conn.execute(
            "INSERT INTO attachment(voucher_id,invoice_id,name,kind,size,sha256,inline,
                data,path,added_by,added_at)
             VALUES(NULL,NULL,'x.pdf','pdf',1,'d',1,X'00',NULL,'u','')",
            [],
        )
        .unwrap();

        // ③两条索引都要在
        let idxs = indexes_of(&conn, "attachment");
        assert!(
            idxs.iter().any(|i| i == "idx_attach_voucher"),
            "凭证侧索引不能丢：{idxs:?}"
        );
        assert!(
            idxs.iter().any(|i| i == "idx_attach_invoice"),
            "发票侧索引必须建：{idxs:?}"
        );

        // ④幂等：再跑一次不报错、不重复搬
        migrate_v64(&conn).expect("重复迁移必须幂等");
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM attachment", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "幂等重跑不能复制行");
    }

    /// **规则 2（动态）**：缺了 `MIGRATE_V35` 全部列的存量账套，跑 `init` 必须
    /// 成功补齐列、索引和版本号。
    ///
    /// 与 `old_book_with_legacy_po_receipt_upgrades_cleanly` 的区别：那条是
    /// 手工为 `po_receipt` 造旧结构，这条**由 `MIGRATE_V35` 驱动** ——
    /// 以后往清单里加列，这条自动覆盖新列，不用再手写夹具。
    /// 手写夹具正是第一次漏掉这个 bug 的原因（新列没有对应测试）。
    #[test]
    fn a_legacy_book_missing_every_current_migration_column_upgrades_cleanly() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();

        // 记录「全新账套」应有的索引，后面要确认 init 全部重建了
        let all_indexes: Vec<String> = {
            let mut st = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='index' AND name NOT LIKE 'sqlite_%'")
                .unwrap();
            st.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .map(|x| x.unwrap())
                .collect()
        };

        // 造出「缺了 MIGRATE_V35 / V41 全部列」的存量账套
        for (table, col, _) in MIGRATE_V35
            .iter()
            .chain(MIGRATE_V41.iter())
            .chain(MIGRATE_V42.iter())
            .chain(MIGRATE_V44.iter())
            .chain(MIGRATE_V45.iter())
            .chain(MIGRATE_V59.iter())
            .chain(MIGRATE_V61.iter())
            .chain(MIGRATE_V62.iter())
        {
            // DROP COLUMN 不允许还有索引指着该列，先摘掉相关索引
            for idx in indexes_of(&conn, table) {
                if index_columns(&conn, &idx)
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(col))
                {
                    conn.execute(&format!("DROP INDEX IF EXISTS {idx}"), [])
                        .unwrap();
                }
            }
            conn.execute(&format!("ALTER TABLE {table} DROP COLUMN {col}"), [])
                .unwrap_or_else(|e| panic!("造旧结构失败：{table}.{col} —— {e:?}"));
            assert!(
                !column_exists(&conn, table, col).unwrap(),
                "前置条件：{table}.{col} 应当已被删掉"
            );
        }
        // 版本号退回本次升级之前
        conn.execute(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','34')",
            [],
        )
        .unwrap();

        init(&conn).expect("缺列的旧账套升级必须成功");

        for (table, col, _) in MIGRATE_V35
            .iter()
            .chain(MIGRATE_V41.iter())
            .chain(MIGRATE_V42.iter())
            .chain(MIGRATE_V44.iter())
            .chain(MIGRATE_V45.iter())
            .chain(MIGRATE_V59.iter())
            .chain(MIGRATE_V61.iter())
            .chain(MIGRATE_V62.iter())
        {
            assert!(
                column_exists(&conn, table, col).unwrap(),
                "升级后必须补齐 {table}.{col}"
            );
        }
        let v: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            v,
            SCHEMA_VERSION.to_string(),
            "版本号没推进 = 迁移整体回滚了（这是最容易被忽略的失败形态）"
        );
        // 每一个原本存在的索引都要回来（含 DDL 里的和 init 里补建的）
        for idx in &all_indexes {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    [idx],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "索引 {idx} 在 init 之后不见了");
        }
        // 幂等
        init(&conn).expect("再跑一次 init 必须幂等");
    }

    /// 旧账套（v34 的**旧结构** `po_receipt`）升级后必须拿到 item_code / warehouse。
    ///
    /// 回归背景（生产事故级）：`idx_po_rcpt_item(po_id, item_code)` 曾写在 DDL 里。
    /// `CREATE TABLE IF NOT EXISTS` 对已存在的表不生效，所以旧账套上的 `po_receipt`
    /// 保持 v1 旧结构（没有 `item_code`）→ 紧接着的 CREATE INDEX 引用不存在的列
    /// → DDL 失败 → 整个 `init` 事务回滚 → 迁移静默不生效、版本号停在 34。
    /// 账套随后被按新代码打开，**首个收货/退货请求就报 `no such column: item_code`**。
    ///
    /// 为什么全量测试与 E2E 都绿：它们都建**全新账套**，而全新账套的表由 DDL 新建、
    /// 自带新列，索引引用当然有效。**只有升级上来的旧账套会炸。**
    ///
    /// 所以本用例的关键：用**旧结构**的表跑 init，而不是 DDL 新建的表。
    /// 上面那条用例正是用 DDL 新建的表（只 DROP 了 voucher 的列），掩盖了这个 bug。
    ///
    /// 教训适用于任何「老表 + 迁移新增列」：**引用新列的索引必须建在加列之后，
    /// 不能写进 DDL。**
    #[test]
    fn old_book_with_legacy_po_receipt_upgrades_cleanly() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        // 造出「po_receipt 是 v1 旧结构 + 版本号停在 34」的存量账套
        conn.execute_batch(
            "DROP INDEX IF EXISTS idx_po_rcpt_item;
             CREATE TABLE po_receipt_legacy (
                 id          INTEGER PRIMARY KEY AUTOINCREMENT,
                 po_id       INTEGER NOT NULL,
                 period      INTEGER NOT NULL,
                 date        TEXT NOT NULL,
                 qty         TEXT NOT NULL DEFAULT '0',
                 memo        TEXT NOT NULL DEFAULT ''
             );
             INSERT INTO po_receipt_legacy(po_id,period,date,qty,memo)
                 VALUES(7, 202601, '2026-01-08', '100', '历史整单收货');
             DROP TABLE po_receipt;
             ALTER TABLE po_receipt_legacy RENAME TO po_receipt;
             CREATE INDEX IF NOT EXISTS idx_po_rcpt ON po_receipt(po_id);
             INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','34');",
        )
        .unwrap();
        for c in ["item_code", "warehouse"] {
            assert!(
                !column_exists(&conn, "po_receipt", c).unwrap(),
                "前置条件：旧结构的 po_receipt 不应有 {c}"
            );
        }
        let old_qty: String = conn
            .query_row("SELECT qty FROM po_receipt WHERE po_id=7", [], |r| r.get(0))
            .unwrap();
        assert_eq!(old_qty, "100", "前置条件：历史收货行应存在");

        // 诊断分界：DDL 必须能**单独**在旧结构账套上执行。
        // 回归前它在这里就炸（`CREATE INDEX ... (po_id, item_code)` 引用未新增的列），
        // 后面的 `migrate_generic` 根本没机会跑 —— 先单独验 DDL，才能分清是
        // 「DDL 引用了不存在的列」还是「加列本身失败」。
        conn.execute_batch(DDL)
            .expect("DDL 必须能在旧结构账套上单独执行（回归前它在 CREATE INDEX 处炸掉）");

        init(&conn).expect("旧账套升级必须成功（曾因索引引用未新增的列而整体回滚）");

        for c in ["item_code", "warehouse"] {
            assert!(
                column_exists(&conn, "po_receipt", c).unwrap(),
                "旧账套升级后必须补上 po_receipt.{c}"
            );
        }
        let v: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            v,
            SCHEMA_VERSION.to_string(),
            "版本号没推进 = 迁移整体回滚了"
        );
        let idx: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_po_rcpt_item'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 1, "idx_po_rcpt_item 必须在加列之后建起来");
        // 旧数据完好，新列取默认值（'' = 整单收货，与升级前口径一致）
        let row: (String, String, String) = conn
            .query_row(
                "SELECT qty, item_code, warehouse FROM po_receipt WHERE po_id=7",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row.0, "100", "历史收货量不能丢");
        assert_eq!(row.1, "", "旧行的新列应取默认空串（= 整单收货）");
        assert_eq!(row.2, "");
        // 幂等：再跑一次不报错
        init(&conn).unwrap();
        for c in ["item_code", "warehouse"] {
            assert!(column_exists(&conn, "po_receipt", c).unwrap());
        }
    }
    ///
    /// 这条路径**只有本测试能覆盖**：集成测试与 E2E 全都建全新账套。
    #[test]
    fn old_book_upgrade_adds_voucher_amend_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        // 造出「v33、voucher 无更正三列」的存量账套
        conn.execute_batch(
            "ALTER TABLE voucher DROP COLUMN amends_id;
             ALTER TABLE voucher DROP COLUMN amended_by;
             ALTER TABLE voucher DROP COLUMN amend_reason;
             INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','33');",
        )
        .unwrap();
        for c in ["amends_id", "amended_by", "amend_reason"] {
            assert!(
                !column_exists(&conn, "voucher", c).unwrap(),
                "前置条件：{c} 应当已从 voucher 上删掉"
            );
        }

        init(&conn).unwrap();

        for c in ["amends_id", "amended_by", "amend_reason"] {
            assert!(
                column_exists(&conn, "voucher", c).unwrap(),
                "旧账套升级后必须补上 voucher.{c}（回归前 init 早退、列永远加不上）"
            );
        }
        // 版本号要真的推进，否则下次打开还会再走一遍迁移
        let v: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            v,
            SCHEMA_VERSION.to_string(),
            "版本号没推进 = 下次打开白跑一遍迁移"
        );
        // 幂等：再跑一次不报错
        init(&conn).unwrap();
        for c in ["amends_id", "amended_by", "amend_reason"] {
            assert!(column_exists(&conn, "voucher", c).unwrap());
        }
    }

    /// 回归：v55 删冗余列 `so_line.qty_shipped` / `po_line.qty_received`。
    /// 全新账套（DDL 已不含）幂等跳过；带旧列的存量账套升级后必须真的删掉。
    #[test]
    fn old_book_upgrade_drops_redundant_line_progress_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        // 造出「v54、仍带冗余列」的存量账套
        conn.execute_batch(
            "ALTER TABLE so_line ADD COLUMN qty_shipped TEXT NOT NULL DEFAULT '0';
             ALTER TABLE po_line ADD COLUMN qty_received TEXT NOT NULL DEFAULT '0';
             INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','54');",
        )
        .unwrap();
        assert!(column_exists(&conn, "so_line", "qty_shipped").unwrap());
        assert!(column_exists(&conn, "po_line", "qty_received").unwrap());

        init(&conn).unwrap();

        assert!(
            !column_exists(&conn, "so_line", "qty_shipped").unwrap(),
            "升级后必须删掉 so_line.qty_shipped（执行进度从 so_shipment 汇总）"
        );
        assert!(
            !column_exists(&conn, "po_line", "qty_received").unwrap(),
            "升级后必须删掉 po_line.qty_received（执行进度从 po_receipt 汇总）"
        );
        // 版本号要真的推进，否则下次打开还会再走一遍迁移
        let v: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            v,
            SCHEMA_VERSION.to_string(),
            "版本号没推进 = 下次打开白跑一遍迁移"
        );
        // 幂等：再跑一次不报错
        init(&conn).unwrap();
        assert!(!column_exists(&conn, "so_line", "qty_shipped").unwrap());
        assert!(!column_exists(&conn, "po_line", "qty_received").unwrap());
    }

    /// v55 → v56：删订单级冗余列 `sales_order.shipped_amount` / `purchase_order.received_amount`
    #[test]
    fn old_book_upgrade_drops_redundant_order_progress_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        // 造出「v55、仍带订单级冗余列」的存量账套
        conn.execute_batch(
            "ALTER TABLE sales_order ADD COLUMN shipped_amount TEXT NOT NULL DEFAULT '0';
             ALTER TABLE purchase_order ADD COLUMN received_amount TEXT NOT NULL DEFAULT '0';
             INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','55');",
        )
        .unwrap();
        assert!(column_exists(&conn, "sales_order", "shipped_amount").unwrap());
        assert!(column_exists(&conn, "purchase_order", "received_amount").unwrap());

        init(&conn).unwrap();

        assert!(
            !column_exists(&conn, "sales_order", "shipped_amount").unwrap(),
            "升级后必须删掉 sales_order.shipped_amount（执行进度从 so_shipment 汇总）"
        );
        assert!(
            !column_exists(&conn, "purchase_order", "received_amount").unwrap(),
            "升级后必须删掉 purchase_order.received_amount（执行进度从 po_receipt 汇总）"
        );
        let v: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION.to_string(), "版本号没推进");
        // 幂等：再跑一次不报错
        init(&conn).unwrap();
        assert!(!column_exists(&conn, "sales_order", "shipped_amount").unwrap());
        assert!(!column_exists(&conn, "purchase_order", "received_amount").unwrap());
    }

    /// v57：发货通知补 `qty_done`，历史已发通知要补齐成「整条已发」，
    /// 否则升级后老通知会显示成「已发货 0 / 10」，看着像数据丢了
    #[test]
    fn old_book_upgrade_backfills_ship_notice_qty_done() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        // 造出「v56、ship_notice 还没有 qty_done」的存量账套
        conn.execute_batch(
            "ALTER TABLE ship_notice DROP COLUMN qty_done;
             INSERT INTO ship_notice(so_id,qty,date,status,memo,created_by,created_at)
                 VALUES(1,'3','2026-01-05','shipped','老通知','u','');
             INSERT INTO ship_notice(so_id,qty,date,status,memo,created_by,created_at)
                 VALUES(1,'4','2026-01-06','pending','还没发','u','');
             INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','56');",
        )
        .unwrap();
        assert!(!column_exists(&conn, "ship_notice", "qty_done").unwrap());

        init(&conn).unwrap();

        assert!(
            column_exists(&conn, "ship_notice", "qty_done").unwrap(),
            "升级后必须补上 qty_done"
        );
        // 历史已发通知：qty_done 必须等于 qty（老语义是整条完成）
        let done: String = conn
            .query_row(
                "SELECT qty_done FROM ship_notice WHERE status='shipped'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(done, "3", "已发通知要补齐成整条已发，不能留 0");
        // 待发通知：还是 0，别凭空占数量
        let pending_done: String = conn
            .query_row(
                "SELECT qty_done FROM ship_notice WHERE status='pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending_done, "0", "待发通知不该被补成已发");
        // 幂等：再跑一次不报错、不重复加列
        init(&conn).unwrap();
        let v: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION.to_string());
    }

    /// v57 → v58：旧账套没有 `opening_settle` 表，升级后必须补上，
    /// 而且已有数据（期初单、核销记录）不能丢。
    #[test]
    fn old_book_upgrade_creates_opening_settle_table() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        // 造出「v57、还没有 opening_settle」的存量账套
        conn.execute_batch(
            "DROP TABLE IF EXISTS opening_settle;
             INSERT INTO arap_opening(kind,party_code,party_name,doc_no,doc_date,amount,memo,
                 created_by,created_at)
                 VALUES('ar','C01','客户甲','XS-OLD','2025-11-01','5000','','u','');
             INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','57');",
        )
        .unwrap();
        assert!(!column_exists(&conn, "opening_settle", "opening_id").unwrap());

        init(&conn).unwrap();

        assert!(
            column_exists(&conn, "opening_settle", "opening_id").unwrap(),
            "升级后必须建出 opening_settle 表"
        );
        // 期初单不能丢
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM arap_opening", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "升级不能动已有期初明细");
        // 表结构要带齐外键与唯一约束：外键保证「期初单/分录删了核销记录跟着走」，
        // 唯一约束保证同一对（期初单, 分录）只有一条累加记录。
        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='opening_settle'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            ddl.contains("REFERENCES arap_opening(id) ON DELETE CASCADE"),
            "opening_id 必须挂到 arap_opening 且级联删除：{ddl}"
        );
        assert!(
            ddl.contains("REFERENCES voucher_entry(id) ON DELETE CASCADE"),
            "to_entry 必须挂到 voucher_entry 且级联删除：{ddl}"
        );
        assert!(
            ddl.contains("UNIQUE(opening_id, to_entry)"),
            "同一对（期初单, 分录）只能有一条记录：{ddl}"
        );
        // 幂等
        init(&conn).unwrap();
        let v: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION.to_string());
    }

    /// v62 → v63：按吨记价的折算系数统一成「米重 kg/支」。
    ///
    /// 这是**纯数据迁移**，最容易犯的错误是改得太狠（把用户的 0.158 kg 又 ×1000）
    /// 或者改得太松（0.000158 吨不换算 → 报价静默差 1000 倍）。三种典型行都要覆盖。
    #[test]
    fn old_book_upgrade_converts_ton_factor_to_meter_weight() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(DDL).unwrap();
        conn.execute_batch(
            "INSERT INTO item_calc_unit(item_code,calc_unit,factor,scale,memo)
                 VALUES('MB-TON','吨','0.000158',4,'按吨录的，要换成米重');
             INSERT INTO item_calc_unit(item_code,calc_unit,factor,scale,memo)
                 VALUES('MB-KG','吨','0.158',4,'已经是米重，不能再乘 1000');
             INSERT INTO item_calc_unit(item_code,calc_unit,factor,scale,memo)
                 VALUES('MB-ODD','吨','1500',2,'数量级明显不是米，别动');
             INSERT INTO item_calc_unit(item_code,calc_unit,factor,scale,memo)
                 VALUES('MB-SQ','㎡','0.0234',2,'别的口径不该被碰');
             INSERT OR REPLACE INTO meta(key,value) VALUES('schema_version','62');",
        )
        .unwrap();

        init(&conn).unwrap();

        let get = |item: &str| -> (String, i64) {
            conn.query_row(
                "SELECT factor,scale FROM item_calc_unit WHERE item_code=?1",
                [item],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        let (ton, ton_scale) = get("MB-TON");
        assert_eq!(
            fincore::Money::parse(&ton).unwrap(),
            fincore::Money::parse("0.158").unwrap(),
            "0.000158 吨/支 要换成 0.158 kg/支"
        );
        assert!(ton_scale >= 6, "按吨的折合量至少要 6 位小数：{ton_scale}");
        let (kg, kg_scale) = get("MB-KG");
        assert_eq!(
            fincore::Money::parse(&kg).unwrap(),
            fincore::Money::parse("0.158").unwrap(),
            "已经是米重的不能被再乘 1000"
        );
        assert!(kg_scale >= 6);
        let (odd, _) = get("MB-ODD");
        assert_eq!(
            fincore::Money::parse(&odd).unwrap(),
            fincore::Money::parse("1500").unwrap(),
            "数量级 >= 1 的一律不动，猜错就是 1000 倍"
        );
        let (sq, sq_scale) = get("MB-SQ");
        assert_eq!(
            fincore::Money::parse(&sq).unwrap(),
            fincore::Money::parse("0.0234").unwrap(),
            "别的口径不该被迁移碰"
        );
        assert_eq!(sq_scale, 2, "别的口径的位数也不该被抬");
        // 幂等：再跑一次不能再乘一次 1000
        init(&conn).unwrap();
        let (again, _) = get("MB-TON");
        assert_eq!(
            fincore::Money::parse(&again).unwrap(),
            fincore::Money::parse("0.158").unwrap(),
            "重复升级不能反复乘 1000"
        );
    }

    /// v60 的复合索引必须真的建出来，且被优化器选中。
    ///
    /// 只断言「索引存在」是不够的 —— `account_detail` 的期初条件从 JOIN 来的
    /// `v.period` 改成本表的 `e.period` 之后，SQLite 才会用这条索引。任何一边
    /// 写错（索引列顺序反了、条件又改回 `v.period`），索引就退化成摆设，
    /// 而功能测试全绿（结果一样，只是慢）。所以这里直接断言查询计划。
    #[test]
    fn account_detail_opening_query_uses_composite_index() {
        let conn = Connection::open_in_memory().unwrap();
        init(&conn).unwrap();

        let idx = indexes_of(&conn, "voucher_entry");
        assert!(
            idx.iter().any(|n| n == "idx_entry_acct_period"),
            "v60 必须建出 idx_entry_acct_period，实际有：{idx:?}"
        );
        assert_eq!(
            index_columns(&conn, "idx_entry_acct_period"),
            vec!["account_code".to_string(), "period".to_string()],
            "列顺序必须是 (account_code, period)：反过来只对 period 范围有效，等于没建"
        );

        // 直接引用 balances 里的真实 SQL 常量，不在这里另抄一份 ——
        // 抄一份的话，改了 balances 而忘了改这里，测试照旧绿（只是索引悄悄失效）
        let sql = format!("EXPLAIN QUERY PLAN\n{}", crate::balances::ACCT_BEGIN_SQL);
        let mut st = conn.prepare(&sql).unwrap();
        let plan: Vec<String> = st
            .query_map(rusqlite::params!["1001", 202601], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("idx_entry_acct_period"),
            "期初查询必须走复合索引，当前计划：{joined}"
        );
        // 关键断言：**期间条件本身也要落在索引里**（`account_code=? AND period<?`）。
        //
        // 只断言「计划里出现 idx_entry_acct_period」是不够的 —— 把条件改回
        // `v.period` 之后，计划仍然是 `SEARCH e USING INDEX idx_entry_acct_period
        // (account_code=?)`，索引名字照样出现，只是第二列没用上、退化成
        // 「按科目取全期间再逐行回表」，实测从 5.82ms 退回 12.94ms。实测过的坑，
        // 所以这里断言的是索引被用到的**列组合**。
        assert!(
            joined.contains("account_code=? AND period<"),
            "期间条件没进索引（多半是条件又改回了 JOIN 来的 v.period）：{joined}"
        );

        // 明细段同理：区间条件也必须落在同一张复合索引上
        let sql = format!("EXPLAIN QUERY PLAN\n{}", crate::balances::ACCT_DETAIL_SQL);
        let mut st = conn.prepare(&sql).unwrap();
        let plan: Vec<String> = st
            .query_map(rusqlite::params!["1001", 202601, 202603], |r| {
                r.get::<_, String>(3)
            })
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("idx_entry_acct_period"),
            "明细查询必须走复合索引，当前计划：{joined}"
        );
        assert!(
            joined.contains("account_code=? AND period>?"),
            "明细的区间条件没进索引（多半是条件又改回了 JOIN 来的 v.period）：{joined}"
        );
    }

    /// 分录表冗余列 `voucher_entry.period` 必须始终等于所属凭证的期间。
    ///
    /// v60 让期初查询只信 `e.period`，这个前提一旦破掉就是**静默算错账**：
    /// 凭证从 3 月改到 5 月，分录仍标 3 月 → 4 月的期初把它算进去、5 月的反而不算。
    /// 当前唯一的改期间路径是 `vouchers::save_in` 的 UPDATE 分支，它先删后重插分录，
    /// 所以天然同步；本用例把这层依赖钉死，防止以后有人「只 UPDATE voucher」。
    #[test]
    fn entry_period_follows_voucher_period_on_edit() {
        use crate::tests::mem;
        use fincore::Money;
        let db = mem();
        let mut p1 = fincore::Period::new(2026, 3).unwrap();
        let mut v = fincore::Voucher::new(p1, p1.first_day(), "记", 1);
        v.push_entry(fincore::Entry {
            debit: Money::parse("100").unwrap(),
            ..fincore::Entry::new(1, "1001", "改期间前")
        });
        v.push_entry(fincore::Entry {
            credit: Money::parse("100").unwrap(),
            ..fincore::Entry::new(2, "600101", "改期间前")
        });
        let id = crate::vouchers::save(&db, &mut v).unwrap();
        let got: Vec<i32> = {
            let mut st = db
                .conn()
                .prepare("SELECT period FROM voucher_entry WHERE voucher_id=?1")
                .unwrap();
            st.query_map([id], |r| r.get(0))
                .unwrap()
                .map(|x| x.unwrap())
                .collect()
        };
        assert_eq!(got, vec![p1.ymm(), p1.ymm()], "新建时分录期间应与凭证一致");

        // 改期间到 5 月：分录的冗余列必须跟着变
        p1 = fincore::Period::new(2026, 5).unwrap();
        v.period = p1;
        v.date = p1.first_day();
        crate::vouchers::save(&db, &mut v).unwrap();
        let got: Vec<i32> = {
            let mut st = db
                .conn()
                .prepare("SELECT period FROM voucher_entry WHERE voucher_id=?1")
                .unwrap();
            st.query_map([id], |r| r.get(0))
                .unwrap()
                .map(|x| x.unwrap())
                .collect()
        };
        assert_eq!(
            got,
            vec![p1.ymm(), p1.ymm()],
            "改期间后分录的冗余 period 必须同步，否则 v60 的期初查询会算错账"
        );
        // 并且与凭证表本身的期间一致（双保险，防两处各写一套）
        let vp: i64 = db
            .conn()
            .query_row("SELECT period FROM voucher WHERE id=?1", [id], |r| r.get(0))
            .unwrap();
        assert_eq!(vp, p1.ymm() as i64);
    }

    /// 全库不应存在「分录期间 ≠ 凭证期间」的存量脏数据。
    ///
    /// v60 之前没人校验过这一致性（查询走 JOIN，脏了也看不出来）。现在期初
    /// 查询只信 `voucher_entry.period`，所以升级路径必须干净：本用例在真实
    /// 写入流程（新建 → 过账 → 改期间 → 反记账改）之后做一次全库比对。
    #[test]
    fn no_entry_period_drift_after_full_lifecycle() {
        use crate::tests::mem;
        use fincore::Money;
        let db = mem();
        let p = fincore::Period::new(2026, 2).unwrap();
        let mut v = fincore::Voucher::new(p, p.first_day(), "记", 1);
        v.push_entry(fincore::Entry {
            debit: Money::parse("50").unwrap(),
            ..fincore::Entry::new(1, "1001", "x")
        });
        v.push_entry(fincore::Entry {
            credit: Money::parse("50").unwrap(),
            ..fincore::Entry::new(2, "600101", "x")
        });
        let id = crate::vouchers::save(&db, &mut v).unwrap();
        crate::vouchers::post(&db, id, "u").unwrap();
        crate::vouchers::unpost(&db, id).unwrap();
        let p2 = fincore::Period::new(2026, 4).unwrap();
        v.period = p2;
        v.date = p2.first_day();
        crate::vouchers::save(&db, &mut v).unwrap();

        let drift: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM voucher_entry e JOIN voucher v ON v.id=e.voucher_id
                 WHERE e.period <> v.period",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(drift, 0, "存在分录期间与凭证期间不一致的脏行");
    }
}
