const { test, expect } = require("@playwright/test");
const { newBook } = require("../helpers");

// 全视图渲染巡检：把侧栏铺出来的每个页面都进一遍，断言
//   ① `#main` 里不是空的；② 没有卡在「加载中…」；③ 没有 JS 报错 / HTTP ≥400。
//
// 为什么值得单独一条用例：v1.8.147 的「返工成本分析永远转圈」就是靠人工这样
// 一个页面一个点点出来的 —— 接口 200、页面不报错、静态检查全绿，只是那一格
// 停在一个转不完的圈上。这种毛病没有任何单元测试守得住，只能真的把页面都
// 打开看一眼。
//
// 只进页面、不点按钮：点按钮会把账本改脏，后面的用例读到脏数据更难查。
// 交互层由各自的 spec 覆盖（这边只管「打不打得开」）。
//
// 等待时间取 2.5s：本机 CI 是本地服务、单 worker，实测最慢的页面（明细账
// 首屏取 199 科目）也在 1.2s 内出结果。给到 2.5s 是留余量，同时 80 个页面
// ×2.5s 也就 3 分半，可接受。
const WAIT_MS = 2500;

test("全部视图都能打开，不报错、不卡加载中", async ({ page }) => {
  test.setTimeout(6 * 60_000);
  await newBook(page, `E2E巡检${Date.now()}`);

  const views = await page.evaluate(() =>
    Array.from(document.querySelectorAll(".nav-item[data-view]")).map((e) => e.dataset.view)
  );
  // 精简模式已关（newBook 默认 simpleNav:false），侧栏应是全量。
  // 数量断言防的是「侧栏悄悄只剩 16 项」——那时下面 80 个页面只会点到 16 个，
  // 而用例照样绿。
  expect(views.length).toBeGreaterThanOrEqual(70);

  const errs = [];
  let cur = "";
  page.on("console", (m) => {
    if (m.type() === "error") errs.push(`${cur} console: ${m.text().slice(0, 200)}`);
  });
  page.on("pageerror", (e) => errs.push(`${cur} pageerror: ${String(e).slice(0, 200)}`));
  page.on("response", (r) => {
    const u = r.url();
    if (u.includes("/api/") && r.status() >= 400) {
      errs.push(`${cur} http: ${r.status()} ${r.request().method()} ${new URL(u).pathname}`);
    }
  });

  const bad = [];
  for (const v of views) {
    cur = v;
    const before = errs.length;
    await page.evaluate((id) => {
      location.hash = `#/${id}`;
    }, v);
    await page.waitForTimeout(WAIT_MS);
    const text = await page.evaluate(
      () => (document.getElementById("main") || document.body).innerText || ""
    );
    if (text.replace(/\s+/g, "").length < 4) bad.push(`${v}: 页面是空的`);
    // 「加载中…」只要还在，就是有请求没回来或某个分支提前 return 了
    if (/加载中/.test(text)) bad.push(`${v}: 卡在「加载中…」`);
    for (const e of errs.slice(before)) bad.push(e);
  }

  expect(bad, `以下视图有问题：\n${bad.join("\n")}`).toEqual([]);
});
