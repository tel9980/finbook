/* FinBook Web 的 Service Worker。
 *
 * 它做的只有一件事：**让静态资源（JS/CSS/图标/字体）在装过之后能直接命中本地缓存**，
 * 于是刷新不再等 18 个请求的往返，断网也能开到登录页。
 *
 * 三条边界，写在这里免得以后有人"顺手扩展"：
 *  1. **绝不缓存 `/api/`**。账套数据是私有的、随时在变，缓存住一次就等于把
 *     "上一次登录看到的数字"带给下一个人 —— 这在多人共用的服务器上是事故。
 *     判断放在最前面，`return` 直接走网络，连缓存的 key 都不碰。
 *  2. 只处理同源 GET。跨源请求、非 GET（POST/PUT/DELETE）一律不管。
 *  3. 不接管导航请求（`mode === "navigate"`）。页面外壳必须回源取 —— 它带
 *     `{{V}}` 版本号替换，缓存一份就等于把升级前的版本号钉在客户端。
 *
 * 缓存策略按请求实际形态分三档：
 *  - 带 `?v=` 的静态资源 → cache-first（URL 里已有内容指纹，内容一变 URL 就变）
 *  - 不带 `?v=` 的静态资源 → stale-while-revalidate（先给旧的、后台换新的）
 *  - 其余 → 网络优先，失败兜底
 *
 * 版本号来自 `/?ver=`（构建时由服务端把 `sw.js?v=` 写成 `sw.js?ver=最新版本号`），
 * 本文件自身不参与 `{{V}}` 替换 —— 因为它不出现于 index.html 的 `<script>` 列表。
 */
"use strict";

const CACHE_PREFIX = "finbook-static-";
// 注册地址是 `/sw.js?v=<资产版本号>`，同一个路径下取的 search 就是它。
// 注意 `+` 的优先级高于 `||`：写成 `PREFIX + x || "dev"` 会永远得到
// `PREFIX + <空>` 而不是 "dev"，缓存名里就会出现一个空版本号。
const SW_VER = new URL(self.location.href).searchParams.get("ver");
const CACHE = CACHE_PREFIX + (SW_VER || "dev");

/** 预缓存清单：只放"装完就能离线打开登录页"必需的那几个。
 *  不列举全部 18 个脚本 —— 它们在首次访问时自然会被下面的 fetch 逻辑收进缓存，
 *  这里抢着列反而让 install 变慢、还可能因为某个文件 404 整个 install 失败。 */
const PRECACHE = ["/", "/style.css", "/util.js", "/icons.js", "/app.js"];

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches
      .open(CACHE)
      .then((cache) => cache.addAll(PRECACHE))
      // 预缓存失败（比如部署中某个文件暂时 404）不该让 SW 装不上：
      // 装上了至少静态资源还能走网络，没装上则整个离线能力都没有。
      .catch(() => undefined)
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(
          keys
            .filter((k) => k.startsWith(CACHE_PREFIX) && k !== CACHE)
            .map((k) => caches.delete(k)),
        ),
      )
      .then(() => self.clients.claim()),
  );
});

self.addEventListener("fetch", (event) => {
  const req = event.request;
  if (req.method !== "GET") return;

  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  // 边界 1：接口一律不碰。
  if (url.pathname.startsWith("/api/")) return;
  // 边界 3：导航请求回源（页面外壳带版本号占位，不能缓存）。
  if (req.mode === "navigate") return;

  const versioned = url.searchParams.has("v");
  if (versioned) {
    event.respondWith(cacheFirst(req));
  } else {
    event.respondWith(staleWhileRevalidate(req));
  }
});

async function cacheFirst(req) {
  const hit = await caches.match(req);
  if (hit) return hit;
  const resp = await fetch(req);
  putIfOk(req, resp.clone());
  return resp;
}

async function staleWhileRevalidate(req) {
  const cache = await caches.open(CACHE);
  const hit = await cache.match(req);
  const network = fetch(req)
    .then((resp) => {
      if (resp && resp.ok) cache.put(req, resp.clone());
      return resp;
    })
    .catch(() => hit);
  return hit || network;
}

function putIfOk(req, resp) {
  if (!resp || !resp.ok) return;
  caches.open(CACHE).then((cache) => cache.put(req, resp)).catch(() => undefined);
}