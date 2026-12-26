const statusDot = document.getElementById("statusDot");
const statusText = document.getElementById("statusText");
const baiduStatusText = document.getElementById("baiduStatusText");
const syncBaiduBtn = document.getElementById("syncBaiduBtn");
const mediaCount = document.getElementById("mediaCount");
const mediaList = document.getElementById("mediaList");
const autoInterceptEl = document.getElementById("autoIntercept");
const interceptAllEl = document.getElementById("interceptAll");
const portEl = document.getElementById("port");
const httpThreadsEl = document.getElementById("httpThreads");
const interceptExtsEl = document.getElementById("interceptExts");
const toastEl = document.getElementById("toast");

function formatBytes(b) {
  if (!b || b <= 0) return "未知大小";
  const units = ["B", "KiB", "MiB", "GiB"];
  let v = b;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

function showToast(text, isErr = false) {
  toastEl.style.color = isErr ? "#ff7a7a" : "#5ee3a8";
  toastEl.textContent = text;
  setTimeout(() => {
    if (toastEl.textContent === text) toastEl.textContent = "";
  }, 3000);
}

async function refreshStatus() {
  const res = await chrome.runtime.sendMessage({ type: "PING_RBIT" });
  if (res && res.settings) {
    autoInterceptEl.checked = Boolean(res.settings.autoIntercept);
    interceptAllEl.checked = Boolean(res.settings.interceptAll);
    portEl.value = res.settings.port || 16800;
    httpThreadsEl.value = res.settings.httpThreads || 8;
    interceptExtsEl.value = res.settings.interceptExts || "";
  }
  if (res && res.connected) {
    statusDot.className = "dot ok";
    statusText.textContent = `已连接 rbit v${res.info.version}`;
    if (res.info.baidu_enabled) {
      if (res.info.baidu_logged_in) {
        baiduStatusText.style.color = "#5ee3a8";
        baiduStatusText.textContent = "百度网盘：已同步登录 ✓";
      } else {
        baiduStatusText.style.color = "#9fb0c7";
        baiduStatusText.textContent = "百度网盘：未登录（请先在浏览器登录 pan.baidu.com）";
      }
      syncBaiduBtn.disabled = false;
    } else {
      baiduStatusText.textContent = "百度网盘：当前版本未启用";
      syncBaiduBtn.disabled = true;
    }
  } else {
    statusDot.className = "dot err";
    statusText.textContent = "未连接（请先启动 rbit）";
    baiduStatusText.style.color = "#9fb0c7";
    baiduStatusText.textContent = "百度网盘：等待连接 rbit";
    syncBaiduBtn.disabled = true;
  }
}

async function loadTabMedia() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (!tab || !tab.id) return;
  const res = await chrome.runtime.sendMessage({
    type: "GET_TAB_MEDIA",
    tabId: tab.id
  });
  const items = (res && res.items) || [];
  mediaCount.textContent = `${items.length} 条`;

  if (!items.length) {
    mediaList.innerHTML =
      '<div class="empty">当前页面暂未感应到媒体流（播放视频后自动出现）</div>';
    return;
  }

  mediaList.innerHTML = "";
  for (const item of items) {
    const row = document.createElement("div");
    row.className = "media-item";

    const info = document.createElement("div");
    info.className = "media-info";

    const meta = document.createElement("div");
    meta.className = "media-meta";
    meta.textContent = `[${(item.ext || "媒体").toUpperCase()}] ${formatBytes(item.size)}`;

    const urlDiv = document.createElement("div");
    urlDiv.className = "media-url";
    urlDiv.title = item.url;
    urlDiv.textContent = item.url;

    info.appendChild(meta);
    info.appendChild(urlDiv);

    const dlBtn = document.createElement("button");
    dlBtn.className = "btn-sm";
    dlBtn.textContent = "下载";
    dlBtn.addEventListener("click", async () => {
      dlBtn.disabled = true;
      dlBtn.textContent = "发送中";
      const r = await chrome.runtime.sendMessage({
        type: "SEND_SINGLE",
        payload: {
          url: item.url,
          referer: tab.url || item.referer || null
        }
      });
      if (r && r.ok) {
        dlBtn.textContent = "已发送";
        showToast("已发送到 rbit 下载队列");
      } else {
        dlBtn.disabled = false;
        dlBtn.textContent = "下载";
        showToast((r && r.message) || "发送失败", true);
      }
    });

    row.appendChild(info);
    row.appendChild(dlBtn);
    mediaList.appendChild(row);
  }
}

document.getElementById("syncBaiduBtn").addEventListener("click", async () => {
  syncBaiduBtn.disabled = true;
  syncBaiduBtn.textContent = "同步中...";
  const r = await chrome.runtime.sendMessage({ type: "SYNC_BAIDU_SESSION" });
  syncBaiduBtn.disabled = false;
  syncBaiduBtn.textContent = "同步登录态";
  if (r && r.ok) {
    showToast("已同步浏览器百度网盘登录态");
    setTimeout(refreshStatus, 600);
  } else {
    showToast((r && r.message) || "同步失败", true);
  }
});

document.getElementById("downloadVideoPageBtn").addEventListener("click", async () => {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (!tab || !tab.url || !/^https?:\/\//i.test(tab.url)) {
    showToast("当前页面不是有效的网页链接", true);
    return;
  }
  const btn = document.getElementById("downloadVideoPageBtn");
  const quality = document.getElementById("videoQuality").value || "best";
  btn.disabled = true;
  btn.textContent = "发送中（携带登录态）...";
  const r = await chrome.runtime.sendMessage({
    type: "SEND_SINGLE",
    payload: {
      url: tab.url,
      mode: "video",
      video_quality: quality,
      filename: tab.title || null,
      referer: tab.url
    }
  });
  if (r && r.ok) {
    btn.textContent = "已发送到 rbit";
    showToast("已发送到 rbit 视频下载队列！");
    setTimeout(() => window.close(), 900);
  } else {
    btn.disabled = false;
    btn.textContent = "下载当前页视频 (B站/抖音/YT)";
    showToast((r && r.message) || "发送失败，请检查 rbit 是否已运行", true);
  }
});

document.getElementById("scanPageBtn").addEventListener("click", async () => {
  await chrome.runtime.sendMessage({ type: "SCAN_CURRENT_TAB" });
  window.close();
});

document.getElementById("extractSingleTextBtn").addEventListener("click", async () => {
  await chrome.runtime.sendMessage({ type: "EXTRACT_TEXT_TAB", initialTab: "single" });
  window.close();
});

document.getElementById("extractChaptersBtn").addEventListener("click", async () => {
  await chrome.runtime.sendMessage({ type: "EXTRACT_TEXT_TAB", initialTab: "batch" });
  window.close();
});

document.getElementById("saveBtn").addEventListener("click", async () => {
  const port = Math.min(65535, Math.max(1024, parseInt(portEl.value, 10) || 16800));
  const httpThreads = Math.min(32, Math.max(1, parseInt(httpThreadsEl.value, 10) || 8));
  await chrome.storage.local.set({
    autoIntercept: autoInterceptEl.checked,
    interceptAll: interceptAllEl.checked,
    port,
    httpThreads,
    interceptExts: interceptExtsEl.value.trim()
  });
  showToast("设置已保存");
  await refreshStatus();
});

refreshStatus();
loadTabMedia();
