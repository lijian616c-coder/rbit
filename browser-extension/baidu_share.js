// 注入百度网盘分享页（pan.baidu.com/s/* 与 /share/init*）：
// 在页面右下角提供「用清流下载」按钮，经扩展后台将链接、提取码与 BDCLND 发送到本地 rbit。
(() => {
  if (document.getElementById("rbit-baidu-share-btn")) return;

  function detectPwd() {
    try {
      const u = new URL(location.href);
      const q = (u.searchParams.get("pwd") || "").trim();
      if (/^[a-zA-Z0-9]{4}$/.test(q)) return q;
    } catch {}

    const selectors = [
      "input#accessCode",
      'input[name="accessCode"]',
      'input[placeholder*="提取码"]',
      'input[placeholder*="密码"]'
    ];
    for (const sel of selectors) {
      const el = document.querySelector(sel);
      if (el && typeof el.value === "string") {
        const v = el.value.trim();
        if (/^[a-zA-Z0-9]{4}$/.test(v)) return v;
      }
    }
    return "";
  }

  const wrap = document.createElement("div");
  wrap.id = "rbit-baidu-share-wrap";
  wrap.style.cssText = [
    "position:fixed",
    "right:22px",
    "bottom:24px",
    "z-index:2147483640",
    "font-family:'Microsoft YaHei UI','Segoe UI',sans-serif"
  ].join(";");

  const btn = document.createElement("button");
  btn.id = "rbit-baidu-share-btn";
  btn.type = "button";
  btn.textContent = "用清流下载";
  btn.title = "发送此分享链接到本地清流下载（rbit），一键转存并多线程下载";
  btn.style.cssText = [
    "background:linear-gradient(135deg,#0d9488,#2563eb)",
    "color:#fff",
    "border:none",
    "border-radius:999px",
    "padding:10px 18px",
    "font-size:13px",
    "font-weight:600",
    "cursor:pointer",
    "box-shadow:0 6px 20px rgba(15,23,42,0.32)",
    "transition:transform 0.15s ease,opacity 0.15s ease"
  ].join(";");

  btn.addEventListener("mouseenter", () => {
    btn.style.transform = "translateY(-1px)";
  });
  btn.addEventListener("mouseleave", () => {
    btn.style.transform = "translateY(0)";
  });

  btn.addEventListener("click", async () => {
    btn.disabled = true;
    btn.style.opacity = "0.75";
    btn.textContent = "正在发送到清流下载...";
    try {
      const res = await chrome.runtime.sendMessage({
        type: "BAIDU_SHARE_OPEN",
        url: location.href,
        pwd: detectPwd()
      });
      if (res && res.ok) {
        btn.textContent = "已发送，请查看清流下载 ✓";
      } else {
        btn.textContent = (res && res.message) || "发送失败，请确认清流下载已启动";
      }
    } catch {
      btn.textContent = "连接扩展失败，请刷新页面重试";
    } finally {
      btn.disabled = false;
      btn.style.opacity = "1";
      setTimeout(() => {
        btn.textContent = "用清流下载";
      }, 3200);
    }
  });

  wrap.appendChild(btn);
  document.body.appendChild(wrap);
})();
