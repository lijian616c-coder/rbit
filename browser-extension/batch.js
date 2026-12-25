const PRESET_GROUPS = [
  { id: "all", label: "全部资源", exts: null },
  { id: "gallery", label: "图集/二级页原图", kindOnly: "图集链接" },
  { id: "video", label: "视频", exts: new Set(["mp4", "mkv", "webm", "avi", "mov", "flv", "wmv", "m4v", "ts", "m3u8"]) },
  { id: "archive", label: "压缩包", exts: new Set(["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst", "iso", "img"]) },
  { id: "software", label: "安装包", exts: new Set(["exe", "msi", "dmg", "pkg", "deb", "rpm", "apk", "appimage"]) },
  { id: "image", label: "图片", exts: new Set(["jpg", "jpeg", "png", "webp", "gif", "bmp", "svg", "avif", "ico"]) },
  { id: "audio", label: "音频", exts: new Set(["mp3", "flac", "wav", "aac", "m4a", "ogg", "opus"]) },
  { id: "doc", label: "文档", exts: new Set(["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "epub", "txt", "md"]) },
  { id: "bt", label: "种子/磁力", exts: new Set(["torrent", "magnet"]) },
  { id: "sniffed", label: "本页嗅探媒体", kindOnly: "嗅探媒体" }
];

let scanData = { pageTitle: "", pageUrl: "", items: [] };
let activeGroup = "all";
let selectedExts = new Set(); // 为空表示不额外限制具体扩展名
let checkedUrls = new Set();
let rbitConnected = false;

const pageInfoEl = document.getElementById("pageInfo");
const connBadgeEl = document.getElementById("connBadge");
const groupBarEl = document.getElementById("groupBar");
const extBarEl = document.getElementById("extBar");
const customExtInput = document.getElementById("customExtInput");
const keywordInput = document.getElementById("keywordInput");
const tableBodyEl = document.getElementById("tableBody");
const masterCheckEl = document.getElementById("masterCheck");
const sendBtn = document.getElementById("sendBtn");
const statusMsgEl = document.getElementById("statusMsg");
const resolveHtmlCheck = document.getElementById("resolveHtmlCheck");
const threadsInput = document.getElementById("threadsInput");
const outputDirInput = document.getElementById("outputDirInput");

function normalizeExt(ext) {
  return ext ? ext.toLowerCase() : "(无扩展名)";
}

function deriveDisplayName(item) {
  if (item.ext === "magnet") {
    const m = /[?&]dn=([^&]+)/i.exec(item.url);
    if (m) {
      try {
        return decodeURIComponent(m[1].replace(/\+/g, " "));
      } catch {
        return m[1];
      }
    }
    return item.text || "磁力链接";
  }
  try {
    const u = new URL(item.url);
    const seg = u.pathname.split("/").filter(Boolean).pop();
    if (seg) {
      try {
        return decodeURIComponent(seg);
      } catch {
        return seg;
      }
    }
  } catch {}
  return item.text || item.url;
}

function getCustomExtFilterSet() {
  const raw = customExtInput.value.trim();
  if (!raw) return null;
  const set = new Set(
    raw
      .toLowerCase()
      .split(/[\s,;|]+/)
      .map((s) => s.replace(/^\./, "").trim())
      .filter(Boolean)
  );
  return set.size > 0 ? set : null;
}

function getVisibleItems() {
  const group = PRESET_GROUPS.find((g) => g.id === activeGroup) || PRESET_GROUPS[0];
  const customExts = getCustomExtFilterSet();
  const kw = keywordInput.value.trim().toLowerCase();

  return scanData.items.filter((item) => {
    const extKey = normalizeExt(item.ext);
    if (group.kindOnly && item.kind !== group.kindOnly) return false;
    if (group.exts && !group.exts.has(item.ext)) return false;
    if (selectedExts.size > 0 && !selectedExts.has(extKey)) return false;
    if (customExts && !customExts.has(item.ext)) return false;
    if (kw) {
      const hay = `${item.displayName} ${item.text} ${item.url}`.toLowerCase();
      if (!hay.includes(kw)) return false;
    }
    return true;
  });
}

function renderGroups() {
  groupBarEl.innerHTML = "";
  for (const g of PRESET_GROUPS) {
    const count = scanData.items.filter((it) => {
      if (g.kindOnly) return it.kind === g.kindOnly;
      if (g.exts) return g.exts.has(it.ext);
      return true;
    }).length;
    if (g.id !== "all" && count === 0) continue;

    const btn = document.createElement("span");
    btn.className = `chip ${activeGroup === g.id ? "active" : ""}`;
    btn.textContent = `${g.label} (${count})`;
    btn.addEventListener("click", () => {
      activeGroup = g.id;
      selectedExts.clear();
      renderGroups();
      renderExtChips();
      renderTable();
    });
    groupBarEl.appendChild(btn);
  }
}

function renderExtChips() {
  const counts = new Map();
  for (const it of scanData.items) {
    const k = normalizeExt(it.ext);
    counts.set(k, (counts.get(k) || 0) + 1);
  }
  const sorted = Array.from(counts.entries()).sort((a, b) => {
    if (a[0] === "(无扩展名)") return 1;
    if (b[0] === "(无扩展名)") return -1;
    return b[1] - a[1];
  });

  extBarEl.innerHTML = "";
  const label = document.createElement("span");
  label.style.color = "#8fa2bc";
  label.style.fontSize = "12px";
  label.textContent = "自选扩展名：";
  extBarEl.appendChild(label);

  for (const [extKey, cnt] of sorted) {
    const chip = document.createElement("span");
    const isSel = selectedExts.has(extKey);
    chip.className = `ext-chip ${isSel ? "selected" : ""}`;
    chip.textContent = `${isSel ? "✓ " : ""}${extKey === "(无扩展名)" ? extKey : "." + extKey} (${cnt})`;
    chip.addEventListener("click", () => {
      activeGroup = "all";
      if (selectedExts.has(extKey)) {
        selectedExts.delete(extKey);
      } else {
        selectedExts.add(extKey);
      }
      renderGroups();
      renderExtChips();
      renderTable();
    });
    extBarEl.appendChild(chip);
  }
}

function updateSendButton() {
  const n = checkedUrls.size;
  sendBtn.textContent = `发送到 rbit 下载 (${n})`;
  sendBtn.disabled = n === 0 || !rbitConnected;
}

function renderTable() {
  const visible = getVisibleItems();
  tableBodyEl.innerHTML = "";

  const allVisibleChecked =
    visible.length > 0 && visible.every((it) => checkedUrls.has(it.url));
  masterCheckEl.checked = allVisibleChecked;

  if (visible.length === 0) {
    const tr = document.createElement("tr");
    tr.innerHTML = `<td colspan="5" style="text-align:center;color:#7e8da3;padding:28px">当前筛选条件下没有匹配的资源</td>`;
    tableBodyEl.appendChild(tr);
    updateSendButton();
    return;
  }

  for (const item of visible) {
    const tr = document.createElement("tr");

    const tdCb = document.createElement("td");
    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.checked = checkedUrls.has(item.url);
    cb.addEventListener("change", () => {
      if (cb.checked) checkedUrls.add(item.url);
      else checkedUrls.delete(item.url);
      updateSendButton();
    });
    tdCb.appendChild(cb);

    const tdExt = document.createElement("td");
    tdExt.innerHTML = `<span class="tag-ext">${item.ext ? "." + item.ext : "无"}</span>`;

    const tdKind = document.createElement("td");
    tdKind.innerHTML = `<span class="tag-kind">${item.kind || "链接"}</span>`;

    const tdName = document.createElement("td");
    tdName.title = item.displayName;
    tdName.textContent = item.displayName;

    const tdUrl = document.createElement("td");
    tdUrl.className = "url-cell";
    tdUrl.title = item.url;
    tdUrl.textContent = item.url;

    tr.appendChild(tdCb);
    tr.appendChild(tdExt);
    tr.appendChild(tdKind);
    tr.appendChild(tdName);
    tr.appendChild(tdUrl);

    tr.addEventListener("click", (e) => {
      if (e.target === cb) return;
      cb.checked = !cb.checked;
      cb.dispatchEvent(new Event("change"));
    });

    tableBodyEl.appendChild(tr);
  }

  updateSendButton();
}

masterCheckEl.addEventListener("change", () => {
  const visible = getVisibleItems();
  if (masterCheckEl.checked) {
    visible.forEach((it) => checkedUrls.add(it.url));
  } else {
    visible.forEach((it) => checkedUrls.delete(it.url));
  }
  renderTable();
});

document.getElementById("selectVisibleBtn").addEventListener("click", () => {
  getVisibleItems().forEach((it) => checkedUrls.add(it.url));
  renderTable();
});

document.getElementById("invertVisibleBtn").addEventListener("click", () => {
  for (const it of getVisibleItems()) {
    if (checkedUrls.has(it.url)) checkedUrls.delete(it.url);
    else checkedUrls.add(it.url);
  }
  renderTable();
});

document.getElementById("clearSelBtn").addEventListener("click", () => {
  checkedUrls.clear();
  renderTable();
});

customExtInput.addEventListener("input", () => renderTable());
keywordInput.addEventListener("input", () => renderTable());

sendBtn.addEventListener("click", async () => {
  const selectedItems = scanData.items.filter((it) => checkedUrls.has(it.url));
  if (!selectedItems.length) return;

  sendBtn.disabled = true;
  statusMsgEl.style.color = "#9bb0cc";
  statusMsgEl.textContent = `正在发送 ${selectedItems.length} 个任务到 rbit...`;

  const threads = Math.min(32, Math.max(1, parseInt(threadsInput.value, 10) || 8));
  const outDir = outputDirInput.value.trim() || null;
  const resolveHtml = Boolean(resolveHtmlCheck && resolveHtmlCheck.checked);

  const res = await chrome.runtime.sendMessage({
    type: "SEND_BATCH",
    items: selectedItems.map((it) => ({
      url: it.url,
      mode: it.ext === "magnet" || it.ext === "torrent" ? "bt" : "http",
      filename:
        it.kind === "图集链接" || !it.ext || it.ext === "magnet"
          ? null
          : it.displayName
    })),
    options: {
      referer: scanData.pageUrl,
      http_threads: threads,
      output_folder: outDir,
      resolve_html_image: resolveHtml
    }
  });

  if (res && res.ok) {
    statusMsgEl.style.color = "#5ee3a8";
    statusMsgEl.textContent = res.message || `已发送 ${selectedItems.length} 个任务到 rbit！`;
    setTimeout(() => window.close(), 1200);
  } else {
    statusMsgEl.style.color = "#ff7a7a";
    statusMsgEl.textContent = (res && res.message) || "发送失败，请检查 rbit 是否已运行";
    updateSendButton();
  }
});

async function init() {
  const ping = await chrome.runtime.sendMessage({ type: "PING_RBIT" });
  if (ping && ping.settings && ping.settings.httpThreads) {
    threadsInput.value = ping.settings.httpThreads;
  }
  if (ping && ping.connected) {
    rbitConnected = true;
    connBadgeEl.className = "conn-badge ok";
    connBadgeEl.textContent = `已连接本地 rbit v${ping.info.version}`;
  } else {
    rbitConnected = false;
    connBadgeEl.className = "conn-badge err";
    connBadgeEl.textContent = "未连接 rbit（请先启动桌面程序）";
  }

  const stored = await chrome.storage.local.get("lastBatchScan");
  if (stored && stored.lastBatchScan) {
    scanData = stored.lastBatchScan;
    scanData.items = (scanData.items || []).map((it) => ({
      ...it,
      displayName: deriveDisplayName(it)
    }));
  }

  pageInfoEl.textContent = `来源：${scanData.pageTitle || "未知页面"}（共扫描 ${scanData.items.length} 条资源）`;

  // 默认智能预选高价值文件扩展名（若页面存在压缩包/视频/安装包/种子等），否则全展示供用户自选
  renderGroups();
  renderExtChips();
  renderTable();
}

init();
