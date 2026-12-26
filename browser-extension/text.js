/* global RbitTextExtractor */
const tabSingleBtn = document.getElementById("tabSingleBtn");
const tabBatchBtn = document.getElementById("tabBatchBtn");
const panelSingle = document.getElementById("panelSingle");
const panelBatch = document.getElementById("panelBatch");
const connBadge = document.getElementById("connBadge");
const statusMsg = document.getElementById("statusMsg");
const copyBtn = document.getElementById("copyBtn");
const saveBtn = document.getElementById("saveBtn");

// Tab 1 elements
const singleTitleEl = document.getElementById("singleTitle");
const singleFormatEl = document.getElementById("singleFormat");
const singleSourceModeEl = document.getElementById("singleSourceMode");
const singleWordCountEl = document.getElementById("singleWordCount");
const singleUrlHintEl = document.getElementById("singleUrlHint");
const singlePreviewEl = document.getElementById("singlePreview");

// Tab 2 elements
const bookTitleEl = document.getElementById("bookTitle");
const bookFormatEl = document.getElementById("bookFormat");
const stripAdsCheck = document.getElementById("stripAdsCheck");
const includeTocCheck = document.getElementById("includeTocCheck");
const concurrencySelect = document.getElementById("concurrencySelect");
const delaySelect = document.getElementById("delaySelect");
const onlyChapterCheck = document.getElementById("onlyChapterCheck");
const chapterFilterInput = document.getElementById("chapterFilterInput");
const rangeStartEl = document.getElementById("rangeStart");
const rangeEndEl = document.getElementById("rangeEnd");
const masterCheck = document.getElementById("masterCheck");
const chapterTbody = document.getElementById("chapterTbody");
const chapterCountPill = document.getElementById("chapterCountPill");
const crawlProgressFill = document.getElementById("crawlProgressFill");
const crawlProgressText = document.getElementById("crawlProgressText");
const startCrawlBtn = document.getElementById("startCrawlBtn");
const pauseCrawlBtn = document.getElementById("pauseCrawlBtn");
const stopCrawlBtn = document.getElementById("stopCrawlBtn");
const retryFailedBtn = document.getElementById("retryFailedBtn");
const previewBookBtn = document.getElementById("previewBookBtn");
const bookPreviewModal = document.getElementById("bookPreviewModal");
const bookPreviewTitle = document.getElementById("bookPreviewTitle");
const bookPreviewText = document.getElementById("bookPreviewText");

let activeTab = "single";
let rbitConnected = false;
let rbitDownloadDir = "";

// Tab 1 state
let singleData = {
  pageUrl: "",
  title: "",
  articleText: "",
  articleMarkdown: "",
  selectionText: ""
};

// Tab 2 state
let catalogMeta = {
  pageUrl: "",
  pageTitle: ""
};
let catalogItems = []; // { id, url, title, isChapter, sameHost, checked, status: 'wait'|'run'|'ok'|'err', error?, textBody?, mdBody?, chars? }
let crawlRunning = false;
let crawlPaused = false;
let crawlAbort = false;

function setStatus(text, isError = false) {
  statusMsg.style.color = isError ? "#f87171" : "#34d399";
  statusMsg.textContent = text;
}

function formatCharCount(n) {
  if (n >= 10000) return `${(n / 10000).toFixed(2)} 万字`;
  return `${n} 字`;
}

function switchTab(tab) {
  activeTab = tab;
  tabSingleBtn.classList.toggle("active", tab === "single");
  tabBatchBtn.classList.toggle("active", tab === "batch");
  panelSingle.classList.toggle("active", tab === "single");
  panelBatch.classList.toggle("active", tab === "batch");
  updateFooterButtons();
}

tabSingleBtn.addEventListener("click", () => switchTab("single"));
tabBatchBtn.addEventListener("click", () => switchTab("batch"));

function updateSinglePreview() {
  const mode = singleSourceModeEl.value;
  const fmt = singleFormatEl.value;
  let content = "";
  if (mode === "selection" && singleData.selectionText) {
    content =
      fmt === "md"
        ? `# ${singleTitleEl.value.trim() || singleData.title}\n\n${singleData.selectionText}`
        : singleData.selectionText;
  } else {
    content = fmt === "md" ? singleData.articleMarkdown : singleData.articleText;
  }
  singlePreviewEl.value = content;
  updateSingleWordCount();
}

function updateSingleWordCount() {
  const chars = singlePreviewEl.value.replace(/\s+/g, "").length;
  singleWordCountEl.textContent = formatCharCount(chars);
  updateFooterButtons();
}

singleFormatEl.addEventListener("change", updateSinglePreview);
singleSourceModeEl.addEventListener("change", updateSinglePreview);
singlePreviewEl.addEventListener("input", updateSingleWordCount);

// ---------- Tab 2: Chapter List & Batch Crawl ----------
function getVisibleChapters() {
  const kw = chapterFilterInput.value.trim().toLowerCase();
  const onlyChap = onlyChapterCheck.checked;
  return catalogItems.filter((it) => {
    if (onlyChap && !it.isChapter) return false;
    if (kw && !it.title.toLowerCase().includes(kw) && !it.url.toLowerCase().includes(kw)) {
      return false;
    }
    return true;
  });
}

function updateBatchStats() {
  const checked = catalogItems.filter((it) => it.checked);
  const done = catalogItems.filter((it) => it.status === "ok");
  const failed = catalogItems.filter((it) => it.status === "err");
  const totalChars = done.reduce((acc, it) => acc + (it.chars || 0), 0);

  chapterCountPill.textContent = `已选 ${checked.length} 章 · 已抓 ${done.length} 章`;
  retryFailedBtn.style.display = failed.length > 0 && !crawlRunning ? "inline-block" : "none";
  previewBookBtn.disabled = done.length === 0;

  if (checked.length > 0 && (crawlRunning || done.length > 0 || failed.length > 0)) {
    const finished = checked.filter((it) => it.status === "ok" || it.status === "err").length;
    const pct = Math.min(100, Math.round((finished / checked.length) * 100));
    crawlProgressFill.style.width = `${pct}%`;
    crawlProgressText.textContent = `${finished} / ${checked.length} 章 · ${formatCharCount(totalChars)}`;
  } else {
    crawlProgressFill.style.width = "0%";
    crawlProgressText.textContent = "待开始";
  }

  updateFooterButtons();
}

function renderChapterTable() {
  const visible = getVisibleChapters();
  chapterTbody.innerHTML = "";

  masterCheck.checked = visible.length > 0 && visible.every((it) => it.checked);

  if (visible.length === 0) {
    const tr = document.createElement("tr");
    tr.innerHTML = `<td colspan="5" style="text-align:center;color:#7e8fa9;padding:30px;">没有匹配到章节链接（可取消勾选「仅看疑似章节」查看全部链接）</td>`;
    chapterTbody.appendChild(tr);
    updateBatchStats();
    return;
  }

  const frag = document.createDocumentFragment();
  visible.forEach((item, visIdx) => {
    const tr = document.createElement("tr");

    const tdChk = document.createElement("td");
    tdChk.className = "col-chk";
    const cb = document.createElement("input");
    cb.type = "checkbox";
    cb.checked = item.checked;
    cb.disabled = crawlRunning;
    cb.addEventListener("change", () => {
      item.checked = cb.checked;
      updateBatchStats();
    });
    tdChk.appendChild(cb);

    const tdIdx = document.createElement("td");
    tdIdx.className = "col-idx";
    tdIdx.textContent = String(visIdx + 1);

    const tdTitle = document.createElement("td");
    tdTitle.className = "col-title";
    tdTitle.title = item.title;
    tdTitle.textContent = item.title;

    const tdUrl = document.createElement("td");
    tdUrl.className = "col-url";
    tdUrl.title = item.url;
    tdUrl.textContent = item.url;

    const tdSt = document.createElement("td");
    tdSt.className = "col-status";
    if (item.status === "run") {
      tdSt.innerHTML = `<span class="st-run">抓取中...</span>`;
    } else if (item.status === "ok") {
      tdSt.innerHTML = `<span class="st-ok">已抓 ${item.chars || 0} 字</span>`;
    } else if (item.status === "err") {
      tdSt.innerHTML = `<span class="st-err" title="${(item.error || "").replace(/"/g, "&quot;")}">失败</span>`;
    } else {
      tdSt.innerHTML = `<span class="st-wait">待抓取</span>`;
    }

    tr.appendChild(tdChk);
    tr.appendChild(tdIdx);
    tr.appendChild(tdTitle);
    tr.appendChild(tdUrl);
    tr.appendChild(tdSt);

    tr.addEventListener("click", (e) => {
      if (e.target === cb || crawlRunning) return;
      item.checked = !item.checked;
      cb.checked = item.checked;
      updateBatchStats();
    });

    frag.appendChild(tr);
  });

  chapterTbody.appendChild(frag);
  updateBatchStats();
}

masterCheck.addEventListener("change", () => {
  if (crawlRunning) return;
  const visible = getVisibleChapters();
  visible.forEach((it) => {
    it.checked = masterCheck.checked;
  });
  renderChapterTable();
});

onlyChapterCheck.addEventListener("change", renderChapterTable);
chapterFilterInput.addEventListener("input", renderChapterTable);

document.getElementById("selectAllBtn").addEventListener("click", () => {
  if (crawlRunning) return;
  getVisibleChapters().forEach((it) => (it.checked = true));
  renderChapterTable();
});

document.getElementById("invertBtn").addEventListener("click", () => {
  if (crawlRunning) return;
  getVisibleChapters().forEach((it) => (it.checked = !it.checked));
  renderChapterTable();
});

document.getElementById("clearSelBtn").addEventListener("click", () => {
  if (crawlRunning) return;
  catalogItems.forEach((it) => (it.checked = false));
  renderChapterTable();
});

document.getElementById("selectRangeBtn").addEventListener("click", () => {
  if (crawlRunning) return;
  const visible = getVisibleChapters();
  const a = Math.max(1, parseInt(rangeStartEl.value, 10) || 1);
  const b = Math.max(a, parseInt(rangeEndEl.value, 10) || visible.length);
  visible.forEach((it, idx) => {
    const pos = idx + 1;
    it.checked = pos >= a && pos <= b;
  });
  renderChapterTable();
});

document.getElementById("reverseOrderBtn").addEventListener("click", () => {
  if (crawlRunning) return;
  catalogItems.reverse();
  renderChapterTable();
  setStatus("已反转章节顺序");
});

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function fetchChapter(item) {
  const resp = await fetch(item.url, {
    method: "GET",
    credentials: "include",
    cache: "no-store"
  });
  if (!resp.ok) {
    throw new Error(`HTTP ${resp.status}`);
  }
  const buf = await resp.arrayBuffer();
  const html = RbitTextExtractor.decodeHtmlBytes(buf, resp.headers.get("content-type"));
  const doc = new DOMParser().parseFromString(html, "text/html");
  const extracted = RbitTextExtractor.extractArticleFromDocument(doc, item.url);
  if (!extracted.text || extracted.charCount < 10) {
    throw new Error("未提取到有效正文");
  }
  item.textBody = extracted.text;
  item.mdBody = extracted.markdown;
  item.chars = extracted.charCount;
  if (!item.title || item.title === item.url) {
    item.title = extracted.title;
  }
}

async function runBatchCrawl(onlyFailed = false) {
  const targets = catalogItems.filter((it) => {
    if (!it.checked) return false;
    if (onlyFailed) return it.status === "err";
    return it.status !== "ok";
  });

  if (targets.length === 0) {
    setStatus("没有需要抓取的章节（请先勾选待抓取章节）", true);
    return;
  }

  crawlRunning = true;
  crawlPaused = false;
  crawlAbort = false;
  startCrawlBtn.disabled = true;
  pauseCrawlBtn.disabled = false;
  pauseCrawlBtn.textContent = "暂停";
  stopCrawlBtn.disabled = false;
  renderChapterTable();

  const concurrency = Math.max(1, Math.min(5, parseInt(concurrencySelect.value, 10) || 2));
  const delayMs = Math.max(0, parseInt(delaySelect.value, 10) || 350);
  let cursor = 0;
  let lastRender = 0;

  const scheduleRender = (force = false) => {
    const now = Date.now();
    if (force || now - lastRender > 220) {
      lastRender = now;
      renderChapterTable();
    }
  };

  setStatus(`正在并发抓取 ${targets.length} 章（并发 ${concurrency}，间隔 ${delayMs}ms）...`);

  const workers = Array.from({ length: concurrency }, async () => {
    while (!crawlAbort) {
      while (crawlPaused && !crawlAbort) {
        await sleep(200);
      }
      if (crawlAbort) break;
      const idx = cursor++;
      if (idx >= targets.length) break;

      const item = targets[idx];
      item.status = "run";
      item.error = null;
      scheduleRender();

      try {
        await fetchChapter(item);
        item.status = "ok";
      } catch (e) {
        item.status = "err";
        item.error = String(e && e.message ? e.message : e);
      }
      scheduleRender();
      if (delayMs > 0 && !crawlAbort) {
        await sleep(delayMs);
      }
    }
  });

  await Promise.all(workers);

  crawlRunning = false;
  crawlPaused = false;
  startCrawlBtn.disabled = false;
  pauseCrawlBtn.disabled = true;
  pauseCrawlBtn.textContent = "暂停";
  stopCrawlBtn.disabled = true;
  renderChapterTable();

  const okCnt = catalogItems.filter((it) => it.checked && it.status === "ok").length;
  const errCnt = catalogItems.filter((it) => it.checked && it.status === "err").length;
  if (crawlAbort) {
    setStatus(`已停止抓取（已完成 ${okCnt} 章，可直接合并保存已抓取部分）`);
  } else if (errCnt > 0) {
    setStatus(`抓取结束：成功 ${okCnt} 章，失败 ${errCnt} 章（可点「重试失败章」）`, true);
  } else {
    setStatus(`全部 ${okCnt} 章抓取完成！点击右下角即可合并保存到 rbit 下载目录`);
  }
}

startCrawlBtn.addEventListener("click", () => runBatchCrawl(false));
retryFailedBtn.addEventListener("click", () => runBatchCrawl(true));
pauseCrawlBtn.addEventListener("click", () => {
  if (!crawlRunning) return;
  crawlPaused = !crawlPaused;
  pauseCrawlBtn.textContent = crawlPaused ? "继续" : "暂停";
  setStatus(crawlPaused ? "已暂停批量抓取" : "已继续批量抓取...");
});
stopCrawlBtn.addEventListener("click", () => {
  if (!crawlRunning) return;
  crawlAbort = true;
  crawlPaused = false;
  setStatus("正在停止抓取...");
});

function buildCurrentOutput() {
  if (activeTab === "single") {
    const content = singlePreviewEl.value;
    const format = singleFormatEl.value || "txt";
    const filename = singleTitleEl.value.trim() || singleData.title || "网页正文";
    return { filename, format, content };
  } else {
    const ready = catalogItems.filter((it) => it.checked && it.status === "ok");
    const format = bookFormatEl.value || "txt";
    const filename = bookTitleEl.value.trim() || catalogMeta.pageTitle || "合并电子书";
    if (ready.length === 0) return { filename, format, content: "" };
    const content = RbitTextExtractor.assembleBook({
      bookTitle: filename,
      chapters: ready,
      format,
      stripAds: stripAdsCheck.checked,
      includeToc: includeTocCheck.checked,
      sourceUrl: catalogMeta.pageUrl
    });
    return { filename, format, content };
  }
}

function updateFooterButtons() {
  if (activeTab === "single") {
    const hasText = singlePreviewEl.value.trim().length > 0;
    copyBtn.disabled = !hasText;
    saveBtn.disabled = !hasText;
    saveBtn.textContent = rbitConnected ? "保存到 rbit 下载目录" : "下载到本地 (.txt/.md)";
  } else {
    const readyCnt = catalogItems.filter((it) => it.checked && it.status === "ok").length;
    copyBtn.disabled = readyCnt === 0 || crawlRunning;
    saveBtn.disabled = readyCnt === 0 || crawlRunning;
    saveBtn.textContent = rbitConnected
      ? `合并保存到 rbit（${readyCnt} 章）`
      : `合并下载到本地（${readyCnt} 章）`;
  }
}

previewBookBtn.addEventListener("click", () => {
  const out = buildCurrentOutput();
  if (!out.content) return;
  bookPreviewTitle.textContent = `${out.filename}.${out.format} — 共 ${formatCharCount(
    out.content.replace(/\s+/g, "").length
  )}`;
  // 超长小说预览前 80,000 字符防止 textarea 卡顿，保存与复制仍为完整全文
  bookPreviewText.value =
    out.content.length > 80000
      ? `${out.content.slice(0, 80000)}\n\n...（预览已截断前 8 万字，保存和复制将包含全部 ${out.content.length} 字符）`
      : out.content;
  bookPreviewModal.classList.add("open");
});

document.getElementById("closePreviewModalBtn").addEventListener("click", () => {
  bookPreviewModal.classList.remove("open");
});
bookPreviewModal.addEventListener("click", (e) => {
  if (e.target === bookPreviewModal) bookPreviewModal.classList.remove("open");
});

copyBtn.addEventListener("click", async () => {
  const out = buildCurrentOutput();
  if (!out.content.trim()) return;
  try {
    await navigator.clipboard.writeText(out.content);
    setStatus(`已复制全文到剪贴板（${formatCharCount(out.content.replace(/\s+/g, "").length)}）`);
  } catch (e) {
    setStatus(`复制失败: ${e}`, true);
  }
});

saveBtn.addEventListener("click", async () => {
  const out = buildCurrentOutput();
  if (!out.content.trim()) {
    setStatus("没有可保存的文字内容", true);
    return;
  }

  saveBtn.disabled = true;
  setStatus("正在保存文件...");

  if (rbitConnected) {
    const res = await chrome.runtime.sendMessage({
      type: "SAVE_TEXT_TO_RBIT",
      payload: {
        filename: out.filename,
        format: out.format,
        content: out.content
      }
    });
    if (res && res.ok) {
      setStatus(`已保存到 rbit 下载目录：${res.filename}（${res.saved_path}）`);
      saveBtn.disabled = false;
      return;
    }
    setStatus((res && res.message) || "保存到 rbit 失败，已切换浏览器本地保存", true);
  }

  // rbit 未启动时优雅兜底：直接触发 Blob 本地下载（不走 http 协议不会被自动接管）
  const safeBase = out.filename.replace(/[<>:"/\\|?*]/g, "_").slice(0, 100) || "extracted";
  const ext = out.format === "md" ? "md" : "txt";
  const fname = safeBase.toLowerCase().endsWith(`.${ext}`) ? safeBase : `${safeBase}.${ext}`;
  const blob = new Blob([out.content], { type: "text/plain;charset=utf-8" });
  const blobUrl = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = blobUrl;
  a.download = fname;
  a.click();
  setTimeout(() => URL.revokeObjectURL(blobUrl), 5000);
  setStatus(`已通过浏览器保存：${fname}`);
  saveBtn.disabled = false;
});

async function init() {
  const params = new URLSearchParams(location.search);
  const initTab = params.get("tab") === "batch" ? "batch" : "single";

  const ping = await chrome.runtime.sendMessage({ type: "PING_RBIT" });
  if (ping && ping.connected) {
    rbitConnected = true;
    rbitDownloadDir = (ping.info && ping.info.download_dir) || "";
    connBadge.className = "conn-badge ok";
    connBadge.textContent = `已连接 rbit v${ping.info.version}`;
  } else {
    rbitConnected = false;
    connBadge.className = "conn-badge err";
    connBadge.textContent = "rbit 未运行（支持复制与本地保存）";
  }

  const stored = await chrome.storage.local.get(["lastTextExtract", "lastChapterScan"]);

  // 初始化 Tab 1：单页正文
  if (stored.lastTextExtract) {
    const raw = stored.lastTextExtract;
    const doc = new DOMParser().parseFromString(raw.html || "", "text/html");
    const extracted = RbitTextExtractor.extractArticleFromDocument(doc, raw.pageUrl || "");
    singleData = {
      pageUrl: raw.pageUrl || "",
      title: extracted.title || raw.pageTitle || "网页正文",
      articleText: extracted.text,
      articleMarkdown: extracted.markdown,
      selectionText: RbitTextExtractor.cleanZeroWidthAndSpaces(raw.selectionText || "")
    };
    singleTitleEl.value = singleData.title;
    singleUrlHintEl.textContent = singleData.pageUrl;
    singleUrlHintEl.title = singleData.pageUrl;

    if (singleData.selectionText.length >= 10) {
      singleSourceModeEl.style.display = "inline-block";
      singleSourceModeEl.value = "selection";
    }
    updateSinglePreview();
    if (initTab === "single") {
      setStatus(
        `提取完成（识别区域: ${extracted.selectorUsed}，共 ${formatCharCount(extracted.charCount)}）`
      );
    }
  }

  // 初始化 Tab 2：目录页多章节
  if (stored.lastChapterScan) {
    const scan = stored.lastChapterScan;
    catalogMeta = {
      pageUrl: scan.pageUrl || "",
      pageTitle: scan.pageTitle || "合并电子书"
    };
    bookTitleEl.value = catalogMeta.pageTitle;
    const classified = RbitTextExtractor.classifyCatalogLinks(
      scan.links || [],
      catalogMeta.pageUrl
    );
    const hasDetectedChapters = classified.some((c) => c.isChapter);
    onlyChapterCheck.checked = hasDetectedChapters;

    catalogItems = classified.map((c, i) => ({
      id: i + 1,
      url: c.url,
      title: c.title,
      isChapter: c.isChapter,
      sameHost: c.sameHost,
      checked: hasDetectedChapters ? c.isChapter : false,
      status: "wait"
    }));
    rangeEndEl.value = String(Math.max(1, catalogItems.filter((c) => c.isChapter).length || catalogItems.length));
    renderChapterTable();
    if (initTab === "batch") {
      const autoCnt = catalogItems.filter((c) => c.isChapter).length;
      setStatus(
        autoCnt > 0
          ? `已自动识别 ${autoCnt} 个疑似章节链接，核对后点「开始批量抓取」即可合并`
          : `共扫描到 ${catalogItems.length} 个链接，请勾选需要合并抓取的章节`
      );
    }
  }

  switchTab(initTab);
}

init();
