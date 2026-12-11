import SafariServices
import UIKit
import WebKit

/// Thin native iOS `UIViewController` hosting `shared-ui/index.html` inside a
/// strictly RAM-only (`WKWebsiteDataStore.nonPersistent()`) `WKWebView` backed by
/// the linked shared Rust `libemo_mobile_core.a` staticlib.
final class MainViewController: UIViewController, WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandlerWithReply {
    private var webView: WKWebView!
    private var isDarkMode: Bool = false

    private let lightBg = UIColor(red: 0xF6 / 255.0, green: 0xF6 / 255.0, blue: 0xF8 / 255.0, alpha: 1.0)
    private let darkBg = UIColor(red: 0x11 / 255.0, green: 0x1B / 255.0, blue: 0x21 / 255.0, alpha: 1.0)

    override var preferredStatusBarStyle: UIStatusBarStyle {
        isDarkMode ? .lightContent : .darkContent
    }

    override func viewDidLoad() {
        super.viewDidLoad()

        // Verify linked Rust core zero-disk invariant at startup.
        let rustVersion = EmoRustBridge.shared.rustVersion
        let diskBytes = EmoRustBridge.shared.diskBodyBytes
        precondition(diskBytes == 0, "emo-mobile-core zero-disk invariant violated")

        let launchTheme = launchArgumentValue(for: "-emoTheme")
        let initialTheme: String
        if let launchTheme, (launchTheme == "dark" || launchTheme == "light") {
            initialTheme = launchTheme
        } else {
            initialTheme = traitCollection.userInterfaceStyle == .dark ? "dark" : "light"
        }
        isDarkMode = (initialTheme == "dark")
        view.backgroundColor = isDarkMode ? darkBg : lightBg

        let contentController = WKUserContentController()
        contentController.addScriptMessageHandler(self, contentWorld: .page, name: "emoNative")

        let startScript = WKUserScript(
            source: NativeBridgeScript.documentStartSource(
                rustVersion: rustVersion,
                diskBodyBytes: diskBytes,
                initialTheme: initialTheme
            ),
            injectionTime: .atDocumentStart,
            forMainFrameOnly: true
        )
        let endScript = WKUserScript(
            source: NativeBridgeScript.documentEndSource(
                initialTab: launchArgumentValue(for: "-emoTab"),
                autoLanURL: launchArgumentValue(for: "-emoLanUrl")
            ),
            injectionTime: .atDocumentEnd,
            forMainFrameOnly: true
        )
        contentController.addUserScript(startScript)
        contentController.addUserScript(endScript)

        let config = WKWebViewConfiguration()
        // HARD INVARIANT: Strictly RAM-only WebView data store (zero disk cache, zero cookies, zero localStorage on flash).
        config.websiteDataStore = .nonPersistent()
        config.userContentController = contentController
        config.allowsInlineMediaPlayback = true
        config.preferences.javaScriptCanOpenWindowsAutomatically = false

        webView = WKWebView(frame: view.bounds, configuration: config)
        webView.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        webView.navigationDelegate = self
        webView.uiDelegate = self
        webView.isOpaque = false
        webView.backgroundColor = view.backgroundColor
        webView.scrollView.backgroundColor = view.backgroundColor
        webView.scrollView.bounces = false
        webView.scrollView.showsVerticalScrollIndicator = false
        webView.scrollView.showsHorizontalScrollIndicator = false
        webView.scrollView.contentInsetAdjustmentBehavior = .never
        webView.allowsBackForwardNavigationGestures = false
        webView.allowsLinkPreview = false

        view.addSubview(webView)
        loadBundledSharedUI()
    }

    private func loadBundledSharedUI() {
        guard let sharedDir = Bundle.main.url(forResource: "shared-ui", withExtension: nil) else {
            let fallbackHTML = """
            <!doctype html><meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
            <body style="font-family:-apple-system;padding:64px 24px;background:#111417;color:#fff">
            <h2>emo</h2><p>shared-ui bundle missing. Rebuild via scripts/install-ios-device.sh.</p></body>
            """
            webView.loadHTMLString(fallbackHTML, baseURL: nil)
            return
        }
        let indexURL = sharedDir.appendingPathComponent("index.html")
        webView.loadFileURL(indexURL, allowingReadAccessTo: sharedDir)
    }

    // MARK: - WKScriptMessageHandlerWithReply

    func userContentController(
        _ userContentController: WKUserContentController,
        didReceive message: WKScriptMessage,
        replyHandler: @escaping (Any?, String?) -> Void
    ) {
        guard let body = message.body as? [String: Any],
              let action = body["action"] as? String else {
            replyHandler(nil, "invalid bridge payload")
            return
        }

        switch action {
        case "rust_dispatch":
            let requestJson = (body["requestJson"] as? String) ?? "{}"
            EmoRustBridge.shared.dispatchAsync(requestJson) { responseJson in
                DispatchQueue.main.async {
                    replyHandler(responseJson, nil)
                }
            }

        case "scan_qr":
            DispatchQueue.main.async { [weak self] in
                guard let self else {
                    replyHandler(["value": NSNull()], nil)
                    return
                }
                let scanner = QRScannerViewController()
                scanner.modalPresentationStyle = .fullScreen
                scanner.onResult = { scanned in
                    replyHandler(["value": scanned as Any], nil)
                }
                self.present(scanner, animated: true)
            }

        case "lan_connect":
            let urlStr = (body["url"] as? String) ?? ""
            EmoRustBridge.shared.connectLanEndpoint(urlStr) { result in
                DispatchQueue.main.async {
                    replyHandler(result, nil)
                }
            }

        case "lan_probe":
            let candidates = [
                "http://127.0.0.1:4739",
                "http://127.0.0.1:4740",
                "http://localhost:4739"
            ]
            EmoRustBridge.shared.autoProbeLan(candidates: candidates) { result in
                DispatchQueue.main.async {
                    replyHandler(result, nil)
                }
            }

        case "lan_fetch":
            let urlStr = (body["url"] as? String) ?? ""
            let method = (body["method"] as? String) ?? "GET"
            let reqBody = body["body"] as? String
            EmoRustBridge.shared.lanFetch(urlString: urlStr, method: method, body: reqBody) { result in
                DispatchQueue.main.async {
                    replyHandler(result, nil)
                }
            }

        case "get_saved_meta":
            if let meta = KeychainMetadataStore.load() {
                replyHandler([
                    "endpoint": meta.endpoint,
                    "lanUrl": meta.lanUrl as Any,
                    "desktopKeyFingerprint": meta.desktopKeyFingerprint as Any,
                    "pairedAtMs": meta.pairedAtMs
                ], nil)
            } else {
                replyHandler([:], nil)
            }

        case "haptic":
            let style = (body["style"] as? String) ?? "light"
            DispatchQueue.main.async {
                switch style {
                case "success":
                    UINotificationFeedbackGenerator().notificationOccurred(.success)
                case "warning":
                    UINotificationFeedbackGenerator().notificationOccurred(.warning)
                case "medium":
                    UIImpactFeedbackGenerator(style: .medium).impactOccurred()
                default:
                    UIImpactFeedbackGenerator(style: .light).impactOccurred()
                }
                replyHandler(["ok": true], nil)
            }

        case "theme_changed":
            let dark = ((body["theme"] as? String) ?? "light") == "dark"
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.isDarkMode = dark
                let bg = dark ? self.darkBg : self.lightBg
                self.view.backgroundColor = bg
                self.webView.backgroundColor = bg
                self.webView.scrollView.backgroundColor = bg
                self.setNeedsStatusBarAppearanceUpdate()
                replyHandler(["ok": true], nil)
            }

        default:
            replyHandler(nil, "unknown action: \(action)")
        }
    }

    // MARK: - WKNavigationDelegate (Open external http/https links in SFSafariViewController)

    func webView(
        _ webView: WKWebView,
        decidePolicyFor navigationAction: WKNavigationAction,
        decisionHandler: @escaping (WKNavigationActionPolicy) -> Void
    ) {
        guard let url = navigationAction.request.url else {
            decisionHandler(.allow)
            return
        }
        if url.isFileURL {
            decisionHandler(.allow)
            return
        }
        if let scheme = url.scheme?.lowercased(), scheme == "http" || scheme == "https" {
            let safari = SFSafariViewController(url: url)
            safari.preferredControlTintColor = UIColor(red: 0x00 / 255.0, green: 0xA8 / 255.0, blue: 0x84 / 255.0, alpha: 1.0)
            present(safari, animated: true)
            decisionHandler(.cancel)
            return
        }
        decisionHandler(.cancel)
    }

    private func launchArgumentValue(for key: String) -> String? {
        let args = ProcessInfo.processInfo.arguments
        guard let idx = args.firstIndex(of: key), idx + 1 < args.count else { return nil }
        return args[idx + 1]
    }
}
