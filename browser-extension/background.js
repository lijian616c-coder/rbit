const DEFAULT_SETTINGS = {
  port: 16800,
  autoIntercept: true,
  interceptAll: false,
  minSizeMB: 0,
  httpThreads: 8,
  interceptExts:
    "zip,rar,7z,tar,gz,bz2,xz,zst,iso,img,exe,msi,dmg,pkg,deb,rpm,apk,mp4,mkv,avi,mov,webm,flv,wmv,mp3,flac,wav,aac,m4a,pdf,epub,torrent"
};

const MEDIA_EXTS = new Set([
  "mp4", "webm", "mkv", "flv", "mov", "avi", "m4v", "ts", "m3u8", "mpd",
  "mp3", "m4a", "flac", "wav", "ogg", "aac"
]);

// 按 tabId 缓存嗅探到的网页媒体资源（重启 SW 自动清空）
const tabMediaMap = new Map();

async function getSettings() {
  const data = await chrome.storage.local.get(DEFAULT_SETTINGS);
  return { ...DEFAULT_SETTINGS, ...data };
}

function parseExtSet(str) {
  return new Set(
    String(str || "")
      .toLowerCase()
      .split(/[\s,;|]+/)
      .map((s) => s.replace(/^\./, "").trim())
      .filter(Boolean)
  );
}

function extractExtFromUrlOrName(url, filename) {
  const tryStr = (val) => {
    if (!val) return "";
    const clean = val.split("?")[0].split("#")[0];
    const base = clean.split("/").pop() || "";
    const dot = base.lastIndexOf(".");
    if (dot > 0 && dot < base.length - 1) {
      const ext = base.slice(dot + 1).toLowerCase();
      if (/^[a-z0-9]{1,8}$/.test(ext)) return ext;
    }
    return "";
  };
  if (url && url.toLowerCase().startsWith("magnet:")) return "magnet";
  return tryStr(filename) || tryStr(url);
}

async function pingRbit(port, timeoutMs = 900) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), timeoutMs);
  try {
    const resp = await fetch(`http://127.0.0.1:${port}/api/ping`, {
      method: "GET",
      signal: ctrl.signal
    });
    if (!resp.ok) return null;
    return await resp.json();
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

async function getCookieHeader(url) {
  try {
    if (!url || !/^https?:\/\//i.test(url)) return "";
    const list = await chrome.cookies.getAll({ url });
    if (!list || !list.length) return "";
    return list.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return "";
  }
}

async function exportNetscapeCookies(pageUrl) {
  try {
    if (!pageUrl || !/^https?:\/\//i.test(pageUrl)) return "";
    const u = new URL(pageUrl);
    const parts = u.hostname.split(".");
    const rootDomain = parts.length >= 2 ? parts.slice(-2).join(".") : u.hostname;

    const lists = await Promise.all([
      chrome.cookies.getAll({ url: pageUrl }).catch(() => []),
      chrome.cookies.getAll({ domain: rootDomain }).catch(() => [])
    ]);

    const dedup = new Map();
    for (const arr of lists) {
      for (const c of arr || []) {
        dedup.set(`${c.domain}|${c.path}|${c.name}`, c);
      }
    }
    if (dedup.size === 0) return "";

    const lines = ["# Netscape HTTP Cookie File"];
    for (const c of dedup.values()) {
      const domain = c.domain.startsWith(".") ? c.domain : (c.hostOnly ? c.domain : `.${c.domain}`);
      const includeSub = domain.startsWith(".") ? "TRUE" : "FALSE";
      const path = c.path || "/";
      const secure = c.secure ? "TRUE" : "FALSE";
      const expiry = c.expirationDate ? Math.floor(c.expirationDate) : 0;
      lines.push(`${domain}\t${includeSub}\t${path}\t${secure}\t${expiry}\t${c.name}\t${c.value}`);
    }
    return lines.join("\n") + "\n";
  } catch {
    return "";
  }
}

async function sendSingleToRbit(payload) {
  const settings = await getSettings();
  const alive = await pingRbit(settings.port);
  if (!alive || !alive.ok) {
    return { ok: false, message: "未连接到本地 rbit，请先启动 rbit 下载器" };
  }
  const cookie = payload.cookie ?? (await getCookieHeader(payload.url));
  const cookiesTxt =
    payload.cookies_txt ??
    (payload.mode === "video" ? await exportNetscapeCookies(payload.url) : null);
  const body = {
    url: payload.url,
    mode: payload.mode || "auto",
    filename: payload.filename || null,
    referer: payload.referer || null,
    user_agent: navigator.userAgent,
    cookie: cookie || null,
    cookies_txt: cookiesTxt || null,
    video_quality: payload.video_quality || null,
    output_folder: payload.output_folder || null,
    paused: Boolean(payload.paused),
    http_threads: payload.http_threads || settings.httpThreads || 8,
    resolve_html_image:
      typeof payload.resolve_html_image === "boolean"
        ? payload.resolve_html_image
        : true
  };
  const resp = await fetch(`http://127.0.0.1:${settings.port}/api/add`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body)
  });
  return await resp.json();
}

async function sendBatchToRbit(items, options = {}) {
  const settings = await getSettings();
  const alive = await pingRbit(settings.port);
  if (!alive || !alive.ok) {
    return { ok: false, message: "未连接到本地 rbit，请先启动 rbit 下载器" };
  }

  // 按域名复用 Cookie，避免批量几十个链接重复查几十次
  const cookieCache = new Map();
  const enriched = [];
  for (const item of items) {
    let ck = "";
    try {
      if (/^https?:\/\//i.test(item.url)) {
        const origin = new URL(item.url).origin;
        if (!cookieCache.has(origin)) {
          cookieCache.set(origin, await getCookieHeader(item.url));
        }
        ck = cookieCache.get(origin) || "";
      }
    } catch {
      ck = "";
    }
    enriched.push({
      url: item.url,
      mode: item.mode || "auto",
      filename: item.filename || null,
      referer: item.referer || options.referer || null,
      user_agent: navigator.userAgent,
      cookie: ck || null,
      output_folder: options.output_folder || null,
      paused: Boolean(options.paused),
      http_threads: options.http_threads || settings.httpThreads || 8
    });
  }

  const resp = await fetch(`http://127.0.0.1:${settings.port}/api/add_batch`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      items: enriched,
      output_folder: options.output_folder || null,
      paused: Boolean(options.paused),
      http_threads: options.http_threads || settings.httpThreads || 8,
      resolve_html_image:
        typeof options.resolve_html_image === "boolean"
          ? options.resolve_html_image
          : true
    })
  });
  return await resp.json();
}

async function saveTextToRbit(payload) {
  const settings = await getSettings();
  const alive = await pingRbit(settings.port);
  if (!alive || !alive.ok) {
    return { ok: false, message: "未连接到本地 rbit，请先启动 rbit 下载器" };
  }
  const resp = await fetch(`http://127.0.0.1:${settings.port}/api/save_text`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      filename: payload.filename || "网页正文",
      format: payload.format || "txt",
      content: payload.content || "",
      output_folder: payload.output_folder || null
    })
  });
  return await resp.json();
}

// 1. 注册右键菜单
function setupContextMenus() {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: "rbit-baidu-share",
      title: "用清流转存并下载此百度网盘分享",
      contexts: ["link"],
      targetUrlPatterns: [
        "*://pan.baidu.com/s/*",
        "*://pan.baidu.com/share/init*"
      ]
    });
    chrome.contextMenus.create({
      id: "rbit-download-video-page",
      title: "用 rbit 下载当前页面视频（B站 / 抖音 / YouTube，自动带登录态）",
      contexts: ["page", "video", "link"]
    });
    chrome.contextMenus.create({
      id: "rbit-download-link",
      title: "用 rbit 下载此链接（自动解析二级页原图）",
      contexts: ["link"]
    });
    chrome.contextMenus.create({
      id: "rbit-download-media",
      title: "用 rbit 直接下载当前图片 / 媒体",
      contexts: ["image", "video", "audio"]
    });
    chrome.contextMenus.create({
      id: "rbit-download-all",
      title: "用 rbit 批量下载本页所有资源 (自选扩展名)...",
      contexts: ["page", "selection", "link", "image", "video", "audio"]
    });
    chrome.contextMenus.create({
      id: "rbit-extract-sep",
      type: "separator",
      contexts: ["page", "selection", "link"]
    });
    chrome.contextMenus.create({
      id: "rbit-extract-page-text",
      title: "用 rbit 提取本页正文（保存 TXT / Markdown / 复制）...",
      contexts: ["page", "selection"]
    });
    chrome.contextMenus.create({
      id: "rbit-extract-chapters",
      title: "用 rbit 批量抓取目录章节并合并成一本...",
      contexts: ["page", "link"]
    });
  });
}

chrome.runtime.onInstalled.addListener(() => {
  setupContextMenus();
  syncBaiduSession(true);
});

chrome.runtime.onStartup.addListener(() => {
  setupContextMenus();
  syncBaiduSession(true);
});

// 百度网盘登录态自动同步（仅发往本地 127.0.0.1 的 rbit，且带节流与防抖）
let lastBaiduSyncAt = 0;
let baiduSyncTimer = null;

async function collectBaiduPanCookieHeader() {
  try {
    const [panList, rootList] = await Promise.all([
      chrome.cookies.getAll({ url: "https://pan.baidu.com/" }).catch(() => []),
      chrome.cookies.getAll({ domain: "baidu.com" }).catch(() => [])
    ]);
    const map = new Map();
    for (const c of rootList || []) {
      if (c && c.name && c.value && c.name !== "BDCLND") {
        map.set(c.name, c.value);
      }
    }
    // pan.baidu.com 域名下的 STOKEN 等优先覆盖
    for (const c of panList || []) {
      if (c && c.name && c.value && c.name !== "BDCLND") {
        map.set(c.name, c.value);
      }
    }
    if (!map.has("BDUSS")) return "";
    return Array.from(map.entries())
      .map(([k, v]) => `${k}=${v}`)
      .join("; ");
  } catch {
    return "";
  }
}

async function syncBaiduSession(force = false) {
  const now = Date.now();
  if (!force && now - lastBaiduSyncAt < 10 * 60 * 1000) {
    return { ok: true, skipped: true };
  }
  const cookieHeader = await collectBaiduPanCookieHeader();
  if (!cookieHeader) {
    return { ok: false, message: "浏览器中尚未登录 pan.baidu.com" };
  }
  const settings = await getSettings();
  const alive = await pingRbit(settings.port, 900);
  if (!alive || !alive.ok) {
    return { ok: false, message: "未连接到本地 rbit，请先启动清流下载" };
  }
  try {
    const resp = await fetch(`http://127.0.0.1:${settings.port}/api/baidu/session`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ cookie_header: cookieHeader })
    });
    if (!resp.ok) {
      return { ok: false, message: `同步登录态失败 (HTTP ${resp.status})` };
    }
    lastBaiduSyncAt = now;
    return await resp.json();
  } catch (e) {
    return { ok: false, message: String(e) };
  }
}

function scheduleBaiduSync() {
  if (baiduSyncTimer) clearTimeout(baiduSyncTimer);
  baiduSyncTimer = setTimeout(() => {
    baiduSyncTimer = null;
    syncBaiduSession(true);
  }, 1500);
}

chrome.cookies.onChanged.addListener(({ cookie }) => {
  if (!cookie || !cookie.domain) return;
  if (/baidu\.com$/i.test(cookie.domain) && (cookie.name === "BDUSS" || cookie.name === "STOKEN")) {
    scheduleBaiduSync();
  }
});

async function sendBaiduShareToRbit(shareUrl, pwd) {
  const settings = await getSettings();
  const alive = await pingRbit(settings.port, 900);
  if (!alive || !alive.ok) {
    return { ok: false, message: "未连接到本地清流下载，请先启动 rbit" };
  }
  // 发送分享前先确保登录态最新
  await syncBaiduSession(true);

  let bdclnd = "";
  try {
    const c = await chrome.cookies.get({ url: "https://pan.baidu.com/", name: "BDCLND" });
    if (c && c.value) bdclnd = c.value;
  } catch {}

  const resp = await fetch(`http://127.0.0.1:${settings.port}/api/baidu/share`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      url: shareUrl,
      pwd: pwd || null,
      bdclnd: bdclnd || null,
      open: true
    })
  });
  return await resp.json();
}

// 扫描当前网页内全部链接、图片、音视频及磁力链
async function scanPageAndOpenBatch(tab) {
  if (!tab || !tab.id || !tab.url || /^(chrome|edge|about|chrome-extension):/i.test(tab.url)) {
    return;
  }

  let domItems = [];
  try {
    const results = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: () => {
        const items = [];
        const seen = new Set();
        const pushItem = (rawUrl, kind, textHint) => {
          if (!rawUrl) return;
          const trimmed = String(rawUrl).trim();
          if (!trimmed || /^(javascript:|mailto:|tel:|data:|blob:|#)/i.test(trimmed)) return;
          let abs = trimmed;
          if (!trimmed.toLowerCase().startsWith("magnet:")) {
            try {
              abs = new URL(trimmed, document.baseURI).href;
            } catch {
              return;
            }
            if (!/^https?:\/\//i.test(abs)) return;
          }
          if (seen.has(abs)) return;
          seen.add(abs);
          items.push({
            url: abs,
            kind,
            text: (textHint || "").trim().slice(0, 120)
          });
        };

        // <a> 链接（自动识别包裹缩略图/画廊背景图的二级原图链接）
        document.querySelectorAll("a[href]").forEach((a) => {
          const href = a.getAttribute("href");
          const imgInside = a.querySelector("img");
          const bgInside = a.querySelector("[style*='background']");
          const looksLikeGallery =
            Boolean(imgInside) ||
            Boolean(bgInside) ||
            /\/(s\/[0-9a-f]+\/\d+-\d+|photo\/\d+|view\/\d+|posts\/\d+|artworks\/\d+)/i.test(
              href || ""
            );
          const kind = looksLikeGallery ? "图集链接" : "链接";
          const hint =
            a.getAttribute("download") ||
            (imgInside && (imgInside.alt || imgInside.title)) ||
            a.title ||
            a.textContent;
          pushItem(href, kind, hint);
        });

        // <img> 图片（含常见懒加载属性）
        document.querySelectorAll("img").forEach((img) => {
          pushItem(
            img.currentSrc || img.getAttribute("src") || img.getAttribute("data-src") || img.getAttribute("data-original"),
            "图片",
            img.alt || img.title
          );
        });

        // <video> / <audio> / <source>
        document.querySelectorAll("video, audio").forEach((m) => {
          const kind = m.tagName.toLowerCase() === "video" ? "视频" : "音频";
          pushItem(m.currentSrc || m.getAttribute("src"), kind, m.title);
          m.querySelectorAll("source[src]").forEach((s) => {
            pushItem(s.getAttribute("src"), kind, m.title);
          });
        });

        // 提取页面纯文本里裸写的 magnet:? 磁力链接
        const bodyText = document.body ? document.body.innerText : "";
        const magnetRe = /magnet:\?xt=urn:btih:[a-zA-Z0-9]{32,40}[^\s"'<>]*/gi;
        let m;
        while ((m = magnetRe.exec(bodyText)) !== null) {
          pushItem(m[0], "磁力", "页面文本磁力链接");
        }

        return {
          title: document.title || location.href,
          pageUrl: location.href,
          items
        };
      }
    });
    if (results && results[0] && results[0].result) {
      domItems = results[0].result.items || [];
    }
  } catch (e) {
    console.warn("扫描页面 DOM 失败:", e);
  }

  // 合并该标签页实时嗅探到的音视频流
  const sniffed = tabMediaMap.get(tab.id) || [];
  const mergedMap = new Map();

  for (const s of sniffed) {
    mergedMap.set(s.url, {
      url: s.url,
      kind: "嗅探媒体",
      text: s.contentType || "媒体流",
      size: s.size || 0,
      ext: extractExtFromUrlOrName(s.url, "") || guessExtFromMime(s.contentType)
    });
  }

  for (const it of domItems) {
    if (!mergedMap.has(it.url)) {
      mergedMap.set(it.url, {
        url: it.url,
        kind: it.kind,
        text: it.text || "",
        size: 0,
        ext: extractExtFromUrlOrName(it.url, it.text)
      });
    }
  }

  const payload = {
    pageTitle: tab.title || tab.url,
    pageUrl: tab.url,
    scannedAt: Date.now(),
    items: Array.from(mergedMap.values())
  };

  await chrome.storage.local.set({ lastBatchScan: payload });

  chrome.windows.create({
    url: chrome.runtime.getURL("batch.html"),
    type: "popup",
    width: 980,
    height: 720
  });
}

// 抓取当前页已渲染 DOM 与有序链接，打开网页文字提取 / 多章节批量合并窗口
async function scanPageAndOpenTextExtractor(tab, initialTab = "single") {
  if (!tab || !tab.id || !tab.url || /^(chrome|edge|about|chrome-extension):/i.test(tab.url)) {
    return;
  }

  let captured = null;
  try {
    const results = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: () => {
        const selectionText = String(window.getSelection ? window.getSelection() : "").trim();
        const links = [];
        const seen = new Set();
        document.querySelectorAll("a[href]").forEach((a) => {
          const href = a.getAttribute("href");
          if (!href) return;
          const trimmed = href.trim();
          if (!trimmed || /^(javascript:|mailto:|tel:|data:|blob:|#)/i.test(trimmed)) return;
          let abs = "";
          try {
            const u = new URL(trimmed, document.baseURI);
            if (u.protocol !== "http:" && u.protocol !== "https:") return;
            u.hash = "";
            abs = u.href;
          } catch {
            return;
          }
          if (seen.has(abs)) return;
          seen.add(abs);
          const txt = (a.textContent || a.title || "").replace(/\s+/g, " ").trim().slice(0, 140);
          links.push({ url: abs, text: txt });
        });

        let html = document.documentElement ? document.documentElement.outerHTML : "";
        if (html.length > 4 * 1024 * 1024) {
          html = document.body ? `<html><head><title>${document.title}</title></head><body>${document.body.innerHTML.slice(0, 4 * 1024 * 1024)}</body></html>` : "";
        }

        return {
          pageTitle: document.title || location.href,
          pageUrl: location.href,
          selectionText,
          html,
          links
        };
      }
    });
    if (results && results[0] && results[0].result) {
      captured = results[0].result;
    }
  } catch (e) {
    console.warn("采集网页正文 DOM 失败:", e);
  }

  const pageTitle = (captured && captured.pageTitle) || tab.title || tab.url;
  const pageUrl = (captured && captured.pageUrl) || tab.url;

  await chrome.storage.local.set({
    lastTextExtract: {
      pageTitle,
      pageUrl,
      selectionText: (captured && captured.selectionText) || "",
      html: (captured && captured.html) || "",
      capturedAt: Date.now()
    },
    lastChapterScan: {
      pageTitle,
      pageUrl,
      links: (captured && captured.links) || [],
      capturedAt: Date.now()
    }
  });

  chrome.windows.create({
    url: chrome.runtime.getURL(`text.html?tab=${initialTab}`),
    type: "popup",
    width: 1040,
    height: 760
  });
}

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId === "rbit-baidu-share") {
    const targetUrl = info.linkUrl || info.pageUrl || (tab && tab.url);
    if (!targetUrl) return;
    await sendBaiduShareToRbit(targetUrl, "");
  } else if (info.menuItemId === "rbit-download-video-page") {
    const targetUrl = info.linkUrl || info.pageUrl || (tab && tab.url);
    if (!targetUrl) return;
    await sendSingleToRbit({
      url: targetUrl,
      mode: "video",
      filename: tab && tab.title ? tab.title : null,
      referer: info.pageUrl || (tab && tab.url) || null
    });
  } else if (info.menuItemId === "rbit-download-link") {
    const targetUrl = info.linkUrl;
    if (!targetUrl) return;
    await sendSingleToRbit({
      url: targetUrl,
      referer: info.pageUrl || (tab && tab.url) || null,
      resolve_html_image: true
    });
  } else if (info.menuItemId === "rbit-download-media") {
    const targetUrl = info.srcUrl;
    if (!targetUrl) return;
    await sendSingleToRbit({
      url: targetUrl,
      referer: info.pageUrl || (tab && tab.url) || null,
      resolve_html_image: false
    });
  } else if (info.menuItemId === "rbit-download-all") {
    await scanPageAndOpenBatch(tab);
  } else if (info.menuItemId === "rbit-extract-page-text") {
    await scanPageAndOpenTextExtractor(tab, "single");
  } else if (info.menuItemId === "rbit-extract-chapters") {
    await scanPageAndOpenTextExtractor(tab, "batch");
  }
});

// 2. 网页感应：自动接管浏览器下载（仅在 rbit 本地运行中且命中规则时接管）
const interceptedDownloadIds = new Set();

chrome.downloads.onCreated.addListener(async (item) => {
  try {
    // 关键防护：Chromium/Edge 启动或重载扩展加载下载历史库时，会为所有历史记录重放 onCreated！
    // 仅拦截「状态为 in_progress、尚未结束、且开始时间在最近 30 秒内」的真正新下载。
    if (!item || item.state !== "in_progress" || item.endTime) return;
    if (item.startTime) {
      const startedMs = Date.parse(item.startTime);
      if (Number.isFinite(startedMs) && Math.abs(Date.now() - startedMs) > 30_000) {
        return;
      }
    }
    if (interceptedDownloadIds.has(item.id)) return;

    const settings = await getSettings();
    if (!settings.autoIntercept) return;

    const url = item.finalUrl || item.url;
    if (!url || !/^https?:\/\//i.test(url)) return;

    const ext = extractExtFromUrlOrName(url, item.filename);
    const allowedExts = parseExtSet(settings.interceptExts);
    const minBytes = Math.max(0, Number(settings.minSizeMB || 0)) * 1024 * 1024;
    const isTorrentMime = String(item.mime || "").toLowerCase().includes("bittorrent");

    const sizeMatched =
      minBytes > 0 && item.fileSize > 0 && item.fileSize >= minBytes;
    const extMatched = ext && allowedExts.has(ext);

    if (!settings.interceptAll && !extMatched && !sizeMatched && !isTorrentMime) {
      return;
    }

    const alive = await pingRbit(settings.port, 800);
    if (!alive || !alive.ok) {
      // rbit 未启动时彻底放行浏览器默认下载，绝不打断用户
      return;
    }

    // 二次校验：确认该下载项此刻仍处于真实进行中，杜绝历史记录或瞬时完成的条目被误接管
    const matched = await chrome.downloads.search({ id: item.id }).catch(() => []);
    const fresh = matched && matched[0];
    if (!fresh || fresh.state !== "in_progress" || fresh.endTime) {
      return;
    }

    interceptedDownloadIds.add(item.id);
    if (interceptedDownloadIds.size > 500) {
      interceptedDownloadIds.clear();
    }

    // 取消浏览器内置慢速下载并转交 rbit 多线程下载
    await chrome.downloads.cancel(item.id);
    chrome.downloads.erase({ id: item.id }, () => {});

    const rawName = fresh.filename || item.filename;
    const cleanName = rawName ? rawName.split(/[\\/]/).pop() : null;

    await sendSingleToRbit({
      url: fresh.finalUrl || fresh.url || url,
      filename: cleanName,
      referer: fresh.referrer || item.referrer || null
    });
  } catch (e) {
    console.warn("自动接管下载异常:", e);
  }
});

// 3. 轻量网页媒体嗅探（感应当前网页加载的视频/音频流）
function guessExtFromMime(mime) {
  const m = String(mime || "").toLowerCase();
  if (m.includes("mp4")) return "mp4";
  if (m.includes("webm")) return "webm";
  if (m.includes("mpegurl") || m.includes("m3u8")) return "m3u8";
  if (m.includes("flv")) return "flv";
  if (m.includes("mpeg")) return "mp3";
  if (m.includes("flac")) return "flac";
  if (m.includes("wav")) return "wav";
  if (m.includes("ogg")) return "ogg";
  if (m.includes("matroska")) return "mkv";
  return "";
}

function updateTabBadge(tabId) {
  const list = tabMediaMap.get(tabId) || [];
  const text = list.length > 0 ? String(Math.min(list.length, 99)) : "";
  chrome.action.setBadgeText({ tabId, text }).catch(() => {});
  if (text) {
    chrome.action.setBadgeBackgroundColor({ tabId, color: "#19a974" }).catch(() => {});
  }
}

chrome.webRequest.onResponseStarted.addListener(
  (details) => {
    if (details.tabId < 0 || !/^https?:\/\//i.test(details.url)) return;
    if (details.url.startsWith("http://127.0.0.1")) return;

    let contentType = "";
    let contentLength = 0;
    for (const h of details.responseHeaders || []) {
      const name = h.name.toLowerCase();
      if (name === "content-type") contentType = (h.value || "").split(";")[0].trim().toLowerCase();
      if (name === "content-length") contentLength = parseInt(h.value || "0", 10) || 0;
    }

    const ext = extractExtFromUrlOrName(details.url, "");
    const isMediaMime =
      contentType.startsWith("video/") ||
      contentType.startsWith("audio/") ||
      contentType.includes("mpegurl") ||
      contentType.includes("dash+xml");
    const isMediaExt = MEDIA_EXTS.has(ext);

    if (!isMediaMime && !isMediaExt) return;
    // 忽略极小的心跳/探测切片（m3u8 播放列表除外）
    if (contentLength > 0 && contentLength < 32 * 1024 && ext !== "m3u8" && !contentType.includes("mpegurl")) {
      return;
    }

    const list = tabMediaMap.get(details.tabId) || [];
    if (list.some((x) => x.url === details.url)) return;

    list.unshift({
      url: details.url,
      contentType: contentType || ext,
      size: contentLength,
      ext: ext || guessExtFromMime(contentType),
      referer: details.initiator || "",
      ts: Date.now()
    });
    if (list.length > 50) list.length = 50;
    tabMediaMap.set(details.tabId, list);
    updateTabBadge(details.tabId);
  },
  { urls: ["<all_urls>"] },
  ["responseHeaders"]
);

chrome.tabs.onRemoved.addListener((tabId) => {
  tabMediaMap.delete(tabId);
});

chrome.tabs.onUpdated.addListener((tabId, changeInfo) => {
  if (changeInfo.status === "loading") {
    tabMediaMap.delete(tabId);
    updateTabBadge(tabId);
  }
});

// 4. 处理来自 popup.js 和 batch.js 的消息
chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  (async () => {
    if (msg.type === "PING_RBIT") {
      const settings = await getSettings();
      const port = msg.port || settings.port;
      const info = await pingRbit(port);
      if (info && info.ok && info.baidu_enabled && !info.baidu_logged_in) {
        syncBaiduSession(false);
      }
      sendResponse({ connected: Boolean(info && info.ok), info, settings });
    } else if (msg.type === "SYNC_BAIDU_SESSION") {
      const res = await syncBaiduSession(true);
      sendResponse(res);
    } else if (msg.type === "BAIDU_SHARE_OPEN") {
      const res = await sendBaiduShareToRbit(msg.url || "", msg.pwd || "");
      sendResponse(res);
    } else if (msg.type === "GET_TAB_MEDIA") {
      const list = tabMediaMap.get(msg.tabId) || [];
      sendResponse({ items: list });
    } else if (msg.type === "SCAN_CURRENT_TAB") {
      const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
      await scanPageAndOpenBatch(tab);
      sendResponse({ ok: true });
    } else if (msg.type === "EXTRACT_TEXT_TAB") {
      const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
      await scanPageAndOpenTextExtractor(tab, msg.initialTab === "batch" ? "batch" : "single");
      sendResponse({ ok: true });
    } else if (msg.type === "SAVE_TEXT_TO_RBIT") {
      const res = await saveTextToRbit(msg.payload || {});
      sendResponse(res);
    } else if (msg.type === "SEND_SINGLE") {
      const res = await sendSingleToRbit(msg.payload);
      sendResponse(res);
    } else if (msg.type === "SEND_BATCH") {
      const res = await sendBatchToRbit(msg.items || [], msg.options || {});
      sendResponse(res);
    } else {
      sendResponse({ ok: false, message: "未知命令" });
    }
  })().catch((e) => {
    sendResponse({ ok: false, message: String(e) });
  });
  return true;
});
