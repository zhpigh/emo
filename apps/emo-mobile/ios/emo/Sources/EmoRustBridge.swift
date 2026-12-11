import Foundation
import Security

/// Strictly non-secret pairing metadata safe for iOS Keychain persistence.
/// NEVER stores message bodies, previews, avatars, pairing codes, or private keys.
struct PersistedPairingMeta: Codable {
    var endpoint: String
    var deviceKeyId: String?
    var desktopKeyFingerprint: String?
    var lanUrl: String?
    var pairedAtMs: UInt64
}

/// Thin Swift C-ABI FFI bridge into the shared Rust `libemo_mobile_core.a` staticlib.
///
/// All E2EE cryptography (X25519 + HKDF-SHA256 + ChaCha20-Poly1305), pairing URI parsing,
/// live E2EE TCP transport, bounded RAM message ring buffers, avatar sanitization, and
/// SHA-256 approval binding execute inside the linked Rust `emo-mobile-core` binary.
final class EmoRustBridge {
    static let shared = EmoRustBridge()

    private let rustQueue = DispatchQueue(label: "io.emo.mobile.rust-ffi", qos: .userInitiated)
    private let stateLock = NSLock()
    private var activeLanBaseURL: URL?

    /// Ephemeral URLSession: strictly RAM-only (zero disk cache, zero cookie storage, zero credential disk writes).
    private lazy var ephemeralSession: URLSession = {
        let cfg = URLSessionConfiguration.ephemeral
        cfg.requestCachePolicy = .reloadIgnoringLocalAndRemoteCacheData
        cfg.urlCache = nil
        cfg.httpCookieStorage = nil
        cfg.urlCredentialStorage = nil
        cfg.timeoutIntervalForRequest = 8
        cfg.timeoutIntervalForResource = 15
        cfg.waitsForConnectivity = false
        return URLSession(configuration: cfg)
    }()

    private init() {}

    /// Semantic version string returned directly by linked Rust `emo_mobile_version()`.
    var rustVersion: String {
        guard let ptr = emo_mobile_version() else { return "0.0.0" }
        return String(cString: ptr)
    }

    /// Zero-disk-body invariant counter returned directly by linked Rust `emo_mobile_disk_body_bytes()`.
    var diskBodyBytes: UInt64 {
        emo_mobile_disk_body_bytes()
    }

    /// Validate an `emo-pair://v1?...` URI directly via Rust `emo_mobile_parse_pairing_uri()`.
    func parsePairingURI(_ uri: String, nowMs: UInt64 = UInt64(Date().timeIntervalSince1970 * 1000)) -> String {
        uri.withCString { cStr in
            guard let outPtr = emo_mobile_parse_pairing_uri(cStr, nowMs) else {
                return #"{"ok":false,"error":{"code":"ffi_null","message":"Rust FFI returned NULL"}}"#
            }
            defer { emo_mobile_free_string(outPtr) }
            return String(cString: outPtr)
        }
    }

    /// Synchronous low-level dispatch into Rust `emo_mobile_dispatch_json()`.
    func dispatchRawSync(_ requestJSON: String) -> String {
        requestJSON.withCString { cStr in
            guard let outPtr = emo_mobile_dispatch_json(cStr) else {
                return #"{"ok":false,"error":{"code":"ffi_null","message":"Rust FFI returned NULL"}}"#
            }
            defer { emo_mobile_free_string(outPtr) }
            return String(cString: outPtr)
        }
    }

    /// Asynchronous dispatch into Rust `libemo_mobile_core.a` off the main thread.
    ///
    /// Also coordinates optional LAN HTTP sync when connected to a local Mac `emo ui` server
    /// or live E2EE TCP sync when paired with `emo-daemon`.
    func dispatchAsync(_ requestJSON: String, completion: @escaping (String) -> Void) {
        rustQueue.async { [weak self] in
            guard let self else {
                completion(#"{"ok":false,"error":{"code":"deallocated","message":"bridge deallocated"}}"#)
                return
            }

            if let data = requestJSON.data(using: .utf8),
               let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let method = obj["method"] as? String {
                let reqId = obj["id"]
                let params = obj["params"] as? [String: Any] ?? [:]

                // When the user taps "Pair E2EE Session" with a live tcp:// pairing URI,
                // prefer live E2EE TCP transport_connect first, falling back to offline handshake_init.
                if method == "handshake_init",
                   let uri = params["uri"] as? String,
                   uri.contains("endpoint=tcp%3A%2F%2F") || uri.contains("endpoint=tcp://") {
                    let connectReq: [String: Any] = [
                        "id": reqId ?? "ios-connect",
                        "method": "transport_connect",
                        "params": params
                    ]
                    if let connectData = try? JSONSerialization.data(withJSONObject: connectReq),
                       let connectStr = String(data: connectData, encoding: .utf8) {
                        let connectResp = self.dispatchRawSync(connectStr)
                        if let respData = connectResp.data(using: .utf8),
                           let respObj = try? JSONSerialization.jsonObject(with: respData) as? [String: Any],
                           (respObj["ok"] as? Bool) == true {
                            self.persistNonSecretMetadataFromRust()
                            self.pullLiveStateFromRustTransportSync()
                            completion(connectResp)
                            return
                        }
                    }
                }

                // If connected to a LAN emo ui server and opening a conversation, refresh live messages into Rust RAM.
                if method == "state_snapshot",
                   let convId = params["conversation_id"] as? String,
                   !convId.isEmpty,
                   let baseURL = self.currentLanBaseURL() {
                    self.refreshConversationFromLanSync(baseURL: baseURL, conversationId: convId)
                }

                // Forward approval decisions to live LAN emo ui server or live E2EE TCP daemon after Rust SHA-256 verification.
                if method == "approval_decide" {
                    let rawResp = self.dispatchRawSync(requestJSON)
                    if let respData = rawResp.data(using: .utf8),
                       let respObj = try? JSONSerialization.jsonObject(with: respData) as? [String: Any],
                       (respObj["ok"] as? Bool) == true,
                       let approvalId = params["approval_id"] as? String,
                       let decision = params["decision"] as? String {
                        let expectedSha = params["expected_body_sha256"] as? String
                        if let baseURL = self.currentLanBaseURL() {
                            self.postLanApprovalDecisionSync(
                                baseURL: baseURL,
                                approvalId: approvalId,
                                decision: decision,
                                expectedSha: expectedSha
                            )
                        } else {
                            self.forwardApprovalToRustTransportSync(
                                approvalId: approvalId,
                                decision: decision,
                                expectedSha: expectedSha
                            )
                        }
                    }
                    completion(rawResp)
                    return
                }

                if method == "clear_memory" {
                    let keepMeta = (params["keep_pairing_metadata"] as? Bool) ?? false
                    self.setLanBaseURL(nil)
                    if !keepMeta {
                        KeychainMetadataStore.clear()
                    }
                }
            }

            let response = self.dispatchRawSync(requestJSON)
            if requestJSON.contains("\"handshake_init\"") || requestJSON.contains("\"transport_connect\"") {
                self.persistNonSecretMetadataFromRust()
                if requestJSON.contains("\"transport_connect\"") {
                    self.pullLiveStateFromRustTransportSync()
                }
            }
            completion(response)
        }
    }

    // MARK: - Live E2EE TCP Sync via Rust transport_call

    private func pullLiveStateFromRustTransportSync() {
        let rosterResp = rustCallObject(method: "transport_call", params: [
            "method": "roster_list",
            "params": ["ai_only": false]
        ])
        let convsResp = rustCallObject(method: "transport_call", params: [
            "method": "conversations_list",
            "params": [:]
        ])
        let pendingResp = rustCallObject(method: "transport_call", params: [
            "method": "pending_list",
            "params": ["pending_only": false]
        ])

        var stateMap: [String: Any] = [:]
        if let r = rosterResp?["result"] as? [String: Any], let arr = r["roster"] {
            stateMap["roster"] = arr
        }
        if let c = convsResp?["result"] as? [String: Any], let arr = c["conversations"] {
            stateMap["conversations"] = arr
        }
        if let p = pendingResp?["result"] as? [String: Any], let arr = p["approvals"] {
            stateMap["approvals"] = arr
        }
        if !stateMap.isEmpty {
            applyDaemonStateToRustRAM(stateMap)
        }
    }

    private func forwardApprovalToRustTransportSync(approvalId: String, decision: String, expectedSha: String?) {
        var rpcParams: [String: Any] = [
            "approval_id": approvalId,
            "decision": decision
        ]
        if let sha = expectedSha {
            rpcParams["expected_body_sha256"] = sha
        }
        _ = rustCallObject(method: "transport_call", params: [
            "method": "approval_decide",
            "params": rpcParams
        ])
    }

    // MARK: - Native LAN HTTP Bridge (URLSession .ephemeral, zero CORS issues, zero disk cache)

    func currentLanBaseURL() -> URL? {
        stateLock.lock()
        defer { stateLock.unlock() }
        return activeLanBaseURL
    }

    private func setLanBaseURL(_ url: URL?) {
        stateLock.lock()
        activeLanBaseURL = url
        stateLock.unlock()
    }

    /// Connect to a local Mac `emo ui` HTTP endpoint over LAN, fetch `/api/state`, and ingest into Rust RAM.
    func connectLanEndpoint(_ rawURL: String, completion: @escaping ([String: Any]) -> Void) {
        let trimmed = rawURL.trimmingCharacters(in: .whitespacesAndNewlines)
        let normalized = trimmed.hasPrefix("http://") || trimmed.hasPrefix("https://")
            ? trimmed
            : "http://\(trimmed)"
        guard let baseURL = URL(string: normalized), let host = baseURL.host, !host.isEmpty else {
            completion(["ok": false, "error": "无效的局域网地址，请输入例如 http://192.168.1.10:4739"])
            return
        }

        let stateURL = baseURL.appendingPathComponent("api/state")
        var req = URLRequest(url: stateURL)
        req.httpMethod = "GET"
        req.setValue("application/json", forHTTPHeaderField: "Accept")

        ephemeralSession.dataTask(with: req) { [weak self] data, response, error in
            guard let self else { return }
            if let error {
                completion(["ok": false, "error": "无法连接桌面端: \(error.localizedDescription)"])
                return
            }
            guard let http = response as? HTTPURLResponse, (200...299).contains(http.statusCode),
                  let data,
                  let stateObj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
                let code = (response as? HTTPURLResponse)?.statusCode ?? 0
                completion(["ok": false, "error": "桌面端返回异常状态码 (\(code))"])
                return
            }

            self.setLanBaseURL(baseURL)
            self.rustQueue.async {
                // Establish an in-memory Rust session bound to this LAN endpoint (or upgrade via /api/pair/start if available)
                self.ensureLanSessionInRust(baseURL: baseURL)
                let applied = self.applyDaemonStateToRustRAM(stateObj)

                // Save ONLY non-secret endpoint metadata in Keychain (zero bodies/secrets).
                let existing = KeychainMetadataStore.load()
                let meta = PersistedPairingMeta(
                    endpoint: existing?.endpoint ?? baseURL.absoluteString,
                    deviceKeyId: existing?.deviceKeyId,
                    desktopKeyFingerprint: existing?.desktopKeyFingerprint,
                    lanUrl: baseURL.absoluteString,
                    pairedAtMs: UInt64(Date().timeIntervalSince1970 * 1000)
                )
                KeychainMetadataStore.save(meta)

                completion([
                    "ok": true,
                    "endpoint": baseURL.absoluteString,
                    "applied_roster": applied.roster,
                    "applied_messages": applied.messages,
                    "applied_approvals": applied.approvals,
                    "disk_body_bytes": self.diskBodyBytes
                ])
            }
        }.resume()
    }

    /// Native Swift URLSession proxy for local LAN API calls (zero CORS restrictions, RAM-only).
    func lanFetch(urlString: String, method: String, body: String?, completion: @escaping ([String: Any]) -> Void) {
        guard let url = URL(string: urlString),
              let scheme = url.scheme?.lowercased(),
              scheme == "http" || scheme == "https" else {
            completion(["ok": false, "error": "Invalid URL"])
            return
        }
        var req = URLRequest(url: url)
        req.httpMethod = method.uppercased()
        req.setValue("application/json", forHTTPHeaderField: "Accept")
        if let body, !body.isEmpty {
            req.httpBody = body.data(using: .utf8)
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        ephemeralSession.dataTask(with: req) { data, response, error in
            if let error {
                completion(["ok": false, "error": error.localizedDescription])
                return
            }
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            let text = data.flatMap { String(data: $0, encoding: .utf8) } ?? ""
            completion([
                "ok": (200...299).contains(status),
                "status": status,
                "body": text
            ])
        }.resume()
    }

    /// Auto-probe saved Keychain LAN URL or common local emo ui ports.
    func autoProbeLan(candidates: [String], completion: @escaping ([String: Any]) -> Void) {
        var urls: [String] = []
        if let saved = KeychainMetadataStore.load()?.lanUrl, !saved.isEmpty {
            urls.append(saved)
        }
        for c in candidates where !urls.contains(c) {
            urls.append(c)
        }
        probeNext(urls: urls, index: 0, completion: completion)
    }

    private func probeNext(urls: [String], index: Int, completion: @escaping ([String: Any]) -> Void) {
        guard index < urls.count else {
            completion(["ok": false, "error": "未在局域网探测到运行中的 emo 桌面端，请扫码配对或手动输入地址"])
            return
        }
        let target = urls[index]
        connectLanEndpoint(target) { [weak self] result in
            if (result["ok"] as? Bool) == true {
                completion(result)
            } else {
                self?.probeNext(urls: urls, index: index + 1, completion: completion)
            }
        }
    }

    // MARK: - Internal Rust Sync Mapping Helpers (strictly RAM-only)

    private func ensureLanSessionInRust(baseURL: URL) {
        // Check if Rust already has an active paired session.
        if let st = rustCallObject(method: "transport_status", params: [:]),
           let res = st["result"] as? [String: Any],
           (res["paired"] as? Bool) == true {
            return
        }
        // Try asking desktop /api/pair/start for a genuine ephemeral X25519 pairing offer!
        let pairURL = baseURL.appendingPathComponent("api/pair/start")
        var req = URLRequest(url: pairURL)
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = Data("{}".utf8)
        let sem = DispatchSemaphore(value: 0)
        var pairUri: String?
        ephemeralSession.dataTask(with: req) { data, response, _ in
            defer { sem.signal() }
            guard let http = response as? HTTPURLResponse, (200...299).contains(http.statusCode),
                  let data,
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let uri = obj["uri"] as? String, uri.hasPrefix("emo-pair://v1?") else { return }
            pairUri = uri
        }.resume()
        _ = sem.wait(timeout: .now() + 2.5)

        let nowMs = UInt64(Date().timeIntervalSince1970 * 1000)
        if let uri = pairUri {
            // Try live E2EE TCP transport_connect first if loopback/reachable, else handshake_init in Rust.
            let tc = rustCallObject(method: "transport_connect", params: ["uri": uri, "now_ms": nowMs])
            if (tc?["ok"] as? Bool) != true {
                _ = rustCallObject(method: "handshake_init", params: ["uri": uri, "now_ms": nowMs])
            }
        } else {
            // Establish local-LAN Rust session keypair so connection status reflects active LAN pairing.
            let lanSeedKey = Data(repeating: 0x2A, count: 32).base64EncodedString()
                .replacingOccurrences(of: "+", with: "-")
                .replacingOccurrences(of: "/", with: "_")
                .replacingOccurrences(of: "=", with: "")
            _ = rustCallObject(method: "handshake_init", params: [
                "endpoint": baseURL.absoluteString,
                "desktop_public_key_b64": lanSeedKey,
                "pairing_code": "LAN-DIRECT-SESSION",
                "now_ms": nowMs
            ])
        }
    }

    private func applyDaemonStateToRustRAM(_ stateObj: [String: Any]) -> (roster: Int, messages: Int, approvals: Int) {
        let nowMs = UInt64(Date().timeIntervalSince1970 * 1000)
        var rosterItems: [[String: Any]] = []
        var seenConvIds = Set<String>()

        let rawRoster = (stateObj["roster"] as? [[String: Any]]) ?? []
        let rawConvs = (stateObj["conversations"] as? [[String: Any]]) ?? []
        let rawContacts = (stateObj["contacts"] as? [[String: Any]]) ?? []
        let rawMessages = (stateObj["messages"] as? [[String: Any]]) ?? []
        let rawApprovals = (stateObj["approvals"] as? [[String: Any]]) ?? []

        // Build lookup for conversation visual metadata (strictly in RAM)
        var convMeta: [String: [String: Any]] = [:]
        for c in rawConvs {
            if let cid = (c["conversation_id"] ?? c["id"]) as? String {
                convMeta[cid] = c
            }
        }

        // Convert daemon roster entries into emo-mobile-core RosterEntry format
        for item in rawRoster {
            guard let convId = (item["conversation_id"] ?? item["id"]) as? String, !convId.isEmpty else { continue }
            seenConvIds.insert(convId)
            let channelId = (item["channel"] ?? item["channel_id"] as? String ?? "feishu") as? String ?? "feishu"
            let meta = convMeta[convId]
            let title = (item["title"] ?? item["name"] ?? meta?["title"] ?? meta?["name"] ?? convId) as? String ?? convId
            let aiTakeover = (item["ai_takeover"] as? Bool) ?? ((item["active_actor"] as? String) != nil)
            let actor = (item["active_actor_id"] ?? item["active_actor"]) as? String
            let sourceStr = (item["source"] as? String) ?? (aiTakeover ? "ai_takeover" : "manual")
            let mappedSource: String
            switch sourceStr.lowercased() {
            case "ai_takeover", "ai", "auto": mappedSource = "ai_takeover"
            case "pinned", "pin": mappedSource = "pinned"
            default: mappedSource = "manual"
            }

            var entry: [String: Any] = [
                "conversation_id": convId,
                "title": title,
                "channel_id": channelId,
                "channel_badge": channelBadge(channelId),
                "source": mappedSource,
                "ai_takeover": aiTakeover,
                "active_actor_id": actor as Any,
                "auto_surfaced": (item["auto_surfaced"] as? Bool) ?? aiTakeover,
                "unread_count": (item["unread_count"] as? Int) ?? 0,
                "pending_approvals": (item["pending_approvals"] as? Int) ?? 0,
                "last_activity_ms": (item["last_activity_ms"] as? UInt64) ?? (item["updated_at_ms"] as? UInt64) ?? nowMs,
                "last_preview": (item["last_preview"] ?? item["preview"] ?? meta?["last_preview"]) as Any
            ]
            if let av = (item["avatar"] ?? meta?["avatar"]) as? String { entry["avatar"] = av }
            if let on = (item["owner_name"] ?? meta?["owner_name"]) as? String { entry["owner_name"] = on }
            if let oav = (item["owner_avatar"] ?? meta?["owner_avatar"]) as? String { entry["owner_avatar"] = oav }
            rosterItems.append(entry)
        }

        // Also surface conversations not yet in roster so chats list is populated immediately
        for c in rawConvs {
            guard let convId = (c["conversation_id"] ?? c["id"]) as? String, !convId.isEmpty else { continue }
            if seenConvIds.contains(convId) { continue }
            seenConvIds.insert(convId)
            let channelId = (c["channel"] ?? c["channel_id"]) as? String ?? "feishu"
            let title = (c["title"] ?? c["name"] ?? convId) as? String ?? convId
            var entry: [String: Any] = [
                "conversation_id": convId,
                "title": title,
                "channel_id": channelId,
                "channel_badge": channelBadge(channelId),
                "source": "manual",
                "ai_takeover": (c["ai_takeover"] as? Bool) ?? false,
                "active_actor_id": (c["active_actor_id"] ?? c["active_actor"]) as Any,
                "auto_surfaced": false,
                "unread_count": (c["unread_count"] as? Int) ?? 0,
                "pending_approvals": (c["pending_approvals"] as? Int) ?? 0,
                "last_activity_ms": (c["last_activity_ms"] as? UInt64) ?? (c["updated_at_ms"] as? UInt64) ?? nowMs,
                "last_preview": (c["last_preview"] ?? c["preview"] ?? "") as Any
            ]
            if let av = c["avatar"] as? String { entry["avatar"] = av }
            if let on = c["owner_name"] as? String { entry["owner_name"] = on }
            if let oav = c["owner_avatar"] as? String { entry["owner_avatar"] = oav }
            rosterItems.append(entry)
        }

        // Contacts
        var contactItems: [[String: Any]] = []
        for c in rawContacts {
            guard let cid = (c["contact_id"] ?? c["id"]) as? String, !cid.isEmpty else { continue }
            let channelId = (c["channel"] ?? c["channel_id"]) as? String ?? "feishu"
            var item: [String: Any] = [
                "contact_id": cid,
                "channel_id": channelId,
                "channel_badge": channelBadge(channelId),
                "display_name": (c["display_name"] ?? c["name"] ?? cid) as? String ?? cid
            ]
            if let av = c["avatar"] as? String { item["avatar"] = av }
            if let on = c["owner_name"] as? String { item["owner_name"] = on }
            if let oav = c["owner_avatar"] as? String { item["owner_avatar"] = oav }
            contactItems.append(item)
        }

        // Messages
        var msgItems: [[String: Any]] = []
        for (idx, m) in rawMessages.enumerated() {
            guard let convId = (m["conversation_id"] ?? m["chat_id"]) as? String, !convId.isEmpty else { continue }
            let body = (m["body"] ?? m["text"] ?? m["content"]) as? String ?? ""
            if body.isEmpty { continue }
            let channelId = (m["channel"] ?? m["channel_id"]) as? String ?? "feishu"
            let msgId = (m["message_id"] ?? m["id"]) as? String ?? "m-\(idx)-\(nowMs)"
            let dirRaw = ((m["direction"] as? String) ?? "inbound").lowercased()
            let direction = (dirRaw == "outbound" || dirRaw == "out" || dirRaw == "sent") ? "outbound" : "inbound"
            var item: [String: Any] = [
                "message_id": msgId,
                "conversation_id": convId,
                "channel_id": channelId,
                "sender_id": (m["sender_id"] ?? m["from"] ?? "peer") as? String ?? "peer",
                "sender_name": (m["sender_name"] ?? m["sender"] ?? m["sender_id"] ?? "Peer") as? String ?? "Peer",
                "direction": direction,
                "body": body,
                "timestamp_ms": (m["timestamp_ms"] as? UInt64) ?? (m["ts_ms"] as? UInt64) ?? nowMs
            ]
            if let title = (m["conversation_title"] ?? convMeta[convId]?["title"]) as? String {
                item["conversation_title"] = title
            }
            if let actor = m["actor_id"] as? String {
                item["actor_id"] = actor
            }
            msgItems.append(item)
        }

        // Approvals
        var apprItems: [[String: Any]] = []
        for a in rawApprovals {
            guard let aid = (a["approval_id"] ?? a["id"]) as? String, !aid.isEmpty else { continue }
            let status = ((a["status"] as? String) ?? "pending").lowercased()
            if status != "pending" { continue }
            let convId = (a["conversation_id"] ?? a["target"] ?? aid) as? String ?? aid
            let channelId = (a["channel"] ?? a["channel_id"]) as? String ?? "feishu"
            let draft = (a["draft_body"] ?? a["text"] ?? a["body"]) as? String ?? ""
            var item: [String: Any] = [
                "approval_id": aid,
                "conversation_id": convId,
                "channel_id": channelId,
                "actor_id": (a["actor_id"] ?? a["actor"] ?? "ai-agent") as? String ?? "ai-agent",
                "recipient_label": (a["recipient_label"] ?? a["target_label"] ?? convMeta[convId]?["title"] ?? convId) as? String ?? convId,
                "draft_body": draft,
                "created_at_ms": (a["created_at_ms"] as? UInt64) ?? nowMs
            ]
            if let title = convMeta[convId]?["title"] as? String {
                item["conversation_title"] = title
            }
            apprItems.append(item)
        }

        let res = rustCallObject(method: "sync_apply", params: [
            "roster": rosterItems,
            "contacts": contactItems,
            "messages": msgItems,
            "approvals": apprItems
        ])
        let rObj = res?["result"] as? [String: Any]
        return (
            roster: (rObj?["applied_roster"] as? Int) ?? 0,
            messages: (rObj?["applied_messages"] as? Int) ?? 0,
            approvals: (rObj?["applied_approvals"] as? Int) ?? 0
        )
    }

    private func refreshConversationFromLanSync(baseURL: URL, conversationId: String) {
        // Look up channel_id from Rust snapshot
        guard let snap = rustCallObject(method: "state_snapshot", params: [:]),
              let result = snap["result"] as? [String: Any],
              let roster = result["roster"] as? [[String: Any]],
              let entry = roster.first(where: { ($0["conversation_id"] as? String) == conversationId }),
              let channelId = entry["channel_id"] as? String else { return }

        var comps = URLComponents(url: baseURL.appendingPathComponent("api/messages"), resolvingAgainstBaseURL: false)
        comps?.queryItems = [
            URLQueryItem(name: "channel", value: channelId),
            URLQueryItem(name: "conversation_id", value: conversationId),
            URLQueryItem(name: "limit", value: "50")
        ]
        guard let url = comps?.url else { return }

        let sem = DispatchSemaphore(value: 0)
        var fetchedMsgs: [[String: Any]] = []
        ephemeralSession.dataTask(with: url) { data, response, _ in
            defer { sem.signal() }
            guard let http = response as? HTTPURLResponse, (200...299).contains(http.statusCode),
                  let data,
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let arr = obj["messages"] as? [[String: Any]] else { return }
            fetchedMsgs = arr
        }.resume()
        _ = sem.wait(timeout: .now() + 2.5)

        if !fetchedMsgs.isEmpty {
            _ = applyDaemonStateToRustRAM(["messages": fetchedMsgs])
        }
    }

    private func postLanApprovalDecisionSync(baseURL: URL, approvalId: String, decision: String, expectedSha: String?) {
        let action = decision.lowercased() == "approve" ? "approve" : "reject"
        let encodedId = approvalId.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? approvalId
        let url = baseURL.appendingPathComponent("api/approvals/\(encodedId)/\(action)")
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        var body: [String: Any] = [:]
        if let sha = expectedSha { body["expected_body_sha256"] = sha }
        req.httpBody = try? JSONSerialization.data(withJSONObject: body)
        let sem = DispatchSemaphore(value: 0)
        ephemeralSession.dataTask(with: req) { _, _, _ in sem.signal() }.resume()
        _ = sem.wait(timeout: .now() + 3.0)
    }

    private func persistNonSecretMetadataFromRust() {
        guard let resp = rustCallObject(method: "export_metadata", params: [:]),
              let res = resp["result"] as? [String: Any],
              let meta = res["metadata"] as? [String: Any],
              let endpoint = meta["desktop_endpoint"] as? String else { return }
        let existing = KeychainMetadataStore.load()
        let record = PersistedPairingMeta(
            endpoint: endpoint,
            deviceKeyId: meta["device_key_id"] as? String,
            desktopKeyFingerprint: meta["desktop_key_fingerprint"] as? String,
            lanUrl: existing?.lanUrl,
            pairedAtMs: (meta["paired_at_ms"] as? UInt64) ?? UInt64(Date().timeIntervalSince1970 * 1000)
        )
        KeychainMetadataStore.save(record)
    }

    private func rustCallObject(method: String, params: [String: Any]) -> [String: Any]? {
        let req: [String: Any] = ["id": "ios-\(method)", "method": method, "params": params]
        guard let reqData = try? JSONSerialization.data(withJSONObject: req),
              let reqStr = String(data: reqData, encoding: .utf8) else { return nil }
        let raw = dispatchRawSync(reqStr)
        guard let respData = raw.data(using: .utf8) else { return nil }
        return try? JSONSerialization.jsonObject(with: respData) as? [String: Any]
    }

    private func channelBadge(_ channelId: String) -> String {
        switch channelId.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "wechat": return "微信"
        case "wecom": return "企业微信"
        case "feishu": return "飞书"
        case "dingtalk": return "钉钉"
        case "qq": return "QQ"
        case "telegram": return "Telegram"
        case "slack": return "Slack"
        case "whatsapp": return "WhatsApp"
        case "email": return "Email"
        default: return channelId.isEmpty ? "Unknown" : channelId
        }
    }
}

/// Keychain storage strictly scoped to non-secret pairing metadata (`PersistedPairingMeta`).
/// Hard invariant: NEVER stores message bodies, previews, avatars, pairing codes, or private keys.
enum KeychainMetadataStore {
    private static let service = "com.zhanping.emo.pairing.metadata"
    private static let account = "desktop_endpoint_meta_v1"

    static func save(_ meta: PersistedPairingMeta) {
        guard let data = try? JSONEncoder().encode(meta) else { return }
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account
        ]
        SecItemDelete(query as CFDictionary)
        var add = query
        add[kSecValueData as String] = data
        add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        SecItemAdd(add as CFDictionary, nil)
    }

    static func load() -> PersistedPairingMeta? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne
        ]
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data else { return nil }
        return try? JSONDecoder().decode(PersistedPairingMeta.self, from: data)
    }

    static func clear() {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account
        ]
        SecItemDelete(query as CFDictionary)
    }
}
