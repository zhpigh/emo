import Foundation

/// Minimal JavaScript injected into `WKWebView` by the thin native iOS shell.
///
/// Design invariants:
/// - Does NOT modify `apps/emo-mobile/shared-ui/index.html`.
/// - Routes ALL `EmoMobileBridge` JSON-RPC calls to Swift -> linked Rust `libemo_mobile_core.a`
///   via `WKScriptMessageHandlerWithReply`.
/// - Adds native iOS polish: 1-tap QR scanner button, direct LAN connect helper, haptics,
///   safe-area / non-zoom input polish, and dynamic iOS status-bar light/dark synchronization.
enum NativeBridgeScript {
    static func documentStartSource(rustVersion: String, diskBodyBytes: UInt64, initialTheme: String) -> String {
        let escapedVer = rustVersion.replacingOccurrences(of: "\"", with: "")
        let theme = (initialTheme == "dark") ? "dark" : "light"
        return """
        (function () {
          "use strict";
          window.__EMO_IOS_NATIVE__ = {
            rustVersion: "\(escapedVer)",
            diskBodyBytes: \(diskBodyBytes),
            initialTheme: "\(theme)"
          };

          function postNative(payload) {
            return window.webkit.messageHandlers.emoNative.postMessage(payload);
          }

          // Wire shared-ui/mobile-bridge.js to linked Rust libemo_mobile_core.a via WKScriptMessageHandlerWithReply.
          window.__TAURI_INTERNALS__ = {
            invoke: function (cmd, args) {
              return postNative({
                action: "rust_dispatch",
                cmd: cmd,
                requestJson: (args && args.requestJson) || "{}"
              });
            }
          };

          // Native iOS helper API exposed strictly for OS hardware / LAN capabilities.
          window.emoIOS = {
            scanQR: function () { return postNative({ action: "scan_qr" }); },
            lanConnect: function (url) { return postNative({ action: "lan_connect", url: String(url || "") }); },
            lanProbe: function () { return postNative({ action: "lan_probe" }); },
            lanFetch: function (opts) {
              return postNative({
                action: "lan_fetch",
                url: String((opts && opts.url) || ""),
                method: String((opts && opts.method) || "GET"),
                body: opts && opts.body ? String(opts.body) : null
              });
            },
            haptic: function (style) { return postNative({ action: "haptic", style: String(style || "light") }); },
            setTheme: function (t) { return postNative({ action: "theme_changed", theme: String(t || "light") }); },
            getSavedMeta: function () { return postNative({ action: "get_saved_meta" }); }
          };
        })();
        """
    }

    static func documentEndSource(initialTab: String?, autoLanURL: String?) -> String {
        let tabJS = initialTab.map { "\"\($0.replacingOccurrences(of: "\"", with: ""))\"" } ?? "null"
        let lanJS = autoLanURL.map { "\"\($0.replacingOccurrences(of: "\"", with: ""))\"" } ?? "null"
        return """
        (function () {
          "use strict";
          var info = window.__EMO_IOS_NATIVE__ || { rustVersion: "0.3.0", diskBodyBytes: 0, initialTheme: "light" };

          // Apply initial iOS appearance theme before first interaction.
          if (info.initialTheme === "dark") {
            document.documentElement.dataset.theme = "dark";
          }

          // Upgrade EmoMobileBridge runtimeInfo so header reflects real linked Rust FFI core without truncating on 390pt width.
          if (window.EmoMobileBridge) {
            window.EmoMobileBridge.detectRuntime = function () { return "ios-rust-ffi"; };
            window.EmoMobileBridge.runtimeInfo = function () {
              return {
                platform: "Rust",
                zeroDiskBody: info.diskBodyBytes === 0
              };
            };
          }

          // Inject subtle Apple iOS native CSS polish (topbar single-line fit, explicit CJK font fallback, dark badges, non-zoom inputs).
          var style = document.createElement("style");
          style.textContent = [
            ":root { --font-sans: -apple-system, 'PingFang SC', 'Hiragino Sans GB', 'Hiragino Sans', sans-serif; }",
            "body, .topbar, .tabbar, .pill-row, .roster-row { -webkit-user-select: none; -webkit-touch-callout: none; }",
            ".msg-bubble, .draft-box, .mono-hash, input, textarea { -webkit-user-select: text; }",
            ".topbar { gap: 6px; padding: 0 12px; }",
            ".topbar-left { min-width: 0; flex: 1; gap: 8px; }",
            ".topbar-left > div:last-child { min-width: 0; overflow: hidden; }",
            ".topbar .topbar-sub { font-size: 10.5px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }",
            ".topbar-actions { gap: 5px; flex-shrink: 0; }",
            ".e2ee-pill { max-width: 126px; padding: 0 8px; font-size: 11px; }",
            ".icon-btn { padding: 0 9px; }",
            ".toast { white-space: nowrap; max-width: calc(100vw - 32px); overflow: hidden; text-overflow: ellipsis; }",
            ":root[data-theme='dark'] .badge.ch-feishu { background: rgba(51, 112, 255, 0.22); color: #7db0ff; }",
            ":root[data-theme='dark'] .badge.ch-wecom { background: rgba(43, 123, 251, 0.22); color: #7db4ff; }",
            ":root[data-theme='dark'] .badge.ch-wechat { background: rgba(7, 193, 96, 0.20); color: #4ade80; }",
            ":root[data-theme='dark'] .badge.ch-dingtalk { background: rgba(0, 137, 255, 0.22); color: #60a5fa; }",
            "input, textarea { font-size: 16px !important; }",
            ".ios-qr-btn { width: 32px; padding: 0; justify-content: center; }",
            ".ios-qr-primary { display: inline-flex; align-items: center; justify-content: center; gap: 7px; }",
            ".ios-lan-row { display: flex; gap: 8px; margin-top: 8px; }",
            ".ios-lan-input { flex: 1; height: 40px; border-radius: 10px; border: 1px solid var(--hairline); background: var(--bg-pill); color: var(--text); padding: 0 12px; font-family: var(--font-mono); font-size: 13px !important; outline: none; }",
            ".ios-lan-input:focus { border-color: var(--accent); background: var(--bg-surface); }",
            ".ios-rust-badge { display: inline-flex; align-items: center; gap: 5px; margin-top: 8px; padding: 3px 8px; border-radius: 999px; font-size: 11px; font-weight: 600; background: var(--bg-pill-active); color: var(--pill-active-text); border: 1px solid var(--pill-active-border); }"
          ].join("\\n");
          document.head.appendChild(style);

          // Sync light/dark theme mutations back to native UIViewController status bar.
          function notifyTheme() {
            var t = document.documentElement.dataset.theme === "dark" ? "dark" : "light";
            window.emoIOS && window.emoIOS.setTheme(t);
          }
          var obs = new MutationObserver(notifyTheme);
          obs.observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
          notifyTheme();

          function showToast(msg) {
            var el = document.getElementById("toast");
            if (!el) return;
            el.textContent = msg;
            el.classList.add("show");
            clearTimeout(window.__emoIosToastTimer);
            window.__emoIosToastTimer = setTimeout(function () { el.classList.remove("show"); }, 2600);
          }

          function switchTab(name) {
            var btn = document.querySelector('.tab-btn[data-tab="' + name + '"]');
            if (btn) btn.click();
          }

          async function triggerQRScan() {
            if (!window.emoIOS) return;
            window.emoIOS.haptic("light");
            try {
              var res = await window.emoIOS.scanQR();
              if (!res || !res.value) return;
              var scanned = String(res.value).trim();
              if (scanned.indexOf("emo-pair://") === 0) {
                switchTab("security");
                var input = document.getElementById("pairUriInput");
                if (input) input.value = scanned;
                var handBtn = document.getElementById("btnHandshake");
                if (handBtn) {
                  handBtn.click();
                }
              } else if (scanned.indexOf("http://") === 0 || scanned.indexOf("https://") === 0) {
                var lanInput = document.getElementById("iosLanUrlInput");
                if (lanInput) lanInput.value = scanned;
                await runLanConnect(scanned);
              }
            } catch (err) {
              showToast((err && err.message) || "扫码失败");
            }
          }

          async function runLanConnect(url) {
            if (!window.emoIOS) return;
            var target = String(url || "").trim();
            if (!target) {
              showToast("请输入局域网桌面端地址");
              return;
            }
            window.emoIOS.haptic("light");
            var resBox = document.getElementById("iosLanStatus");
            if (resBox) resBox.textContent = "正在连接 " + target + " …";
            try {
              var r = await window.emoIOS.lanConnect(target);
              if (r && r.ok) {
                window.emoIOS.haptic("success");
                if (resBox) {
                  resBox.textContent = "已连接 " + r.endpoint + " · 会话 " + (r.applied_roster || 0) + " · 消息 " + (r.applied_messages || 0) + " · 落盘 " + (r.disk_body_bytes || 0) + " B";
                }
                showToast("已连接桌面端 (" + (r.applied_roster || 0) + " 个会话)");
                // Trigger shared-ui refresh by switching to chats tab and clicking active filter pill
                var activePill = document.querySelector("#filterPills .pill.active");
                var chatsBtn = document.querySelector('.tab-btn[data-tab="chats"]');
                if (chatsBtn) chatsBtn.click();
                var search = document.getElementById("searchInput");
                if (search) search.dispatchEvent(new Event("input"));
                // Also force full state_snapshot refresh via theme-neutral pill/click or reload snapshot
                if (window.EmoMobileBridge) {
                  var snap = await window.EmoMobileBridge.stateSnapshot(null);
                  var dot = document.getElementById("pairDot");
                  var pill = document.getElementById("e2eeStatusPill");
                  var txt = document.getElementById("e2eeStatusText");
                  if (pill && snap && snap.paired) {
                    pill.className = "e2ee-pill connected";
                    if (dot) dot.className = "status-dot connected";
                    if (txt) txt.textContent = "端到端加密已连接";
                  }
                  var rl = document.getElementById("runtimeLabel");
                  if (rl) rl.textContent = "Rust · 0 B disk";
                  var sr = document.getElementById("statRoster");
                  var sm = document.getElementById("statLiveMsgs");
                  var sa = document.getElementById("statApprovals");
                  var ab = document.getElementById("approvalTabBadge");
                  if (snap && snap.stats) {
                    if (sr) sr.textContent = String(snap.stats.roster_count);
                    if (sm) sm.textContent = String(snap.stats.live_message_count);
                    if (sa) sa.textContent = String(snap.stats.pending_approval_count);
                    if (ab) {
                      ab.textContent = String(snap.stats.pending_approval_count);
                      ab.classList.toggle("show", snap.stats.pending_approval_count > 0);
                    }
                  }
                }
                if (activePill) activePill.click();
              } else {
                window.emoIOS.haptic("warning");
                var msg = (r && r.error) || "连接失败";
                if (resBox) resBox.textContent = msg;
                showToast(msg);
              }
            } catch (err) {
              var em = (err && err.message) || "连接异常";
              if (resBox) resBox.textContent = em;
              showToast(em);
            }
          }

          // 1. Add compact QR scan button to topbar actions
          var topActions = document.querySelector(".topbar-actions");
          if (topActions && !document.getElementById("iosTopScanBtn")) {
            var scanBtn = document.createElement("button");
            scanBtn.id = "iosTopScanBtn";
            scanBtn.type = "button";
            scanBtn.className = "icon-btn ios-qr-btn";
            scanBtn.title = "扫码配对";
            scanBtn.setAttribute("aria-label", "扫码配对");
            scanBtn.innerHTML = '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7V5a2 2 0 0 1 2-2h2"/><path d="M17 3h2a2 2 0 0 1 2 2v2"/><path d="M21 17v2a2 2 0 0 1-2 2h-2"/><path d="M7 21H5a2 2 0 0 1-2-2v-2"/><rect x="7" y="7" width="4" height="4"/><rect x="13" y="7" width="4" height="4"/><rect x="7" y="13" width="4" height="4"/><path d="M13 13h4v4h-4z"/></svg>';
            scanBtn.addEventListener("click", triggerQRScan);
            topActions.insertBefore(scanBtn, topActions.firstChild);
          }

          // 2. Enhance Pair tab with native QR Scan button, Rust core badge, and LAN quick-connect card
          var secScroll = document.querySelector("#tab-security .security-scroll");
          var firstCard = secScroll ? secScroll.querySelector(".card") : null;
          if (firstCard && !document.getElementById("iosScanQrBtn")) {
            var badge = document.createElement("div");
            badge.className = "ios-rust-badge";
            badge.textContent = "Rust FFI Core v" + info.rustVersion + " · 0 B Disk Body";
            var sub = firstCard.querySelector(".topbar-sub");
            if (sub) sub.insertAdjacentElement("afterend", badge);

            var qrRow = document.createElement("div");
            qrRow.className = "btn-row";
            qrRow.style.marginTop = "12px";
            var qrBtn = document.createElement("button");
            qrBtn.id = "iosScanQrBtn";
            qrBtn.type = "button";
            qrBtn.className = "btn btn-primary ios-qr-primary";
            qrBtn.innerHTML = '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"><path d="M3 7V5a2 2 0 0 1 2-2h2"/><path d="M17 3h2a2 2 0 0 1 2 2v2"/><path d="M21 17v2a2 2 0 0 1-2 2h-2"/><path d="M7 21H5a2 2 0 0 1-2-2v-2"/><rect x="7" y="7" width="4" height="4"/><rect x="13" y="13" width="4" height="4"/></svg><span>扫码配对 · Scan QR</span>';
            qrBtn.addEventListener("click", triggerQRScan);
            qrRow.appendChild(qrBtn);

            var fieldLbl = firstCard.querySelector(".field-label");
            if (fieldLbl) {
              firstCard.insertBefore(qrRow, fieldLbl);
            } else {
              firstCard.appendChild(qrRow);
            }
          }

          if (secScroll && !document.getElementById("iosLanCard")) {
            var lanCard = document.createElement("div");
            lanCard.id = "iosLanCard";
            lanCard.className = "card";
            lanCard.innerHTML =
              '<div class="row-title">局域网直连 (LAN Desktop)</div>' +
              '<div class="topbar-sub" style="margin-top:4px;">直接连接同一局域网内运行的 Mac emo 桌面端，原生 URLSession 无 CORS 限制、消息正文仅存内存。</div>' +
              '<div class="ios-lan-row"><input id="iosLanUrlInput" class="ios-lan-input" type="url" autocomplete="off" autocorrect="off" autocapitalize="off" spellcheck="false" placeholder="http://192.168.1.10:4739" /></div>' +
              '<div class="btn-row">' +
                '<button id="iosLanProbeBtn" class="btn btn-secondary" type="button">自动探测</button>' +
                '<button id="iosLanConnectBtn" class="btn btn-primary" type="button">一键连接</button>' +
              '</div>' +
              '<div id="iosLanStatus" class="mono-hash" style="margin-top:10px;"></div>';
            secScroll.insertBefore(lanCard, firstCard ? firstCard.nextSibling : null);

            var lanInput = document.getElementById("iosLanUrlInput");
            document.getElementById("iosLanConnectBtn").addEventListener("click", function () {
              runLanConnect(lanInput.value);
            });
            document.getElementById("iosLanProbeBtn").addEventListener("click", async function () {
              window.emoIOS.haptic("light");
              var st = document.getElementById("iosLanStatus");
              if (st) st.textContent = "正在探测局域网 emo 桌面端…";
              var r = await window.emoIOS.lanProbe();
              if (r && r.ok) {
                if (lanInput && r.endpoint) lanInput.value = r.endpoint;
                await runLanConnect(r.endpoint);
              } else {
                var msg = (r && r.error) || "未探测到桌面端";
                if (st) st.textContent = msg;
                showToast(msg);
              }
            });

            // Pre-fill saved non-secret LAN endpoint from Keychain if present.
            if (window.emoIOS) {
              window.emoIOS.getSavedMeta().then(function (meta) {
                if (meta && meta.lanUrl && lanInput && !lanInput.value) {
                  lanInput.value = meta.lanUrl;
                }
              }).catch(function () {});
            }
          }

          // 3. Subtle native haptics on tab switches, filter pills, and approvals.
          document.querySelectorAll(".tab-btn, #filterPills .pill, #sheetApprove, #sheetReject, #btnHandshake").forEach(function (el) {
            el.addEventListener("click", function () {
              window.emoIOS && window.emoIOS.haptic("light");
            });
          });

          // Ensure runtimeLabel immediately reflects Rust FFI core without truncating on 390pt width.
          var rlEl = document.getElementById("runtimeLabel");
          if (rlEl) rlEl.textContent = "Rust · 0 B disk";

          // Optional launch arguments for deterministic Simulator verification.
          var initialTab = \(tabJS);
          var autoLan = \(lanJS);
          if (autoLan) {
            setTimeout(function () {
              var inp = document.getElementById("iosLanUrlInput");
              if (inp) inp.value = autoLan;
              runLanConnect(autoLan).then(function () {
                if (initialTab) switchTab(initialTab);
              });
            }, 250);
          } else if (initialTab) {
            setTimeout(function () { switchTab(initialTab); }, 120);
          }
        })();
        """
    }
}
