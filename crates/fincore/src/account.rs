//! 会计科目体系
//!
//! 按《企业会计准则》组织：资产 / 负债 / 共同 / 所有者权益 / 成本 / 收入 / 费用。
//! 科目编码采用分级定长，默认 `4-2-2-2`（如 `1001` → `100101` → `10010101`），
//! 与金蝶、用友的编码习惯一致。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::error::{FinError, Issues};
use crate::money::Money;
use crate::period::Period;

/// 余额方向
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// 借
    Debit,
    /// 贷
    Credit,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Direction::Debit => "借",
            Direction::Credit => "贷",
        }
    }
    pub fn opposite(self) -> Direction {
        match self {
            Direction::Debit => Direction::Credit,
            Direction::Credit => Direction::Debit,
        }
    }
    /// 借方为 +1，贷方为 -1。所有余额计算都在这个符号约定下进行。
    pub fn sign(self) -> i32 {
        match self {
            Direction::Debit => 1,
            Direction::Credit => -1,
        }
    }
    pub fn from_sign(s: i32) -> Direction {
        if s < 0 {
            Direction::Credit
        } else {
            Direction::Debit
        }
    }
}

/// 科目类别
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcctCategory {
    /// 资产
    Asset,
    /// 负债
    Liability,
    /// 共同类
    Common,
    /// 所有者权益
    Equity,
    /// 成本
    Cost,
    /// 收入（损益类）
    Income,
    /// 费用（损益类）
    Expense,
}

impl AcctCategory {
    pub fn label(self) -> &'static str {
        match self {
            AcctCategory::Asset => "资产",
            AcctCategory::Liability => "负债",
            AcctCategory::Common => "共同",
            AcctCategory::Equity => "权益",
            AcctCategory::Cost => "成本",
            AcctCategory::Income => "收入",
            AcctCategory::Expense => "费用",
        }
    }

    /// 归属的会计要素（利润表/资产负债表的取数大类）
    pub fn element(self) -> &'static str {
        match self {
            AcctCategory::Asset => "资产",
            AcctCategory::Liability => "负债",
            AcctCategory::Common => "共同",
            AcctCategory::Equity => "所有者权益",
            AcctCategory::Cost => "成本",
            AcctCategory::Income | AcctCategory::Expense => "损益",
        }
    }

    /// 该类别的默认余额方向
    pub fn default_dir(self) -> Direction {
        match self {
            AcctCategory::Asset
            | AcctCategory::Cost
            | AcctCategory::Expense
            | AcctCategory::Common => Direction::Debit,
            AcctCategory::Liability | AcctCategory::Equity | AcctCategory::Income => {
                Direction::Credit
            }
        }
    }

    /// 是否属于损益类（参与期末结转）
    pub fn is_profit_loss(self) -> bool {
        matches!(self, AcctCategory::Income | AcctCategory::Expense)
    }

    /// 是否属于资产负债表科目
    pub fn is_balance_sheet(self) -> bool {
        matches!(
            self,
            AcctCategory::Asset
                | AcctCategory::Liability
                | AcctCategory::Common
                | AcctCategory::Equity
        )
    }

    /// 由首位数字推断类别（用于导入外部科目表）
    pub fn from_code(code: &str) -> Option<AcctCategory> {
        match code.chars().next()? {
            '1' => Some(AcctCategory::Asset),
            '2' => Some(AcctCategory::Liability),
            '3' => Some(AcctCategory::Common),
            '4' => Some(AcctCategory::Equity),
            '5' => Some(AcctCategory::Cost),
            '6' => {
                // 损益类：60xx 收入 / 61xx 投资收益等 / 63xx 营业外收入 为收入，其余为费用
                let n: u32 = code.get(0..2).and_then(|s| s.parse().ok()).unwrap_or(60);
                match n {
                    60 | 61 | 63 => Some(AcctCategory::Income),
                    _ => Some(AcctCategory::Expense),
                }
            }
            _ => None,
        }
    }

    pub fn all() -> &'static [AcctCategory] {
        &[
            AcctCategory::Asset,
            AcctCategory::Liability,
            AcctCategory::Common,
            AcctCategory::Equity,
            AcctCategory::Cost,
            AcctCategory::Income,
            AcctCategory::Expense,
        ]
    }
}

// ---------------------------------------------------------------------------
// 辅助核算
// ---------------------------------------------------------------------------

/// 辅助核算维度
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuxKind {
    /// 客户（应收账款往来）
    Customer,
    /// 供应商（应付账款往来）
    Supplier,
    /// 部门
    Dept,
    /// 职员
    Employee,
    /// 项目
    Project,
    /// 存货
    Item,
    /// 现金流量项目
    CashFlow,
    /// 银行账户
    Bank,
}

impl AuxKind {
    pub const ALL: &'static [AuxKind] = &[
        AuxKind::Customer,
        AuxKind::Supplier,
        AuxKind::Dept,
        AuxKind::Employee,
        AuxKind::Project,
        AuxKind::Item,
        AuxKind::CashFlow,
        AuxKind::Bank,
    ];

    /// 参与余额聚合的维度（不含现金流量项目）
    pub const BALANCE_DIMS: &'static [AuxKind] = &[
        AuxKind::Customer,
        AuxKind::Supplier,
        AuxKind::Dept,
        AuxKind::Employee,
        AuxKind::Project,
        AuxKind::Item,
        AuxKind::Bank,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AuxKind::Customer => "客户",
            AuxKind::Supplier => "供应商",
            AuxKind::Dept => "部门",
            AuxKind::Employee => "职员",
            AuxKind::Project => "项目",
            AuxKind::Item => "存货",
            AuxKind::CashFlow => "现金流量",
            AuxKind::Bank => "银行账户",
        }
    }
    pub fn code(self) -> &'static str {
        match self {
            AuxKind::Customer => "customer",
            AuxKind::Supplier => "supplier",
            AuxKind::Dept => "dept",
            AuxKind::Employee => "employee",
            AuxKind::Project => "project",
            AuxKind::Item => "item",
            AuxKind::CashFlow => "cashflow",
            AuxKind::Bank => "bank",
        }
    }
    pub fn from_code(s: &str) -> Option<AuxKind> {
        AuxKind::ALL.iter().copied().find(|k| k.code() == s)
    }
    pub fn bit(self) -> u32 {
        match self {
            AuxKind::Customer => 1 << 0,
            AuxKind::Supplier => 1 << 1,
            AuxKind::Dept => 1 << 2,
            AuxKind::Employee => 1 << 3,
            AuxKind::Project => 1 << 4,
            AuxKind::Item => 1 << 5,
            AuxKind::CashFlow => 1 << 6,
            AuxKind::Bank => 1 << 7,
        }
    }
}

/// 科目启用的辅助核算维度（位掩码）
#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Hash)]
pub struct AuxMask(pub u32);

impl std::fmt::Debug for AuxMask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AuxMask({:#010b})", self.0)
    }
}

impl AuxMask {
    pub const NONE: AuxMask = AuxMask(0);

    pub fn contains(self, k: AuxKind) -> bool {
        self.0 & k.bit() != 0
    }
    pub fn with(mut self, k: AuxKind) -> Self {
        self.0 |= k.bit();
        self
    }
    pub fn without(mut self, k: AuxKind) -> Self {
        self.0 &= !k.bit();
        self
    }
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub fn list(self) -> Vec<AuxKind> {
        AuxKind::ALL
            .iter()
            .copied()
            .filter(|k| self.contains(*k))
            .collect()
    }
    pub fn from_list(list: &[AuxKind]) -> Self {
        let mut m = AuxMask::NONE;
        for k in list {
            m = m.with(*k);
        }
        m
    }
    pub fn set(&mut self, k: AuxKind, on: bool) {
        *self = if on { self.with(k) } else { self.without(k) };
    }
}

// ---------------------------------------------------------------------------
// 科目
// ---------------------------------------------------------------------------

/// 会计科目
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Account {
    /// 科目编码，如 `1001`
    pub code: String,
    /// 科目名称，如 `库存现金`
    pub name: String,
    /// 科目类别
    pub category: AcctCategory,
    /// 余额方向
    pub dir: Direction,
    /// 启用的辅助核算维度
    pub aux: AuxMask,
    /// 数量核算单位（如"吨"、"件"），None 表示不核算数量
    pub unit: Option<String>,
    /// 外币核算币种代码（如 USD），None 表示只核算人民币
    pub currency: Option<String>,
    /// 是否核算数量
    pub has_qty: bool,
    /// 是否为现金科目（现金日记账 / 现金流量表取数）
    pub is_cash: bool,
    /// 是否为银行科目（银行日记账 / 银行对账）
    pub is_bank: bool,
    /// 默认现金流量项目编码
    pub cash_flow_item: Option<String>,
    /// 资产负债表项目（用于报表取数，留空则按科目类别归集）
    pub bs_item: Option<String>,
    /// 利润表项目
    pub pl_item: Option<String>,
    /// 停用
    pub disabled: bool,
    /// 备注
    pub memo: String,
}

impl Account {
    pub fn new(code: impl Into<String>, name: impl Into<String>, category: AcctCategory) -> Self {
        Self {
            code: code.into(),
            name: name.into(),
            category,
            dir: category.default_dir(),
            aux: AuxMask::NONE,
            unit: None,
            currency: None,
            has_qty: false,
            is_cash: false,
            is_bank: false,
            cash_flow_item: None,
            bs_item: None,
            pl_item: None,
            disabled: false,
            memo: String::new(),
        }
    }

    /// 由编码推断类别与方向
    pub fn from_code(code: &str, name: &str) -> Result<Self, FinError> {
        let cat = AcctCategory::from_code(code)
            .ok_or_else(|| FinError::msg(format!("无法由编码 {code} 推断科目类别")))?;
        Ok(Account::new(code, name, cat))
    }

    pub fn level(&self, segs: &[u8]) -> u8 {
        Account::level_of(&self.code, segs)
    }

    /// 根据级长定义推算编码所处级次
    pub fn level_of(code: &str, segs: &[u8]) -> u8 {
        let mut sum = 0usize;
        for (i, s) in segs.iter().enumerate() {
            sum += *s as usize;
            if code.len() == sum {
                return (i + 1) as u8;
            }
            if code.len() < sum {
                return (i + 1) as u8;
            }
        }
        segs.len() as u8
    }

    /// 取父级编码
    pub fn parent_code(&self, segs: &[u8]) -> Option<String> {
        Account::parent_of(&self.code, segs)
    }

    pub fn parent_of(code: &str, segs: &[u8]) -> Option<String> {
        let lvl = Account::level_of(code, segs) as usize;
        if lvl <= 1 {
            return None;
        }
        let len: usize = segs.iter().take(lvl - 1).map(|s| *s as usize).sum();
        // 非法编码（非 ASCII/长度不在级长边界）不 panic，按"无上级"处理
        code.get(..len).map(|s| s.to_string())
    }

    /// 该级次的编码长度
    pub fn code_len_of_level(segs: &[u8], level: u8) -> usize {
        segs.iter().take(level as usize).map(|s| *s as usize).sum()
    }
}

// ---------------------------------------------------------------------------
// 科目表（含树形关系）
// ---------------------------------------------------------------------------

/// 科目编码级长方案，默认 4-2-2-2
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeScheme(pub Vec<u8>);

impl Default for CodeScheme {
    fn default() -> Self {
        CodeScheme(vec![4, 2, 2, 2, 2])
    }
}

impl CodeScheme {
    pub fn max_len(&self) -> usize {
        self.0.iter().map(|s| *s as usize).sum()
    }
    /// 校验编码是否符合级长方案
    pub fn is_valid_code(&self, code: &str) -> bool {
        if code.is_empty() || !code.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        let mut sum = 0usize;
        for s in &self.0 {
            sum += *s as usize;
            if code.len() == sum {
                return true;
            }
        }
        false
    }
    /// 给定父编码，生成新子编码的建议前缀长度
    pub fn child_len(&self, parent: &str) -> usize {
        let lvl = Account::level_of(parent, &self.0) as usize;
        self.0.iter().take(lvl + 1).map(|s| *s as usize).sum()
    }
}

/// 科目表：内存中的科目树，提供查询、增删改与合法性校验
#[derive(Clone, Debug, Default)]
pub struct Chart {
    accounts: BTreeMap<String, Account>,
    scheme: CodeScheme,
}

impl Chart {
    pub fn new(scheme: CodeScheme) -> Self {
        Self {
            accounts: BTreeMap::new(),
            scheme,
        }
    }

    pub fn with_accounts(scheme: CodeScheme, accounts: Vec<Account>) -> Self {
        let mut m = BTreeMap::new();
        for a in accounts {
            m.insert(a.code.clone(), a);
        }
        Self {
            accounts: m,
            scheme,
        }
    }

    #[inline]
    pub fn scheme(&self) -> &CodeScheme {
        &self.scheme
    }
    pub fn set_scheme(&mut self, s: CodeScheme) {
        self.scheme = s;
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.accounts.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    pub fn get(&self, code: &str) -> Option<&Account> {
        self.accounts.get(code)
    }
    pub fn get_mut(&mut self, code: &str) -> Option<&mut Account> {
        self.accounts.get_mut(code)
    }
    pub fn contains(&self, code: &str) -> bool {
        self.accounts.contains_key(code)
    }

    pub fn all(&self) -> Vec<&Account> {
        self.accounts.values().collect()
    }
    pub fn all_owned(&self) -> Vec<Account> {
        self.accounts.values().cloned().collect()
    }
    pub fn codes(&self) -> BTreeSet<String> {
        self.accounts.keys().cloned().collect()
    }

    pub fn level(&self, code: &str) -> u8 {
        Account::level_of(code, &self.scheme.0)
    }

    /// 直接下级（按编码排序）
    pub fn children(&self, code: &str) -> Vec<&Account> {
        let target_lvl = self.level(code) as usize + 1;
        let prefix = code;
        self.accounts
            .values()
            .filter(|a| {
                a.code.starts_with(prefix)
                    && a.code.len() > prefix.len()
                    && self.level(&a.code) as usize == target_lvl
            })
            .collect()
    }

    /// 所有后代（含多级）
    pub fn descendants(&self, code: &str) -> Vec<&Account> {
        self.accounts
            .values()
            .filter(|a| a.code.starts_with(code) && a.code != code)
            .collect()
    }

    /// 自身及所有后代编码（用于余额汇总的 SQL IN 条件）
    pub fn self_and_descendant_codes(&self, code: &str) -> Vec<String> {
        let mut v: Vec<String> = self
            .accounts
            .keys()
            .filter(|c| *c == code || (c.starts_with(code)))
            .cloned()
            .collect();
        v.sort();
        v
    }

    /// 是否末级科目（无下级）。末级科目才能直接记账。
    pub fn is_leaf(&self, code: &str) -> bool {
        self.children(code).is_empty()
    }

    /// 全路径名称，如 `银行存款 - 工商银行 - 基本户`
    pub fn full_name(&self, code: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut cur = code.to_string();
        while let Some(a) = self.accounts.get(&cur) {
            parts.push(a.name.clone());
            match self.parent_code(&cur) {
                Some(p) => cur = p,
                None => break,
            }
        }
        parts.reverse();
        parts.join(" / ")
    }

    pub fn parent_code(&self, code: &str) -> Option<String> {
        Account::parent_of(code, &self.scheme.0)
    }

    /// 新增科目，返回校验问题
    pub fn validate_new(&self, a: &Account) -> Issues {
        let mut iss = self.validate_fields(a);
        iss.check(
            !self.contains(&a.code),
            format!("科目编码 {} 已存在", a.code),
        );
        iss
    }

    /// 校验一条**已存在**科目的修改（编码不变，因此不查重）。
    pub fn validate_edit(&self, a: &Account) -> Issues {
        self.validate_fields(a)
    }

    /// 新增/修改共用的字段校验：编码格式、名称、上级科目存在性。
    fn validate_fields(&self, a: &Account) -> Issues {
        let mut iss = Issues::new();
        iss.check(!a.code.is_empty(), "科目编码不能为空");
        iss.check(!a.name.trim().is_empty(), "科目名称不能为空");
        iss.check(
            self.scheme.is_valid_code(&a.code),
            format!(
                "科目编码 {} 不符合级长方案（可用长度：{}）",
                a.code,
                self.scheme
                    .0
                    .iter()
                    .scan(0usize, |st, s| {
                        *st += *s as usize;
                        Some(*st)
                    })
                    .map(|x| x.to_string())
                    .collect::<Vec<_>>()
                    .join("/")
            ),
        );
        if let Some(p) = self.parent_code(&a.code) {
            match self.get(&p) {
                None => iss.push(format!("上级科目 {p} 不存在，请先建立上级科目")),
                Some(pa) => {
                    // 上级若已停用，仍允许新增下级，但给出提醒，避免用户误以为建成功了却用不上
                    if pa.disabled {
                        iss.push(format!("上级科目 {p} 已停用，新增的下级科目同样不可用"));
                    }
                }
            }
        }
        iss
    }

    /// 删除科目前的可行性检查
    pub fn validate_delete(&self, code: &str) -> Issues {
        let mut iss = Issues::new();
        match self.get(code) {
            None => iss.push(format!("科目 {code} 不存在")),
            Some(_) => {
                if !self.children(code).is_empty() {
                    iss.push("存在下级科目，不能删除");
                }
            }
        }
        iss
    }

    pub fn insert(&mut self, a: Account) {
        self.accounts.insert(a.code.clone(), a);
    }

    pub fn remove(&mut self, code: &str) -> Option<Account> {
        self.accounts.remove(code)
    }
}

// ---------------------------------------------------------------------------
// 期初余额
// ---------------------------------------------------------------------------

/// 期初余额行（按科目 + 辅助核算维度）
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BeginBalance {
    pub account_code: String,
    /// 辅助核算值组合（与分录同一结构）
    pub aux: crate::voucher::AuxRef,
    /// 年初余额（带符号：正=借，负=贷）
    pub year_begin: Money,
    /// 启用期之前的累计借方发生额
    pub debit_accum: Money,
    /// 启用期之前的累计贷方发生额
    pub credit_accum: Money,
    /// 期初数量（带符号）
    pub qty_begin: Option<Money>,
}

impl BeginBalance {
    /// 启用期期初余额 = 年初 + 累计借 - 累计贷
    pub fn period_begin(&self) -> Money {
        self.year_begin + self.debit_accum - self.credit_accum
    }
    /// 本年累计借方（利润表取数用）
    pub fn year_debit(&self) -> Money {
        self.debit_accum
    }
    pub fn year_credit(&self) -> Money {
        self.credit_accum
    }
}

/// 账套参数
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BookOptions {
    /// 科目编码级长
    pub code_scheme: Vec<u8>,
    /// 启用期间
    pub start_period: Period,
    /// 本位币
    pub base_currency: String,
    /// 企业名称
    pub company: String,
    /// 纳税识别号
    pub tax_no: String,
    /// 启用数量核算
    pub enable_qty: bool,
    /// 启用外币核算
    pub enable_foreign: bool,
    /// 启用生产制造模块（MRP 运算 / MPS 排产 / 工艺路线 / 工序报工）。
    /// 小财务暂时用不到可关掉，侧栏「生产制造」整组隐藏；功能本身不删，
    /// 取消勾选即恢复。
    #[serde(default)]
    pub enable_production: bool,
    /// 启用审核环节（未记账 → 已审核 → 已记账）。
    ///
    /// 默认**开启**（对标金蝶云·星空默认流程 + 会计内控底线）：制单、审核、记账
    /// 三权分离是账务系统最基本的一道内控，默认关等于「谁录的单谁就能记」，账一
    /// 旦记错只能靠事后反结转补救。
    ///
    /// 代价是制单→记账从 2 步变 3 步，小微/单账套用户会觉得多一步摩擦，可以在
    /// 账套参数里关掉——但**新建账套不再默认关**，要关得显式选，是一次有意识的
    /// 决定而不是继承来的默认值。
    ///
    /// 旧账套没有该字段时按关闭处理（`#[serde(default)]`），不追溯改存量账套的
    /// 工作流——那等于单方面改变他们已经习惯的操作顺序，且在途单据会卡住。
    #[serde(default)]
    pub enable_audit: bool,
    /// 出纳签字前置（**默认开启**）：**涉及现金/银行科目**的凭证须出纳签字才能记账。
    ///
    /// 为什么默认开而不是默认关：现金/银行是内控风险最高的一块，而「默认关」意味着
    /// 一套新建的账套**默认就是绕过出纳的** —— 谁都不必做任何决定，就已经在绕了。
    /// 与 `enable_audit` 保持同一取向（默认开、要关得显式关）。
    ///
    /// 单人记账、或确实没有出纳岗的小微企业，可以在账套参数里显式关掉 ——
    /// 建账向导也会问「有没有出纳」并据此设默认值。
    ///
    /// 旧账套没有该字段时按关闭处理（`#[serde(default)]`）：不追溯改存量账套 ——
    /// 那等于单方面改变他们已经习惯的操作顺序，且在途单据会卡住。
    #[serde(default)]
    pub require_cashier: bool,
    /// （已废弃）审核环节已移除：未记账凭证核对后直接记账。
    /// 字段仅为兼容旧账套序列化而保留，不再生效。
    pub require_audit: bool,
    /// 业务凭证默认科目（收付款单 / 发货收入 / 暂估等自动生成用）
    #[serde(default)]
    pub biz_accounts: BizAccounts,
    /// 预算控制：off/空=关闭（默认）、warn=超预算仅提醒放行、strong=超预算拒绝保存
    #[serde(default)]
    pub budget_control: String,
    /// 单据号前缀自定义（键：po/so/req/quo/prod；空/缺省用内置默认 CG/XS/QG/BJ/SC）
    #[serde(default)]
    pub doc_prefixes: std::collections::BTreeMap<String, String>,
    /// 应收账款账龄起点口径：`ship`=发货日（默认，没发过货退回订单日）、
    /// `invoice`=开票日（没开过票退回发货日，再退回订单日）。
    ///
    /// 旧账套没有该字段时按发货日处理（`#[serde(default)]`），不追溯改存量口径。
    #[serde(default)]
    pub ar_aging_start: String,
    /// 款到发货（先款后货）：off/空=关闭（默认）、warn=收款不足仅提醒放行、strong=收款不足拒绝发货
    ///
    /// 判断口径是**累计**的：本次发货后累计应确认的收入金额（按订单含税总额比例摊），
    /// 必须 ≤ 该订单累计已收款。按单次比会漏掉「发一半收一半、再发一半没收」这种
    /// 越拖越多的情形。
    #[serde(default)]
    pub prepay_gate: String,
    /// 打印版式（纸张方向/字号/页边距/页码/落款）
    ///
    /// 存在账套参数里而不是本机配置：同一份报表在办公室和宿舍两台电脑上打出两种
    /// 版式是没道理的，「这套账的打印口径」本来就属于账套。
    /// 旧账套没有该字段时用默认值（`#[serde(default)]`），不追溯改存量行为。
    #[serde(default)]
    pub print: crate::print::PrintOptions,
    /// 银行/现金账户透支：off/空=只提醒（默认）、strong=余额变负时拒绝保存。
    ///
    /// 判据是「该明细科目此前余额 + 本张凭证净额 < 0」——存折上不会有负数余额，
    /// 出现负数几乎一定是漏记了一笔收款，或者这笔支出记错了账户。默认只提醒，
    /// 因为手续费先付后补、老账套补期初都可能一时为负，拦死会让人录不进账。
    #[serde(default)]
    pub strict_cash: String,
    /// 负库存：off/空=只提醒（默认）、strong=出库量超过结存时拒绝。
    ///
    /// 判据是「该存货截至本期的结存数量」（移动加权口径，重放全部流水得出），
    /// 出库量超过结存即为负库存。默认只提醒而不是直接拦：现实中存在
    /// 「先出库后补入库单」「期初尚未录全」这类暂时为负的情形，拦死会让人
    /// **录不进账**，反而逼着用户去改数据库。但必须提醒 —— 账上出现负库存
    /// 基本等于账已经错了（漏录入库、数量记错方向），不提示就永远不会被发现。
    #[serde(default)]
    pub negative_stock: String,
    /// 凭证字号方案
    pub voucher_words: Vec<String>,
}

/// 业务凭证默认科目配置（须为末级科目编码；空值生成时回退到本默认表）
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BizAccounts {
    /// 应收账款（客户辅助）
    pub ar: String,
    /// 应付账款（供应商辅助）
    pub ap: String,
    /// 主营业务收入
    pub income: String,
    /// 销项税额
    pub tax_sales: String,
    /// 暂估借方（材料/库存商品）默认科目：存货编码不在科目表时的回退
    pub material: String,
    /// 默认资金账户（银行/现金）
    pub fund: String,
}

impl Default for BizAccounts {
    fn default() -> Self {
        Self {
            ar: "112201".to_string(),
            ap: "220201".to_string(),
            income: "600101".to_string(),
            tax_sales: "22210102".to_string(),
            material: "140301".to_string(),
            fund: "100201".to_string(),
        }
    }
}

impl Default for BookOptions {
    fn default() -> Self {
        Self {
            code_scheme: vec![4, 2, 2, 2, 2],
            start_period: Period::default(),
            base_currency: "CNY".to_string(),
            // 默认值必须能过 `validate()`：企业名称会印在每张报表抬头和套打单据上，
            // 留空等于「报表没抬头」。建账向导会立刻覆盖成真实名称。
            company: "未命名单位".to_string(),
            tax_no: String::new(),
            enable_qty: false,
            enable_foreign: false,
            // 生产制造默认关：小微/纯财务账套不需要 MRP/排产/工序报工，
            // 侧栏「生产制造」整组隐藏，需要再在账套参数里显式开。
            enable_production: false,
            // 审核环节默认开（三权分离）；要关得在账套参数里显式关，是一次有意识的决定
            enable_audit: true,
            // 出纳签字同样默认开：现金/银行是内控风险最高的一块，
            // 「默认关」等于新建账套一出生就默认绕过出纳。
            require_cashier: true,
            require_audit: true,
            biz_accounts: BizAccounts::default(),
            budget_control: String::new(),
            doc_prefixes: std::collections::BTreeMap::new(),
            ar_aging_start: "ship".to_string(),
            prepay_gate: String::new(),
            print: crate::print::PrintOptions::default(),
            strict_cash: String::new(),
            negative_stock: String::new(),
            voucher_words: vec!["记".to_string()],
        }
    }
}

impl BookOptions {
    /// 结构校验（不查库）：返回空表示通过，否则每项是一句给人看的中文。
    ///
    /// ## 为什么放在这一层，而不是让界面对自己校验
    ///
    /// 写账套参数的路径有三条：桌面「账套参数」页、网页 `PUT /api/options`、建账向导。
    /// 校验写进界面，就等于「哪条路径忘了调，哪条路径就能写进脏数据」—— 网页端原来
    /// 自己校了期间/级长/凭证字，桌面端只校了「期间能解析」「级长能解析成数字」，
    /// 同一个字段两端规则不同，这类分叉最后都表现为「网页存得进、桌面存不进」或者
    /// 反过来，而使用者只会认为「保存按钮有时候不灵」。
    ///
    /// 这里只挡**一定是错的**（范围越界、空科目编码）。科目存不存在、是不是末级，
    /// 要查库才能判断，放在 findb 层（`findb::accounts::check_biz_accounts`）。
    /// 把「偏好类」设置恢复默认
    ///
    /// **不动**这些：企业名称 / 税号 / 启用期间 / 科目编码级长 / 凭证字 / 本位币 /
    /// 业务默认科目 / 审核出纳开关。
    ///
    /// 理由不是「改起来麻烦」，而是它们**与已经记过的账绑在一起**：编码级长决定了
    /// 科目树怎么分叉（改了老科目就对不上级）、默认科目决定了自动生成的凭证记到哪、
    /// 启用期间决定了期初从哪一期开始。一键把它们清成默认，等于让存量账套的解释规则
    /// 变掉——用户点的是「恢复默认」，不是「重开一套账」。
    pub fn reset_preferences(&mut self) {
        self.enable_production = false;
        self.budget_control = String::new();
        self.doc_prefixes.clear();
        self.ar_aging_start = "ship".to_string();
        self.prepay_gate = String::new();
        self.print = crate::print::PrintOptions::default();
    }

    /// 采纳另一份配置（用于「导出配置 → 换台机器导入」）
    ///
    /// 返回 `Err` 时**一个字段都不改**：先比 `code_scheme` 与 `start_period`，
    /// 它们与已有科目树、期初数据绑定，不能由配置文件覆盖。其余字段整套照搬。
    ///
    /// 为什么不静默跳过这两项：导出的文件里明明写着 4-2-2-2，导入后账套还是
    /// 4-2-2-2（本来就不一样），用户会以为导入没生效，然后开始怀疑别的设置。
    pub fn adopt_config(&mut self, other: &BookOptions) -> Result<(), Vec<String>> {
        let mut problems = Vec::new();
        if other.code_scheme != self.code_scheme {
            problems.push(format!(
                "配置文件里的科目编码级长 {:?} 与当前账套 {:?} 不同——编码级长决定科目树怎么分叉，不能被配置文件覆盖",
                other.code_scheme, self.code_scheme
            ));
        }
        if other.start_period.ymm() != self.start_period.ymm() {
            problems.push(format!(
                "配置文件里的启用期间 {} 与当前账套 {} 不同——启用期间决定期初从哪一期开始，不能被配置文件覆盖",
                other.start_period.label(),
                self.start_period.label()
            ));
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        let keep_scheme = self.code_scheme.clone();
        let keep_start = self.start_period;
        *self = other.clone();
        // 兜底：即使上面比过，也把这两项钉回原值（免得将来有人往 adopt 里加字段时忘了）
        self.code_scheme = keep_scheme;
        self.start_period = keep_start;
        Ok(())
    }

    pub fn validate(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.code_scheme.is_empty() {
            out.push("科目编码级长不能为空（如 4-2-2-2）".to_string());
        } else if self.code_scheme.len() > 8 {
            out.push(format!(
                "科目编码最多 8 级，当前 {} 级",
                self.code_scheme.len()
            ));
        } else if let Some(bad) = self.code_scheme.iter().find(|s| !(1..=12u8).contains(*s)) {
            out.push(format!("科目编码每级应为 1–12 位，当前有 {bad} 位"));
        }
        if self.voucher_words.iter().any(|w| w.trim().is_empty()) {
            out.push("凭证字号不能有空白项（多个用逗号分隔，如 记,收,付）".to_string());
        }
        if let Some(long) = self.voucher_words.iter().find(|w| w.chars().count() > 4) {
            out.push(format!("凭证字号「{long}」太长（最多 4 个字）"));
        }
        // 重复的凭证字会让凭证号变成「记-0001」两份，谁也说不清是同一张还是两张
        let mut seen: Vec<&str> = Vec::new();
        for w in &self.voucher_words {
            let t = w.trim();
            if seen.contains(&t) {
                out.push(format!("凭证字号「{t}」重复了 —— 凭证号会分不清"));
                break;
            }
            seen.push(t);
        }
        if self.base_currency.trim().is_empty() {
            out.push("本位币不能为空（一般为 CNY）".to_string());
        } else if !(self.base_currency.trim().len() == 3
            && self
                .base_currency
                .trim()
                .chars()
                .all(|c| c.is_ascii_alphabetic()))
        {
            out.push(format!(
                "本位币应填三位字母代码（如 CNY / USD），当前是「{}」",
                self.base_currency.trim()
            ));
        }
        if self.company.trim().is_empty() {
            // 企业名称会印在每张报表的抬头和套打单据上，空了就是「报表没抬头」
            out.push("企业名称不能为空 —— 报表抬头和单据套打都会用到".to_string());
        } else if self.company.chars().count() > 60 {
            out.push("企业名称过长（最多 60 个字）".to_string());
        }
        if self.tax_no.chars().count() > 30 {
            out.push("纳税识别号过长（最多 30 个字）".to_string());
        }
        if !matches!(self.budget_control.trim(), "" | "off" | "warn" | "strong") {
            // 认不出的值会被当成「关闭」，用户以为开了预算控制，其实一直没管
            out.push(format!(
                "预算控制只能是 关闭/warn/strong，当前是「{}」（认不出的值按关闭处理）",
                self.budget_control.trim()
            ));
        }
        if !matches!(self.ar_aging_start.trim(), "" | "ship" | "invoice") {
            // 认不出的值会被当成「发货日」，用户以为开了开票日口径，其实一直没生效
            out.push(format!(
                "应收账款账龄起点只能是 发货日/开票日，当前是「{}」（认不出的值按发货日处理）",
                self.ar_aging_start.trim()
            ));
        }
        if !matches!(self.prepay_gate.trim(), "" | "off" | "warn" | "strong") {
            // 认不出的值会被当成「关闭」，用户以为款到发货开着，其实一直没拦
            out.push(format!(
                "款到发货只能是 关闭/warn/strong，当前是「{}」（认不出的值按关闭处理）",
                self.prepay_gate.trim()
            ));
        }
        const PREFIX_KEYS: [&str; 5] = ["po", "so", "req", "quo", "prod"];
        for (k, v) in &self.doc_prefixes {
            if !PREFIX_KEYS.contains(&k.as_str()) {
                out.push(format!(
                    "单据前缀「{k}」不认识（只能是 po/so/req/quo/prod），填了不生效"
                ));
                continue;
            }
            let t = v.trim();
            if t.chars().count() > 8 {
                out.push(format!("单据前缀「{k}」太长（最多 8 个字符）"));
            }
            if !t.chars().all(|c| c.is_ascii_alphanumeric()) {
                out.push(format!(
                    "单据前缀「{k}」只能用字母或数字（当前「{t}」），带空格/符号会让单据号难对账"
                ));
            }
        }
        for (label, code) in [
            ("应收科目", &self.biz_accounts.ar),
            ("应付科目", &self.biz_accounts.ap),
            ("收入科目", &self.biz_accounts.income),
            ("销项税科目", &self.biz_accounts.tax_sales),
            ("暂估材料科目", &self.biz_accounts.material),
            ("默认资金账户", &self.biz_accounts.fund),
        ] {
            if code.trim().is_empty() {
                out.push(format!("业务凭证默认科目「{label}」不能为空"));
            } else if !code.trim().chars().all(|c| c.is_ascii_alphanumeric()) {
                out.push(format!(
                    "业务凭证默认科目「{label}」应填科目编码（如 112201），当前是「{code}」"
                ));
            }
        }
        out.extend(self.print.problems());
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo_chart() -> Chart {
        let mut c = Chart::new(CodeScheme::default());
        c.insert(Account::new("1001", "库存现金", AcctCategory::Asset));
        c.insert(Account::new("1002", "银行存款", AcctCategory::Asset));
        c.insert(Account::new("100201", "工行基本户", AcctCategory::Asset));
        c.insert(Account::new("100202", "建行一般户", AcctCategory::Asset));
        c.insert(Account::new("6001", "主营业务收入", AcctCategory::Income));
        c
    }

    #[test]
    fn validate_edit_accepts_existing_code_but_checks_shape() {
        let c = demo_chart();
        let mut a = Account::new("100201", "工行基本户", AcctCategory::Asset);
        // 已存在的编码：新增要报重复，修改不报
        assert!(!c.validate_new(&a).is_empty());
        assert!(c.validate_edit(&a).is_empty());

        a.name = "   ".into();
        assert!(!c.validate_edit(&a).is_empty());
        a.name = "工行基本户".into();

        a.code = "科目".into();
        assert!(
            !c.validate_edit(&a).is_empty(),
            "非数字编码必须被拒，否则后续前缀聚合会 panic"
        );

        a.code = "999901".into();
        assert!(!c.validate_edit(&a).is_empty(), "上级 9999 不存在，应报错");
    }

    #[test]
    fn tree_ops() {
        let c = demo_chart();
        assert_eq!(c.level("1001"), 1);
        assert_eq!(c.level("100201"), 2);
        assert!(c.is_leaf("1001"));
        assert!(!c.is_leaf("1002"));
        assert_eq!(c.children("1002").len(), 2);
        assert_eq!(c.descendants("1002").len(), 2);
        assert_eq!(c.parent_code("100201"), Some("1002".into()));
        assert_eq!(c.full_name("100201"), "银行存款 / 工行基本户");
        assert_eq!(
            c.self_and_descendant_codes("1002"),
            vec!["1002", "100201", "100202"]
        );
    }

    #[test]
    fn code_scheme() {
        let s = CodeScheme::default();
        assert!(s.is_valid_code("1001"));
        assert!(s.is_valid_code("100201"));
        assert!(!s.is_valid_code("10020"));
        assert!(!s.is_valid_code("10a1"));
        assert_eq!(s.child_len("1002"), 6);
    }

    #[test]
    fn category_from_code() {
        assert_eq!(AcctCategory::from_code("1001"), Some(AcctCategory::Asset));
        assert_eq!(
            AcctCategory::from_code("2202"),
            Some(AcctCategory::Liability)
        );
        assert_eq!(AcctCategory::from_code("4001"), Some(AcctCategory::Equity));
        assert_eq!(AcctCategory::from_code("5001"), Some(AcctCategory::Cost));
        assert_eq!(AcctCategory::from_code("6001"), Some(AcctCategory::Income));
        assert_eq!(AcctCategory::from_code("6601"), Some(AcctCategory::Expense));
        assert_eq!(AcctCategory::from_code("6602"), Some(AcctCategory::Expense));
    }

    /// 这几条都有一个共同点：**填错了不报错，只是悄悄不生效**。
    /// 「恢复默认」只清偏好，不动与已有账绑定的字段
    ///
    /// 一键把编码级长清回默认，等于让存量科目树对不上级；把启用期间清回默认，
    /// 期初就从另一期开始算了。用户点的是恢复默认，不是重开一套账。
    #[test]
    fn reset_preferences_keeps_what_is_bound_to_existing_data() {
        let mut o = BookOptions::default();
        o.company = "恒亮氧化".into();
        o.tax_no = "91440101".into();
        o.code_scheme = vec![4, 2, 2, 2, 2];
        o.start_period = crate::period::Period::new(2026, 7).unwrap();
        o.voucher_words = vec!["记".into(), "付".into()];
        o.biz_accounts.ar = "112201".into();
        o.enable_audit = true;
        // 这些是要被恢复的
        o.enable_production = true;
        o.budget_control = "warn".into();
        o.prepay_gate = "strong".into();
        o.ar_aging_start = "invoice".into();
        o.doc_prefixes.insert("po".into(), "CG".into());
        o.print.orientation = "landscape".into();
        o.print.font_pt = 13;
        o.print.offset_x_mm = 4;

        o.reset_preferences();

        assert_eq!(o.company, "恒亮氧化", "企业名称不在恢复范围内");
        assert_eq!(o.tax_no, "91440101");
        assert_eq!(o.code_scheme, vec![4, 2, 2, 2, 2], "编码级长与科目树绑定");
        assert_eq!(o.start_period.ymm(), 202607);
        assert_eq!(o.voucher_words.len(), 2);
        assert_eq!(o.biz_accounts.ar, "112201");
        assert!(o.enable_audit, "内控开关不在恢复范围内");

        assert!(!o.enable_production);
        assert_eq!(o.budget_control, "");
        assert_eq!(o.prepay_gate, "", "款到发货是偏好，恢复默认要关掉");
        assert_eq!(o.ar_aging_start, "ship");
        assert!(o.doc_prefixes.is_empty());
        assert_eq!(
            o.print,
            crate::print::PrintOptions::default(),
            "版式整套回默认"
        );
        assert!(o.validate().is_empty(), "恢复默认后必须仍然是一份合法配置");
    }

    /// 导入配置：其余字段照搬，编码级长/启用期间不同就整体拒绝（一个字段都不改）
    #[test]
    fn adopt_config_moves_preferences_but_refuses_structural_mismatch() {
        let mut cur = BookOptions::default();
        cur.company = "当前厂".into();
        cur.code_scheme = vec![4, 2, 2, 2];
        cur.start_period = crate::period::Period::new(2026, 1).unwrap();

        // 同结构：整套照搬
        let mut other = cur.clone();
        other.company = "另一台机器".into();
        other.budget_control = "strong".into();
        other.print.font_pt = 12;
        cur.adopt_config(&other).unwrap();
        assert_eq!(cur.company, "另一台机器");
        assert_eq!(cur.budget_control, "strong");
        assert_eq!(cur.print.font_pt, 12);

        // 结构不同：拒绝，且**一个字段都没变**
        let before = cur.clone();
        let mut bad = cur.clone();
        bad.code_scheme = vec![4, 2, 2, 2, 2];
        bad.company = "不该生效".into();
        let errs = cur.adopt_config(&bad).unwrap_err();
        assert_eq!(errs.len(), 1, "只报编码级长那一项：{errs:?}");
        assert!(errs[0].contains("编码级长"), "{errs:?}");
        assert_eq!(cur.company, before.company, "拒绝时不能部分生效");

        // 启用期间不同也拒绝
        let mut bad2 = cur.clone();
        bad2.start_period = crate::period::Period::new(2026, 7).unwrap();
        let errs2 = cur.adopt_config(&bad2).unwrap_err();
        assert!(errs2[0].contains("启用期间"), "{errs2:?}");
    }

    /// 预算控制写了 `warning`（应为 `warn`）→ 当成关闭，超预算一路放行；
    /// 单据前缀键写成 `purchase` → 永远用默认 CG；凭证字重复 → 两张凭证同号。
    #[test]
    fn options_validation_catches_silent_misconfigurations() {
        let mut o = BookOptions::default();
        assert!(
            o.validate().is_empty(),
            "默认值必须自洽：{:?}",
            o.validate()
        );

        o.budget_control = "warning".into();
        assert!(o.validate().iter().any(|x| x.contains("warning")));

        // 款到发货拼错同理：认不出就按关闭，用户以为开着其实一直没拦
        o.budget_control = String::new();
        o.prepay_gate = "on".into();
        assert!(
            o.validate().iter().any(|x| x.contains("款到发货")),
            "{:?}",
            o.validate()
        );
        o.prepay_gate = "strong".into();
        assert!(o.validate().is_empty(), "{:?}", o.validate());

        o.budget_control = "strong".into();
        o.doc_prefixes.insert("purchase".into(), "CG".into());
        let probs = o.validate();
        assert!(probs.iter().any(|x| x.contains("purchase")), "{probs:?}");

        o.doc_prefixes.clear();
        o.doc_prefixes.insert("po".into(), "C G".into());
        assert!(o.validate().iter().any(|x| x.contains("字母或数字")));

        o.doc_prefixes.clear();
        o.doc_prefixes.insert("po".into(), "CG2026XYZ".into());
        assert!(o.validate().iter().any(|x| x.contains("太长")));

        o.doc_prefixes.clear();
        o.voucher_words = vec!["记".into(), "记".into()];
        assert!(o.validate().iter().any(|x| x.contains("重复")));

        o.voucher_words = vec!["记".into()];
        o.base_currency = "人民币".into();
        assert!(o.validate().iter().any(|x| x.contains("三位字母")));

        o.base_currency = "CNY".into();
        o.company = "   ".into();
        assert!(o.validate().iter().any(|x| x.contains("企业名称")));

        o.company = "某厂".into();
        assert!(
            o.validate().is_empty(),
            "改回来就该通过：{:?}",
            o.validate()
        );
    }

    #[test]
    fn aux_mask() {
        let m = AuxMask::NONE.with(AuxKind::Customer).with(AuxKind::Dept);
        assert!(m.contains(AuxKind::Customer));
        assert!(!m.contains(AuxKind::Supplier));
        assert_eq!(m.list(), vec![AuxKind::Customer, AuxKind::Dept]);
        assert_eq!(AuxMask::from_list(&m.list()), m);
    }
}
