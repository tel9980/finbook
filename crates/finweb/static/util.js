// FinBook Web 纯工具函数（无 DOM 依赖，可在浏览器与 Node 中复用/测试）
//
// 浏览器：以普通 <script> 加载，函数声明提升为全局（window.esc / fmt / fmtMoney / ymm）。
// Node 测试：末尾 module.exports 导出，供 node:test 引用。

function esc(s) {
  if (s == null) return "";
  return String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
}

// 金额/数量格式化：字符串层加千分位，保留原小数位数，绝不 parseFloat（避免浮点误差）。
function fmt(s) {
  if (s == null) return "";
  let str = String(s).trim();
  if (str === "") return "";
  const neg = str.startsWith("-");
  if (neg) str = str.slice(1);
  const parts = str.split(".");
  parts[0] = parts[0].replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  return (neg ? "-" : "") + parts.join(".");
}

// 金额专用：强制两位小数 + 千分位
function fmtMoney(s) {
  if (s == null || s === "") return "";
  let str = String(s).trim();
  const neg = str.startsWith("-");
  if (neg) str = str.slice(1);
  let parts = str.split(".");
  const int = parts[0].replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  const dec = parts[1] != null ? parts[1] : "0";
  const tail = (dec + "00").slice(0, 2);
  return (neg ? "-" : "") + int + "." + tail;
}

// "2026-01" 或 "202601" -> 202601
function ymm(s) {
  const str = String(s).trim();
  if (/^\d{6}$/.test(str)) return parseInt(str, 10);
  const [y, m] = str.split("-");
  return parseInt(y, 10) * 100 + parseInt(m, 10);
}

// 某期间的末日（YYYY-MM-DD）。p 接受 "2026-01" 或 "202601"。
function periodLastDay(p) {
  const key = String(p == null ? "" : p).replace(/[^0-9]/g, "").slice(0, 6);
  if (key.length !== 6) return "";
  const y = Number(key.slice(0, 4)), m = Number(key.slice(4));
  if (!y || !m || m > 12) return "";
  return `${key.slice(0, 4)}-${key.slice(4)}-${String(new Date(y, m, 0).getDate()).padStart(2, "0")}`;
}

// 新建业务单据的默认日期：今天落在工作期间内就用今天，否则用该期间末日。
//
// 必须跟随工作期间，不能用裸 today()：用户翻到上月补单据时，日期框默认是今天，
// 而单据落账期间是 Period::from_date(date) 自己算出来的 —— 会静默记到**另一个
// 期间**，用户回到本月找不到自己刚录的单。凭证那条路有校验（「凭证日期 X 不在
// 所选期间 Y 内」），业务单据没有，所以这里必须给对。
// 与后端 handlers::today_in 同口径。
function todayIn(p) {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  const t = `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
  const last = periodLastDay(p);
  if (!last) return t;
  return t.slice(0, 7) === last.slice(0, 7) ? t : last;
}

// Node 测试导出（浏览器中 typeof module === "undefined"，此分支不执行）
if (typeof module !== "undefined" && module.exports) {
  module.exports = { esc, fmt, fmtMoney, ymm, periodLastDay, todayIn };
}
