// rbit 网页正文提取、编码识别与多章节合并核心模块（兼容浏览器与 Node 测试）
(function (root) {
  "use strict";

  const NOISE_TAGS = new Set([
    "SCRIPT", "STYLE", "NOSCRIPT", "IFRAME", "SVG", "CANVAS",
    "NAV", "ASIDE", "FOOTER", "FORM", "BUTTON", "INPUT",
    "SELECT", "TEXTAREA", "TEMPLATE", "AUDIO", "VIDEO", "SOURCE"
  ]);

  const NEGATIVE_HINT_RE =
    /(?:^|[\s_-])(nav|navbar|header|footer|sidebar|aside|comment|comments|reply|advert|ads|adbox|banner|recommend|related|share|social|menu|breadcrumb|copyright|toolbar|pagination|page-nav|prenext|bottem|bottom|topbar|popup|modal|login|register|search|tags|meta-info|author-card|qrcode|tips|notice)(?:$|[\s_-])/i;

  const POSITIVE_HINT_RE =
    /(?:^|[\s_-])(article|content|chapter|booktext|read-content|post-content|entry-content|markdown-body|richcontent|js_content|showtxt|txtnav|novel|story|main-content|text-body|detail-content)(?:$|[\s_-])/i;

  const HIGH_CONFIDENCE_SELECTORS = [
    "#js_content",
    ".RichContent-inner",
    "#chaptercontent",
    "#BookText",
    "#booktxt",
    "#htmlContent",
    "#content",
    ".read-content",
    ".chapter-content",
    ".txtnav",
    ".showtxt",
    ".markdown-body",
    ".article-content",
    ".post-content",
    ".entry-content",
    "article",
    "main",
    "[role='main']"
  ];

  function cleanZeroWidthAndSpaces(raw) {
    return String(raw || "")
      .replace(/[\u200B-\u200D\uFEFF\u00AD]/g, "")
      .replace(/\u00A0/g, " ")
      .replace(/\r\n?/g, "\n")
      .replace(/[ \t]+\n/g, "\n")
      .replace(/\n{3,}/g, "\n\n")
      .trim();
  }

  function detectCharsetFromBuffer(contentType, uint8) {
    const ct = String(contentType || "").toLowerCase();
    const ctMatch = ct.match(/charset\s*=\s*["']?([a-z0-9_-]+)/i);
    if (ctMatch) return normalizeCharset(ctMatch[1]);

    // 读取前 4 KiB ASCII 检测 <meta charset=...>（解决大量中文小说站 GBK/GB2312 乱码）
    const headLen = Math.min(uint8.length, 4096);
    let ascii = "";
    for (let i = 0; i < headLen; i++) {
      ascii += String.fromCharCode(uint8[i]);
    }
    const meta1 = ascii.match(/<meta[^>]+charset\s*=\s*["']?\s*([a-z0-9_-]+)/i);
    if (meta1) return normalizeCharset(meta1[1]);
    return "utf-8";
  }

  function normalizeCharset(raw) {
    const c = String(raw || "").trim().toLowerCase();
    if (c === "gb2312" || c === "gbk" || c === "gb_2312" || c === "gb18030" || c === "cp936") {
      return "gb18030";
    }
    if (c === "big5" || c === "big5-hkscs") return "big5";
    return "utf-8";
  }

  function decodeHtmlBytes(arrayBuffer, contentType) {
    const u8 = new Uint8Array(arrayBuffer);
    const charset = detectCharsetFromBuffer(contentType, u8);
    try {
      return new TextDecoder(charset, { fatal: false }).decode(u8);
    } catch {
      return new TextDecoder("utf-8", { fatal: false }).decode(u8);
    }
  }

  function cleanTitle(rawTitle) {
    let t = cleanZeroWidthAndSpaces(rawTitle).replace(/\s+/g, " ");
    // 去掉常见的 "文章标题 - 站点名" / "章节名_书名_网站" 后缀（保留正文标题）
    const seps = [" - ", " — ", " | ", " – "];
    for (const sep of seps) {
      const idx = t.indexOf(sep);
      if (idx >= 6 && t.length - idx <= 28) {
        t = t.slice(0, idx).trim();
        break;
      }
    }
    return t || "未命名网页正文";
  }

  function extractTitle(doc) {
    const candidates = [
      doc.querySelector("#activity-name"), // 微信公众号标题
      doc.querySelector(".bookname h1"),
      doc.querySelector("article h1"),
      doc.querySelector("main h1"),
      doc.querySelector("h1")
    ];
    for (const el of candidates) {
      if (el) {
        const txt = cleanZeroWidthAndSpaces(el.textContent || "").replace(/\s+/g, " ");
        if (txt.length >= 2 && txt.length <= 160) {
          return txt;
        }
      }
    }
    const og = doc.querySelector("meta[property='og:title']");
    if (og && og.getAttribute("content")) {
      return cleanTitle(og.getAttribute("content"));
    }
    return cleanTitle(doc.title || "");
  }

  function calcLinkDensity(el) {
    const total = (el.textContent || "").replace(/\s+/g, "").length;
    if (total === 0) return 1.0;
    let linkLen = 0;
    el.querySelectorAll("a").forEach((a) => {
      linkLen += (a.textContent || "").replace(/\s+/g, "").length;
    });
    return linkLen / total;
  }

  function scoreCandidate(el) {
    if (!el || NOISE_TAGS.has(el.tagName)) return -1e9;
    const hint = `${el.id || ""} ${typeof el.className === "string" ? el.className : ""}`;
    const rawText = cleanZeroWidthAndSpaces(el.textContent || "");
    const compactLen = rawText.replace(/\s+/g, "").length;
    if (compactLen < 40) return -1e6;

    const linkDensity = calcLinkDensity(el);
    if (linkDensity > 0.55) return -1e5;

    const pCount = el.querySelectorAll("p").length;
    const brCount = el.querySelectorAll("br").length;
    const punctMatches = rawText.match(/[，。！？；：、,.!?;]/g);
    const punctCount = punctMatches ? punctMatches.length : 0;

    let score = compactLen * (1 - linkDensity * 1.15);
    score += pCount * 45 + Math.min(brCount, 80) * 18 + punctCount * 12;

    if (POSITIVE_HINT_RE.test(hint)) score *= 1.45;
    if (NEGATIVE_HINT_RE.test(hint)) score *= 0.25;
    if (el.tagName === "ARTICLE" || el.tagName === "MAIN") score *= 1.25;

    return score;
  }

  function pickMainContentElement(doc) {
    // 1. 优先命中高置信度正文容器（含微信/知乎/主流小说站/技术博客）
    let bestHigh = null;
    let bestHighScore = -Infinity;
    for (const sel of HIGH_CONFIDENCE_SELECTORS) {
      let matches = [];
      try {
        matches = Array.from(doc.querySelectorAll(sel));
      } catch {
        continue;
      }
      for (const el of matches) {
        const textLen = cleanZeroWidthAndSpaces(el.textContent || "").replace(/\s+/g, "").length;
        const linkDensity = calcLinkDensity(el);
        if (textLen >= 100 && linkDensity < 0.45) {
          const sc = scoreCandidate(el);
          if (sc > bestHighScore) {
            bestHighScore = sc;
            bestHigh = { el, selector: sel };
          }
        }
      }
      if (bestHigh && bestHighScore > 260) {
        return bestHigh;
      }
    }

    // 2. 通用 Readability 密度打分兜底
    let best = null;
    let bestScore = -Infinity;
    const nodes = doc.querySelectorAll("article, main, section, div, td");
    for (const el of nodes) {
      const sc = scoreCandidate(el);
      if (sc > bestScore) {
        bestScore = sc;
        best = el;
      }
    }

    if (best && bestScore > 60) {
      return { el: best, selector: "auto-density" };
    }
    return { el: doc.body || doc.documentElement, selector: "body" };
  }

  function pruneNoiseInClone(rootEl) {
    // 删除脚本、样式、表单、隐藏元素
    rootEl
      .querySelectorAll(
        "script,style,noscript,iframe,svg,canvas,nav,aside,footer,form,button,input,select,textarea,[hidden],[aria-hidden='true']"
      )
      .forEach((n) => n.remove());

    // 删除容器内嵌的广告、评论区、上下章导航、分享栏等噪声节点
    const all = Array.from(rootEl.querySelectorAll("div,section,ul,p,span,table"));
    for (const el of all) {
      if (!el.isConnected) continue;
      const hint = `${el.id || ""} ${typeof el.className === "string" ? el.className : ""}`;
      if (NEGATIVE_HINT_RE.test(hint) && !POSITIVE_HINT_RE.test(hint)) {
        const len = (el.textContent || "").replace(/\s+/g, "").length;
        // 防止误删包裹整篇正文的外层元素，仅移除中小型噪声块或高链接密度块
        if (len < 400 || calcLinkDensity(el) > 0.45) {
          el.remove();
        }
      }
    }
  }

  function resolveUrl(raw, baseUrl) {
    if (!raw) return "";
    try {
      return new URL(raw, baseUrl).href;
    } catch {
      return raw;
    }
  }

  function serializeNode(node, mode, baseUrl) {
    if (!node) return "";
    if (node.nodeType === 3) {
      // Text node
      return (node.nodeValue || "").replace(/[\u200B-\u200D\uFEFF\u00AD]/g, "");
    }
    if (node.nodeType !== 1) return "";

    const tag = node.tagName;
    if (NOISE_TAGS.has(tag)) return "";

    if (tag === "BR") return "\n";
    if (tag === "HR") return mode === "md" ? "\n\n---\n\n" : "\n\n";

    if (tag === "PRE") {
      const codeText = (node.textContent || "").replace(/\r\n?/g, "\n").trimEnd();
      if (!codeText.trim()) return "";
      if (mode === "md") return `\n\n\`\`\`\n${codeText}\n\`\`\`\n\n`;
      return `\n\n${codeText}\n\n`;
    }

    if (tag === "CODE" && node.parentElement && node.parentElement.tagName !== "PRE") {
      const txt = (node.textContent || "").trim();
      if (!txt) return "";
      return mode === "md" ? `\`${txt}\`` : txt;
    }

    let inner = "";
    for (const child of node.childNodes) {
      inner += serializeNode(child, mode, baseUrl);
    }

    if (tag === "A") {
      const text = inner.replace(/\s+/g, " ").trim();
      if (!text) return "";
      if (mode === "md") {
        const href = node.getAttribute("href");
        if (href && !/^(javascript:|#|mailto:)/i.test(href.trim())) {
          const abs = resolveUrl(href.trim(), baseUrl);
          if (abs !== text) return `[${text}](${abs})`;
        }
      }
      return text;
    }

    if (tag === "STRONG" || tag === "B") {
      const t = inner.trim();
      if (!t) return "";
      return mode === "md" ? `**${t}**` : inner;
    }

    if (tag === "EM" || tag === "I") {
      const t = inner.trim();
      if (!t) return "";
      return mode === "md" ? `*${t}*` : inner;
    }

    if (/^H[1-6]$/.test(tag)) {
      const level = parseInt(tag[1], 10);
      const t = inner.replace(/\s+/g, " ").trim();
      if (!t) return "";
      if (mode === "md") return `\n\n${"#".repeat(level)} ${t}\n\n`;
      return `\n\n${t}\n\n`;
    }

    if (tag === "BLOCKQUOTE") {
      const t = cleanZeroWidthAndSpaces(inner);
      if (!t) return "";
      if (mode === "md") {
        const quoted = t
          .split("\n")
          .map((l) => `> ${l}`)
          .join("\n");
        return `\n\n${quoted}\n\n`;
      }
      return `\n\n${t}\n\n`;
    }

    if (tag === "LI") {
      const t = inner.replace(/[ \t]+/g, " ").trim();
      if (!t) return "";
      return mode === "md" ? `\n- ${t}` : `\n• ${t}`;
    }

    if (tag === "P" || tag === "DIV" || tag === "SECTION" || tag === "ARTICLE" || tag === "TR") {
      const t = inner.trim();
      if (!t) return "";
      return `\n\n${t}\n\n`;
    }

    if (tag === "UL" || tag === "OL" || tag === "TABLE") {
      const t = inner.trim();
      return t ? `\n\n${t}\n\n` : "";
    }

    if (tag === "TD" || tag === "TH") {
      return `${inner.trim()}  `;
    }

    return inner;
  }

  function postProcessLines(raw) {
    const lines = cleanZeroWidthAndSpaces(raw).split("\n");
    const out = [];
    let blankRun = 0;
    for (const line of lines) {
      const cleaned = line.replace(/[ \t]+/g, " ").trim();
      if (!cleaned) {
        blankRun++;
        if (blankRun <= 1 && out.length > 0) out.push("");
      } else {
        blankRun = 0;
        out.push(cleaned);
      }
    }
    return out.join("\n").trim();
  }

  function extractArticleFromDocument(doc, pageUrl) {
    const title = extractTitle(doc);
    const picked = pickMainContentElement(doc);
    const clone = picked.el ? picked.el.cloneNode(true) : null;
    if (!clone) {
      return { title, text: "", markdown: "", charCount: 0, selectorUsed: "none" };
    }
    pruneNoiseInClone(clone);

    const text = postProcessLines(serializeNode(clone, "txt", pageUrl || ""));
    const mdBody = postProcessLines(serializeNode(clone, "md", pageUrl || ""));
    const markdown = title ? `# ${title}\n\n${mdBody}` : mdBody;

    return {
      title,
      text,
      markdown,
      charCount: text.replace(/\s+/g, "").length,
      selectorUsed: picked.selector
    };
  }

  /// 跨章节自动识别并剔除重复出现的站点广告/水印行（在 >=40% 章节中完全重复出现的短中行）
  function stripRepeatedBoilerplateLines(chapters) {
    if (!Array.isArray(chapters) || chapters.length < 3) return chapters;

    const lineFreq = new Map();
    const total = chapters.length;
    for (const ch of chapters) {
      const uniq = new Set(
        String(ch.body || "")
          .split("\n")
          .map((l) => l.trim())
          .filter((l) => l.length >= 4 && l.length <= 160)
      );
      for (const l of uniq) {
        lineFreq.set(l, (lineFreq.get(l) || 0) + 1);
      }
    }

    const threshold = Math.max(3, Math.ceil(total * 0.4));
    const noisy = new Set();
    for (const [line, count] of lineFreq.entries()) {
      if (count >= threshold) {
        noisy.add(line);
      }
    }
    if (noisy.size === 0) return chapters;

    return chapters.map((ch) => ({
      ...ch,
      body: String(ch.body || "")
        .split("\n")
        .filter((l) => !noisy.has(l.trim()))
        .join("\n")
        .replace(/\n{3,}/g, "\n\n")
        .trim()
    }));
  }

  function assembleBook({ bookTitle, chapters, format, stripAds, includeToc, sourceUrl }) {
    const isMd = format === "md";
    let list = chapters.map((ch) => ({
      title: cleanZeroWidthAndSpaces(ch.title || "未命名章节").replace(/\s+/g, " "),
      body: isMd ? ch.mdBody || ch.textBody || "" : ch.textBody || ch.mdBody || ""
    }));
    if (stripAds) {
      list = stripRepeatedBoilerplateLines(list);
    }

    const cleanBook = cleanZeroWidthAndSpaces(bookTitle || "合并文档").replace(/\s+/g, " ");
    const parts = [];

    if (isMd) {
      parts.push(`# ${cleanBook}`);
      if (sourceUrl) parts.push(`> 来源：${sourceUrl}  \n> 共 ${list.length} 章`);
      if (includeToc && list.length > 1) {
        const toc = list.map((ch, i) => `${i + 1}. ${ch.title}`).join("\n");
        parts.push(`## 目录\n\n${toc}`);
      }
      for (const ch of list) {
        // 避免正文开头重复出现完全一致的章节标题
        let body = ch.body;
        const firstLine = body.split("\n")[0] || "";
        if (firstLine.replace(/^#+\s*/, "").trim() === ch.title) {
          body = body.slice(firstLine.length).trim();
        }
        parts.push(`## ${ch.title}\n\n${body}`);
      }
      return parts.join("\n\n---\n\n").trim() + "\n";
    } else {
      parts.push(`${cleanBook}\n共 ${list.length} 章`);
      if (sourceUrl) parts.push(`来源：${sourceUrl}`);
      for (const ch of list) {
        let body = ch.body;
        const firstLine = (body.split("\n")[0] || "").trim();
        if (firstLine === ch.title) {
          body = body.slice(firstLine.length).trim();
        }
        parts.push(`${ch.title}\n\n${body}`);
      }
      return parts.join("\n\n\n").trim() + "\n";
    }
  }

  /// 智能识别目录页中哪些链接大概率是章节链接
  function classifyCatalogLinks(rawLinks, pageUrl) {
    let pageHost = "";
    try {
      pageHost = new URL(pageUrl).hostname.toLowerCase();
    } catch {}

    const chapterTextRe =
      /(第\s*[零一二三四五六七八九十百千万两0-9]+\s*[章节话回卷部篇集]|chapter\s*\d+|序章|楔子|引子|尾声|番外|后记|终章|卷[一二三四五六七八九十0-9]+)/i;

    const navJunkRe =
      /^(首页|主页|登录|注册|书架|排行|分类|搜索|我的|上一页|下一页|尾页|返回目录|加入书签|投推荐票|直达底部|报错|求书|联系我们|关于我们|home|login|sign\s*in|next|prev|previous)$/i;

    // 统计各 URL 目录前缀的出现次数，正文目录往往集中在同一个路径前缀下
    const dirCounts = new Map();
    const parsedItems = rawLinks.map((item) => {
      let dirKey = "";
      let sameHost = false;
      try {
        const u = new URL(item.url);
        sameHost = !pageHost || u.hostname.toLowerCase() === pageHost;
        const segs = u.pathname.split("/").filter(Boolean);
        dirKey = segs.length >= 2 ? `/${segs.slice(0, -1).join("/")}/` : "/";
      } catch {}
      if (sameHost && !navJunkRe.test(item.text.trim())) {
        dirCounts.set(dirKey, (dirCounts.get(dirKey) || 0) + 1);
      }
      return { ...item, dirKey, sameHost };
    });

    let dominantDir = "";
    let maxDirCount = 0;
    for (const [k, v] of dirCounts.entries()) {
      if (k !== "/" && v > maxDirCount) {
        maxDirCount = v;
        dominantDir = k;
      }
    }

    return parsedItems.map((it) => {
      const txt = it.text.trim();
      const isJunk = !txt || txt.length > 120 || navJunkRe.test(txt);
      const matchesChapterTitle = chapterTextRe.test(txt);
      const matchesDominantDir =
        Boolean(dominantDir) && maxDirCount >= 5 && it.dirKey === dominantDir;
      const isChapter = !isJunk && it.sameHost && (matchesChapterTitle || matchesDominantDir);
      return {
        url: it.url,
        title: txt || it.url,
        sameHost: it.sameHost,
        isChapter
      };
    });
  }

  const api = {
    cleanZeroWidthAndSpaces,
    detectCharsetFromBuffer,
    decodeHtmlBytes,
    extractArticleFromDocument,
    stripRepeatedBoilerplateLines,
    assembleBook,
    classifyCatalogLinks
  };

  if (typeof module !== "undefined" && module.exports) {
    module.exports = api;
  } else {
    root.RbitTextExtractor = api;
  }
})(typeof globalThis !== "undefined" ? globalThis : self);
