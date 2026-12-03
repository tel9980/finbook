// util.js 纯函数单元测试（node:test，无需框架）
const test = require("node:test");
const assert = require("node:assert");
const { esc, fmt, fmtMoney, ymm, periodLastDay, todayIn } = require("./util.js");

test("esc 转义 HTML 特殊字符", () => {
  assert.strictEqual(esc(null), "");
  assert.strictEqual(esc(undefined), "");
  assert.strictEqual(esc("<a>&\"'"), "&lt;a&gt;&amp;&quot;'");
  assert.strictEqual(esc("普通文本"), "普通文本");
  assert.strictEqual(esc(0), "0");
});

test("fmt 千分位（字符串层，不 parseFloat）", () => {
  assert.strictEqual(fmt("1000000"), "1,000,000");
  assert.strictEqual(fmt("1234.5"), "1,234.5");
  assert.strictEqual(fmt("100"), "100");
  assert.strictEqual(fmt("999"), "999");
  assert.strictEqual(fmt("1000"), "1,000");
  // 负数
  assert.strictEqual(fmt("-1234567.89"), "-1,234,567.89");
  // 空值
  assert.strictEqual(fmt(null), "");
  assert.strictEqual(fmt(""), "");
  // 保留原小数位数（不强制两位，避免数量被误格式化）
  assert.strictEqual(fmt("0.5"), "0.5");
  assert.strictEqual(fmt("1234567890"), "1,234,567,890");
});

test("fmtMoney 强制两位小数 + 千分位", () => {
  assert.strictEqual(fmtMoney("1000000"), "1,000,000.00");
  assert.strictEqual(fmtMoney("1234.5"), "1,234.50");
  assert.strictEqual(fmtMoney("1234.567"), "1,234.56"); // 截断到两位
  assert.strictEqual(fmtMoney("-999.9"), "-999.90");
  assert.strictEqual(fmtMoney(""), "");
  assert.strictEqual(fmtMoney(null), "");
});

test("ymm 期间字符串转整型", () => {
  assert.strictEqual(ymm("2026-01"), 202601);
  assert.strictEqual(ymm("2026-12"), 202612);
  assert.strictEqual(ymm("202601"), 202601); // 无连字符也可（split 无 - 时 m 为 undefined → NaN，此处仅保底）
});

test("periodLastDay 返回期间末日（跨年/闰年都对）", () => {
  assert.strictEqual(periodLastDay("2026-01"), "2026-01-31");
  assert.strictEqual(periodLastDay("2026-02"), "2026-02-28");
  assert.strictEqual(periodLastDay("2024-02"), "2024-02-29"); // 闰年
  assert.strictEqual(periodLastDay("2026-04"), "2026-04-30");
  assert.strictEqual(periodLastDay("2026-12"), "2026-12-31");
  // 6 位整数写法与「2026-01」同结果
  assert.strictEqual(periodLastDay("202601"), "2026-01-31");
  assert.strictEqual(periodLastDay(202601), "2026-01-31");
  // 脏输入给空串，绝不猜
  assert.strictEqual(periodLastDay(""), "");
  assert.strictEqual(periodLastDay(null), "");
  assert.strictEqual(periodLastDay("2026-13"), "");
  assert.strictEqual(periodLastDay("2026"), "");
});

test("todayIn 今天不在期间内就用期间末日", () => {
  const now = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  const today = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`;
  const same = today.slice(0, 7);
  // 当月：默认就是今天（本月记账不该默认到月末）
  assert.strictEqual(todayIn(same), today);
  // 别的月份：落到该月末日，而不是跑到今天
  assert.strictEqual(todayIn("2026-01"), "2026-01-31");
  assert.strictEqual(todayIn("202601"), "2026-01-31");
  // 期间无法解析时退回今天（宁可给个能用的日期，也不要空值）
  assert.strictEqual(todayIn(""), today);
});
