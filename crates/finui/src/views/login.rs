//! 登录与账套管理入口

use std::path::PathBuf;
use std::sync::Arc;

use egui::{Align, Layout, RichText, Ui};
use fincore::{AuxKind, BookOptions, Period};
use findb::Db;

use crate::state::AppState;
use crate::theme::palette;

pub struct LoginView {
    pub username: String,
    pub password: String,
    pub users: Vec<String>,

    /// 正在新建账套
    pub creating: bool,
    pub new_path: String,
    pub new_company: String,
    pub new_tax: String,
    pub new_start: String,
    pub new_scheme: String,
    /// 建账时预置常用档案（部门 / 银行账户）。默认开。
    pub new_preset: bool,
    /// 启用审核留痕。默认开，和 Web 建账口径一致。
    pub new_audit: bool,
    /// 出纳复核。默认开；关闭后可由用户在「系统设置」自行调整。
    pub new_cashier: bool,

    pub err: String,
    /// 已载入用户列表的账套（切换账套后要重新拉用户）
    pub loaded_book: Option<PathBuf>,
}

impl Default for LoginView {
    fn default() -> Self {
        Self {
            username: String::new(),
            password: String::new(),
            users: Vec::new(),
            creating: false,
            new_path: String::new(),
            new_company: String::new(),
            new_tax: String::new(),
            new_start: Period::default().code(),
            new_scheme: "4-2-2-2".to_string(),
            new_preset: true,
            new_audit: true,
            new_cashier: true,
            err: String::new(),
            loaded_book: None,
        }
    }
}

impl LoginView {
    pub fn show(&mut self, ui: &mut Ui, st: &mut AppState, recent: &mut Vec<PathBuf>) {
        ui.vertical_centered_justified(|ui| {
            ui.add_space(40.0);
            ui.label(RichText::new("FinBook 财务管理系统").size(30.0).strong());
            ui.label(
                RichText::new("账套 — 凭证 — 账簿 — 报表，一条链路跑通")
                    .weak()
                    .size(14.0),
            );
            ui.add_space(24.0);
        });

        ui.columns(3, |cols| {
            cols[1].set_max_width(520.0);
            cols[1].set_min_width(420.0);
            let ui = &mut cols[1];

            if self.creating {
                self.show_create(ui, st, recent);
            } else if st.db.is_none() {
                self.show_book_select(ui, st, recent);
            } else {
                self.show_login(ui, st);
            }
        });
    }

    // --------------------------------------------------------------
    // 选择账套
    // --------------------------------------------------------------
    fn show_book_select(&mut self, ui: &mut Ui, st: &mut AppState, recent: &mut Vec<PathBuf>) {
        egui::Frame::NONE
            .fill(ui.visuals().faint_bg_color)
            .stroke(egui::Stroke::new(1.0_f32, palette::GRID))
            .corner_radius(6.0)
            .inner_margin(16.0)
            .show(ui, |ui| {
                ui.label(RichText::new("请选择账套").strong().size(16.0));
                ui.add_space(8.0);

                if !self.err.is_empty() {
                    ui.colored_label(palette::CREDIT, &self.err);
                    ui.add_space(6.0);
                }

                if recent.is_empty() {
                    ui.label(RichText::new("暂无最近打开的账套，请新建或打开已有账套。").weak());
                } else {
                    let mut to_open: Option<PathBuf> = None;
                    let mut remove: Option<usize> = None;
                    for (i, p) in recent.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let exists = p.exists();
                            let label = format!("{}  {}", if exists { "📁" } else { "⚠" }, p.display());
                            if ui.button(&label).clicked() && exists {
                                to_open = Some(p.clone());
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("移除").clicked() {
                                    remove = Some(i);
                                }
                            });
                        });
                    }
                    if let Some(i) = remove {
                        recent.remove(i);
                    }
                    if let Some(p) = to_open {
                        self.open_book(st, &p, recent);
                    }
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(12.0);

                // ---- 三个主入口 ----
                //
                // 原来只有两个小按钮并排：「新建账套」「打开已有账套」。
                // 对新手来说这两个词都要先理解一遍才知道选哪个，而「打开已有账套」
                // 会弹出文件选择框 —— 他此刻还不知道该选哪个文件。
                //
                // 现在补一个不用理解任何术语的入口：「先看示例账套」。
                // 示例账套就在解压出来的同一个目录里，按文件名直接找、不弹窗，
                // 点完直接进主界面。认知顺序因此变成「先看 → 再做」。
                ui.label(RichText::new("第一次用？先看看示例账套").strong());
                ui.label(
                    RichText::new("里面是一家小商贸公司一个月的账，随手点几下就知道软件怎么用了。")
                        .weak(),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_sized([230.0, 40.0], egui::Button::new(RichText::new("👀  先看示例账套")))
                        .clicked()
                    {
                        match find_demo_book() {
                            Some(p) if p.exists() => self.open_book(st, &p, recent),
                            Some(p) => {
                                self.err = format!(
                                    "找不到示例账套（{}）。请确认解压时它和 finbook.exe 在同一个文件夹里。",
                                    p.display()
                                );
                            }
                            None => {
                                self.err =
                                    "找不到示例账套。请确认解压时它和 finbook.exe 在同一个文件夹里。"
                                        .to_string();
                            }
                        }
                    }
                    ui.label(RichText::new("（免登录，随便点）").weak());
                });

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    if ui.button("  建自己的账  ").clicked() {
                        self.creating = true;
                        self.err.clear();
                        if self.new_path.is_empty() {
                            if let Some(dir) = default_book_dir() {
                                self.new_path = dir
                                    .join(format!("{}.fbk", chrono::Local::now().format("%Y")))
                                    .to_string_lossy()
                                    .to_string();
                            }
                        }
                    }
                    if ui.button("  打开已有账套  ").clicked() {
                        if let Some(p) = rfd::FileDialog::new()
                            .add_filter("FinBook 账套", &["fbk"])
                            .pick_file()
                        {
                            self.open_book(st, &p, recent);
                        }
                    }
                });

                ui.add_space(10.0);
                ui.label(
                    RichText::new(
                        "一个账套就是一个 .fbk 文件，备份只需复制该文件。\n\
                         新账套内置管理员账号 admin，默认口令 admin123（首次登录须修改）。",
                    )
                    .weak(),
                );
            });
    }

    // --------------------------------------------------------------
    // 新建账套
    // --------------------------------------------------------------
    fn show_create(&mut self, ui: &mut Ui, st: &mut AppState, recent: &mut Vec<PathBuf>) {
        egui::Frame::NONE
            .fill(ui.visuals().faint_bg_color)
            .stroke(egui::Stroke::new(1.0_f32, palette::GRID))
            .corner_radius(6.0)
            .inner_margin(16.0)
            .show(ui, |ui| {
                ui.label(RichText::new("新建账套").strong().size(16.0));
                ui.add_space(8.0);

                if !self.err.is_empty() {
                    ui.colored_label(palette::CREDIT, &self.err);
                }

                ui.horizontal(|ui| {
                    ui.label("文件路径");
                    ui.add_sized(
                        [260.0, 22.0],
                        egui::TextEdit::singleline(&mut self.new_path)
                            .hint_text("D:\\财务\\2026.fbk"),
                    );
                    if ui.button("浏览…").clicked() {
                        if let Some(p) = rfd::FileDialog::new()
                            .add_filter("FinBook 账套", &["fbk"])
                            .set_file_name("2026.fbk")
                            .save_file()
                        {
                            self.new_path = p.to_string_lossy().to_string();
                        }
                    }
                });

                labeled(ui, "企业名称", |ui| {
                    ui.add_sized(
                        [260.0, 22.0],
                        egui::TextEdit::singleline(&mut self.new_company).hint_text("必填"),
                    );
                });
                labeled(ui, "纳税识别号", |ui| {
                    ui.add_sized([260.0, 22.0], egui::TextEdit::singleline(&mut self.new_tax));
                    ui.label(RichText::new("选填。打印报表时会用到").weak());
                });
                labeled(ui, "启用期间", |ui| {
                    ui.add_sized(
                        [120.0, 22.0],
                        egui::TextEdit::singleline(&mut self.new_start).hint_text("2026-01"),
                    );
                    ui.label(RichText::new("填你要开始记账的那个月，格式 2026-01").weak());
                    ui.label(RichText::new("这个月之前的账，进软件后在「期初建账」录余额").weak());
                });

                // ---- 预置常用档案（默认开）----
                //
                // 为什么必须默认开：`validate_entry` 要求启用了辅助核算的科目
                // **必须**填辅助核算。而默认科目表里 100201~100207 全部要银行账户、
                // 6601/6602/6603 全部要部门 —— 不预置的话，新用户录第一张凭证
                // 就会撞上「第 N 行科目 100201 核算银行账户，必须填写银行账户」，
                // 而档案页在哪他根本不知道，只能把凭证丢掉去翻菜单。
                //
                // 只预置部门（销售/管理/财务）和银行账户（基本户/一般户）——
                // 这两类名字有通用值。客户、供应商、存货的名字没有，预置假数据
                // 反而会跟着凭证流进报表，事后自己都想不起来要回来改。
                egui::Frame::NONE
                    .fill(ui.visuals().faint_bg_color)
                    .corner_radius(4.0)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut self.new_preset, "预置常用档案（推荐）")
                                .changed()
                            {
                                // nothing: 勾选即时生效，无外部状态
                            }
                            ui.label(
                                RichText::new(format!(
                                    "部门：{}｜银行账户：{}",
                                    preset_names(AuxKind::Dept),
                                    preset_names(AuxKind::Bank)
                                ))
                                .weak(),
                            );
                        });
                        ui.label(
                            RichText::new(
                                "银行账户不会带账号 —— 账号要你自己补。\n\
                                 客户、供应商、存货不预置：那几类名字没有通用值，\
                                 填假的会跟着凭证进报表。",
                            )
                            .weak()
                            .size(12.0),
                        );
                    });

                // ---- 进阶设置（默认收起）----
                //
                // 「科目级长」原来和「企业名称」平级摆着，但它不是新手该关心的东西：
                // 系统已经预置好 199 个标准科目，级长保持默认就够用，问「4-2-2-2 是什么」
                // 只会把人卡在建账这一步。折进默认收起的「进阶设置」——想改的人自己会点开，
                // 不想理解的人一眼都不用看。
                egui::CollapsingHeader::new(RichText::new("进阶设置（一般不用改）").weak())
                    .default_open(false)
                    .show(ui, |ui| {
                        labeled(ui, "科目级长", |ui| {
                            ui.add_sized(
                                [120.0, 22.0],
                                egui::TextEdit::singleline(&mut self.new_scheme)
                                    .hint_text("4-2-2-2"),
                            );
                            ui.label(
                                RichText::new(
                                    "会计科目的编码位数规则，默认 4-2-2-2：\n\
                                     一级科目 4 位（1001），下级每级加 2 位（100101、10010101）\n\
                                     保持默认即可，建账后不可更改。",
                                )
                                .weak(),
                            );
                        });
                        ui.add_space(6.0);
                        ui.checkbox(&mut self.new_audit, "启用审核留痕");
                        ui.label(
                            RichText::new("记录制单/审核/记账人；建账后可在「系统设置」调整。")
                                .weak()
                                .size(12.0),
                        );
                        ui.checkbox(&mut self.new_cashier, "启用出纳复核");
                        ui.label(
                            RichText::new("收付款凭证需要出纳确认；建账后可在「系统设置」调整。")
                                .weak()
                                .size(12.0),
                        );
                    });

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let ok = ui.button("  创建并打开  ").clicked();
                    if ok {
                        self.create_book(st, recent);
                    }
                    if ui.button("返回").clicked() {
                        self.creating = false;
                        self.err.clear();
                    }
                });
            });
    }

    // --------------------------------------------------------------
    // 登录
    // --------------------------------------------------------------
    fn show_login(&mut self, ui: &mut Ui, st: &mut AppState) {
        // 切换账套后重新拉用户列表；旧版「首登建号」遗留的空用户账套，补种默认管理员
        if self.loaded_book.as_ref() != st.book_path.as_ref() {
            let db = st.db.as_ref().unwrap();
            if findb::users::count(db).unwrap_or(1) == 0 {
                let mut u = fincore::User::new("admin", "系统管理员", fincore::Role::Admin);
                u.set_password("admin123");
                u.must_change_pwd = true;
                let _ = findb::users::insert(db, &u);
                let _ = db.log(
                    "系统",
                    "安全",
                    "初始化管理员",
                    "账套无任何账号，补种默认管理员 admin（首次登录强制改密）",
                );
            }
            self.users = findb::users::list(db)
                .unwrap_or_default()
                .into_iter()
                .filter(|u| !u.disabled)
                .map(|u| u.username)
                .collect();
            self.loaded_book = st.book_path.clone();
            if self.username.is_empty() {
                self.username = self.users.first().cloned().unwrap_or_default();
            }
        }

        let company = st
            .db
            .as_ref()
            .map(|d| d.options().company)
            .unwrap_or_default();
        let path = st
            .book_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        egui::Frame::NONE
            .fill(ui.visuals().faint_bg_color)
            .stroke(egui::Stroke::new(1.0_f32, palette::GRID))
            .corner_radius(6.0)
            .inner_margin(16.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new(if company.is_empty() {
                        "用户登录".to_string()
                    } else {
                        company
                    })
                    .strong()
                    .size(18.0),
                );
                ui.label(RichText::new(path).weak().size(12.0));
                ui.add_space(14.0);

                if !self.err.is_empty() {
                    ui.colored_label(palette::CREDIT, &self.err);
                    ui.add_space(6.0);
                }

                labeled(ui, "用户名", |ui| {
                    if self.users.is_empty() {
                        ui.add_sized(
                            [200.0, 22.0],
                            egui::TextEdit::singleline(&mut self.username),
                        );
                    } else {
                        egui::ComboBox::from_id_salt("login_user")
                            .selected_text(&self.username)
                            .width(200.0)
                            .show_ui(ui, |ui| {
                                for u in &self.users {
                                    ui.selectable_value(&mut self.username, u.clone(), u);
                                }
                            });
                    }
                });

                labeled(ui, "密码", |ui| {
                    let r = ui.add_sized(
                        [200.0, 22.0],
                        egui::TextEdit::singleline(&mut self.password).password(true),
                    );
                    r.request_focus();
                });

                ui.add_space(14.0);
                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("  登  录  ").clicked() || enter {
                    self.do_login(st);
                }
                ui.add_space(8.0);
                if ui.small_button("切换账套").clicked() {
                    st.detach();
                    self.password.clear();
                    self.err.clear();
                    self.loaded_book = None;
                }
            });
    }

    // --------------------------------------------------------------
    // 动作
    // --------------------------------------------------------------
    // 桌面 UI 是单线程的：Db（内含 rusqlite 连接，不是 Send/Sync）只用 Arc
    // 在 UI 线程内共享，从不跨线程传递 —— 包 Mutex 除了加噪音没有收益。
    #[allow(clippy::arc_with_non_send_sync)]
    fn open_book(&mut self, st: &mut AppState, path: &PathBuf, recent: &mut Vec<PathBuf>) {
        match Db::open(path) {
            Ok(db) => {
                // 发布包里的示例账套：免登录直接进主界面。
                //
                // 为什么只对它特殊：新手点「先看示例账套」时还不知道 admin/admin123
                // 是什么，让他先登录等于在第一步就卡住。但**必须给只读身份**
                // （Role::Viewer）—— 否则他随手一改就把发布包里的示例数据弄乱了，
                // 别人下载到的包也跟着变。
                //
                // 判定用文件名而不是账套内标记：示例账套是发布时 cp 进去的固定文件名，
                // 往 schema 里加标记要多一次迁移，而文件名无需迁移、对用户透明。
                // 代价是用户若把自己的账套改名成「示例账套.fbk」，会拿到免登录只读 ——
                // 这只影响他自己这台机器（顶栏「退出登录」仍可回到选择页），不构成越权。
                if path
                    .file_name()
                    .map(|n| n == DEMO_BOOK_FILE)
                    .unwrap_or(false)
                {
                    st.user = Some(fincore::User::new(
                        "demo",
                        "示例账套（只读，随便点）",
                        fincore::Role::Viewer,
                    ));
                }
                match st.attach(Arc::new(db), Some(path.clone())) {
                    Ok(()) => {
                        self.err.clear();
                        self.password.clear();
                        push_recent(recent, path.clone());
                    }
                    Err(e) => self.err = e,
                }
            }
            Err(e) => self.err = e.to_string(),
        }
    }

    // 同 open_book：单线程 UI 内 Arc 共享 Db，不跨线程。
    #[allow(clippy::arc_with_non_send_sync)]
    fn create_book(&mut self, st: &mut AppState, recent: &mut Vec<PathBuf>) {
        self.err.clear();
        if self.new_path.trim().is_empty() {
            self.err = "请选择账套文件保存位置".to_string();
            return;
        }
        if self.new_company.trim().is_empty() {
            self.err = "请填写企业名称".to_string();
            return;
        }
        let start = match Period::parse(&self.new_start) {
            Ok(p) => p,
            Err(e) => {
                self.err = format!("启用期间格式不正确：{e}");
                return;
            }
        };
        let scheme: Vec<u8> = match self
            .new_scheme
            .split(['-', ' ', ',', '.'])
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().parse::<u8>())
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(v) if !v.is_empty() && v.iter().all(|x| *x > 0) => v,
            _ => {
                self.err = "科目级长格式不正确，应形如 4-2-2-2".to_string();
                return;
            }
        };

        let path = PathBuf::from(self.new_path.trim());
        let opts = BookOptions {
            code_scheme: scheme,
            start_period: start,
            base_currency: "CNY".to_string(),
            company: self.new_company.trim().to_string(),
            tax_no: self.new_tax.trim().to_string(),
            enable_qty: false,
            enable_foreign: false,
            enable_production: false,
            enable_audit: self.new_audit,
            require_cashier: self.new_cashier,
            biz_accounts: Default::default(),
            budget_control: String::new(),
            doc_prefixes: Default::default(),
            ar_aging_start: "ship".to_string(),
            prepay_gate: String::new(),
            require_audit: false, // 审核环节已移除（未记账 → 记账两态）
            print: Default::default(),
            // 建账向导里不给「透支强控」开关：默认只提醒，够用且不会把人拦在门外
            strict_cash: String::new(),
            negative_stock: String::new(),
            voucher_words: fincore::chart::default_voucher_words(),
        };
        // 内置默认管理员 admin（口令 admin123，首次登录强制改密），与 Web 端口径一致
        match Db::create(&path, &opts) {
            Ok(db) => {
                // 预置常用档案（默认开）。必须在 attach **之前**做 ——
                // attach 之后 db 的所有权进了 st，这里就拿不到了。
                let preset_n = if self.new_preset {
                    match findb::auxs::insert_all_presets(&db) {
                        Ok((n, _)) => n,
                        // 预置失败不该挡住建账：账号是建出来了的，
                        // 用户还能在辅助档案页手动点「预置常用档案」
                        Err(_) => 0,
                    }
                } else {
                    0
                };
                if let Err(e) = st.attach(Arc::new(db), Some(path.clone())) {
                    self.err = e;
                    return;
                }
                push_recent(recent, path);
                self.creating = false;
                self.password.clear();
                if preset_n > 0 {
                    st.toasts.push(
                        format!(
                            "已预置 {preset_n} 条常用档案（部门、银行账户），\
                             可在「基础资料」里改名或删除。"
                        ),
                        false,
                        // 建账这一刻还没有时钟（还没进主循环），用 0 基点；
                        // 下一帧 retain(now) 时 now 会远大于 0，不会被立刻清掉
                        0.0,
                    );
                }
            }
            Err(e) => self.err = e.to_string(),
        }
    }

    fn do_login(&mut self, st: &mut AppState) {
        let Some(db) = st.db.clone() else {
            self.err = "尚未选择账套".to_string();
            return;
        };
        // 完整登录流程：失败计数 → 锁定 → 设备绑定 → 口令策略 → 强制改密
        let policy = findb::security::password_policy(&db);
        let device = crate::platform::device_identity();
        match findb::security::login(
            &db,
            self.username.trim(),
            &self.password,
            &policy,
            Some(&device),
        ) {
            Ok(findb::security::LoginResult::Ok(u))
            | Ok(findb::security::LoginResult::MustChangePassword(u)) => {
                let name = u.username.clone();
                st.must_change_pwd = u.must_change_pwd
                    || policy.is_expired(&u.pwd_changed_at, chrono::Local::now().date_naive());
                st.session = findb::security::Session::new(policy.idle_minutes);
                st.session.start();
                st.user = Some(u);
                self.err.clear();
                self.password.clear();
                let _ = findb::users::touch_login(&db, &name);
                let _ = db.log(
                    &name,
                    "系统",
                    "登录",
                    &format!("登录成功（设备：{}）", device.name),
                );
            }
            Ok(findb::security::LoginResult::BadPassword { remaining }) => {
                self.err = format!("用户名或密码错误，还剩 {remaining} 次机会");
            }
            Ok(findb::security::LoginResult::Locked { minutes }) => {
                self.err = format!("连续失败次数过多，账户已锁定，请 {minutes} 分钟后再试");
            }
            Ok(findb::security::LoginResult::Disabled) => {
                self.err = "该用户已被停用，请联系管理员".to_string();
            }
            Ok(findb::security::LoginResult::NoSuchUser) => {
                self.err = "用户名或密码错误".to_string();
            }
            Ok(findb::security::LoginResult::DeviceBound { device_name }) => {
                self.err = format!(
                    "该账号已绑定设备「{device_name}」，一台账号只能在一台设备上使用；\
                     如需更换设备，请联系管理员重置设备绑定"
                );
            }
            Err(e) => self.err = e.to_string(),
        }
    }
}

fn labeled<R>(ui: &mut Ui, label: &str, content: impl FnOnce(&mut Ui) -> R) -> R {
    ui.horizontal(|ui| {
        ui.set_min_width(90.0);
        ui.label(format!("{label}："));
        content(ui)
    })
    .inner
}

fn push_recent(recent: &mut Vec<PathBuf>, p: PathBuf) {
    recent.retain(|x| x != &p);
    recent.insert(0, p);
    recent.truncate(10);
}

fn default_book_dir() -> Option<PathBuf> {
    directories::UserDirs::new().and_then(|d| d.document_dir().map(|p| p.to_path_buf()))
}

/// 找发布包里随附的示例账套。
///
/// 位置约定：和 `finbook.exe` 同一个目录（发布时就是 `cp` 进同一个文件夹），
/// 也兼容 macOS 的 `.app/Contents/MacOS` 布局。用**当前可执行文件所在目录**找，
/// 而不是当前工作目录 —— 用户双击 exe 启动时 cwd 是不确定的。
fn find_demo_book() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent()?.to_path_buf();
    // .app/Contents/MacOS/finbook → 上溯两级到 .app
    if dir.ends_with("MacOS") {
        dir = dir.parent()?.parent()?.to_path_buf();
    }
    Some(dir.join(DEMO_BOOK_FILE))
}

/// 示例账套文件名（与 release.yml 打包时 cp 的名字保持一致，改一处要同步）
pub const DEMO_BOOK_FILE: &str = "示例账套.fbk";

/// 把某个类别的预置档案列成一句话（「D01 销售部、D02 管理部…」），给建账页用
fn preset_names(kind: AuxKind) -> String {
    let names: Vec<String> = fincore::auxiliary::preset_aux(kind)
        .iter()
        .map(|p| p.name.to_string())
        .collect();
    if names.is_empty() {
        "无".to_string()
    } else {
        names.join("、")
    }
}

#[cfg(test)]
mod preset_ui_tests {
    use super::*;

    /// 建账页要如实列出预置了哪几条 —— 用户在这里决定要不要勾
    #[test]
    fn 建账页列出预置条目() {
        assert_eq!(preset_names(AuxKind::Dept), "销售部、管理部、财务部");
        assert_eq!(preset_names(AuxKind::Bank), "基本户、一般户");
    }

    /// 没预置清单的类别显示「无」，而不是空白（空白看着像 bug）
    #[test]
    fn 无预置的类别显示无() {
        for k in [AuxKind::Customer, AuxKind::Supplier, AuxKind::Item] {
            assert_eq!(preset_names(k), "无");
        }
    }

    /// 新账套默认勾预置：录第一张凭证才不会撞「必须填写银行账户」
    #[test]
    fn 默认勾选预置() {
        assert!(
            LoginView::default().new_preset,
            "默认必须勾上 —— 默认科目表里 100201~100207 全部核算银行账户"
        );
    }

    /// 建账向导不能把审核/出纳写死为关：文档默认是开，关掉是用户的显式选择。
    #[test]
    fn 默认启用审核与出纳复核() {
        let v = LoginView::default();
        assert!(v.new_audit);
        assert!(v.new_cashier);
    }
}
