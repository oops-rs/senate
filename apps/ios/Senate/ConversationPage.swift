import SenateCore
import SwiftUI
import UIKit
import WebKit

/// A session's timeline, kept current: a page of its latest items, then
/// what the Mac streams as it grows. A `reset` reads it again.
@Observable
final class TimelineModel {
    private(set) var sessionId: String?
    private(set) var items: [TimelineEntry] = []
    private(set) var rows: [ConversationRow] = []
    private(set) var hasOlder = false
    private(set) var loadingOlder = false
    private(set) var working = false
    private(set) var loading = true
    private(set) var unavailable: String?

    @ObservationIgnored private var core: (any AppCoreProtocol)?
    private static let page: UInt32 = 200

    /// Read and follow `sessionId` until the task is cancelled.
    func follow(_ sessionId: String, core: any AppCoreProtocol) async {
        self.sessionId = sessionId
        self.core = core
        while !Task.isCancelled {
            loading = items.isEmpty
            do {
                let page = try await core.timeline(sessionId: sessionId, before: nil, limit: Self.page)
                set(page.items)
                hasOlder = page.hasOlder
                working = page.working
                unavailable = page.available ? nil : (page.unavailable ?? "")
                loading = false
                guard page.available else { return }
                let (stream, continuation) = AsyncStream<TimelineEvent>.makeStream()
                try core.watchTimeline(sessionId: sessionId, after: page.lastSeq ?? 0, listener: TimelineEvents(continuation))
                defer { core.stopTimeline(sessionId: sessionId) }
                for await event in stream {
                    switch event {
                    case let .delta(delta):
                        if delta.reset { break }
                        merge(delta.items)
                        working = delta.working
                    case .end:
                        break
                    }
                }
            } catch {
                unavailable = (error as? CoreError).map { "\($0)" } ?? error.localizedDescription
                loading = false
            }
            // Ended or reset: read again in a moment.
            try? await Task.sleep(for: .seconds(1))
        }
    }

    func stop() {
        if let sessionId { core?.stopTimeline(sessionId: sessionId) }
    }

    func loadOlder() async {
        guard let core, let sessionId, hasOlder, !loadingOlder, let first = items.first?.seq else { return }
        loadingOlder = true
        defer { loadingOlder = false }
        guard let page = try? await core.timeline(sessionId: sessionId, before: first, limit: Self.page) else { return }
        hasOlder = page.hasOlder
        set(page.items + items)
    }

    private func set(_ entries: [TimelineEntry]) {
        items = entries
        rows = ConversationRows.rows(entries)
    }

    /// New items append; an item with a seq already there replaces it (a
    /// tool call completing).
    private func merge(_ entries: [TimelineEntry]) {
        var merged = items
        var at: [UInt64: Int] = [:]
        for (i, e) in merged.enumerated() { at[e.seq] = i }
        for e in entries {
            if let i = at[e.seq] { merged[i] = e } else { at[e.seq] = merged.count; merged.append(e) }
        }
        merged.sort { $0.seq < $1.seq }
        set(merged)
    }
}

nonisolated enum TimelineEvent: Sendable {
    case delta(TimelineDelta)
    case end(String?)
}

nonisolated final class TimelineEvents: TimelineListener {
    private let continuation: AsyncStream<TimelineEvent>.Continuation

    init(_ continuation: AsyncStream<TimelineEvent>.Continuation) {
        self.continuation = continuation
    }

    func onDelta(delta: TimelineDelta) { continuation.yield(.delta(delta)) }
    func onEnd(error: String?) {
        continuation.yield(.end(error))
        continuation.finish()
    }
}

/// The conversation on the shared web page (apps/shared/web), as on the
/// Mac: rows the app sends, Markdown parsed and rendered by the core.
struct ConversationView: UIViewRepresentable {
    let timeline: TimelineModel
    /// What the page shows, read here so a change updates the view.
    let rows: [ConversationRow]
    let state: [String: Bool]
    let committee: String?

    init(timeline: TimelineModel, committee: String?) {
        self.timeline = timeline
        self.committee = committee
        rows = timeline.loading ? [] : timeline.rows
        state = ["hasOlder": timeline.hasOlder, "loadingOlder": timeline.loadingOlder, "working": timeline.working]
    }

    func makeUIView(context _: Context) -> WKWebView {
        let page = ConversationPage()
        page.timeline = timeline
        update(page)
        return page.web
    }

    func updateUIView(_ web: WKWebView, context _: Context) {
        guard let page = (web as? PageWebView)?.page else { return }
        update(page)
    }

    private func update(_ page: ConversationPage) {
        page.committee = committee
        page.rows = rows
        page.state = state
        page.push()
    }
}

final class PageWebView: WKWebView {
    var page: ConversationPage?
}

/// One page in one web view. Safety, as the Mac's: the page and its files
/// come only from the app bundle through `senate-app:` with a strict
/// Content-Security-Policy; the one script runs in a content world of its
/// own, the only one with the message handler; a content rule list blocks
/// every network load; navigation away is refused; the page's few
/// actions are checked before anything happens.
final class ConversationPage: NSObject, WKNavigationDelegate {
    let web: PageWebView
    weak var timeline: TimelineModel?
    var committee: String?
    var rows: [ConversationRow] = []
    var state: [String: Bool] = [:]
    private let bridge = WKContentWorld.world(name: "senate")
    private var ready = false
    private var sent: [UInt64: ConversationRow] = [:]
    private var order: [UInt64] = []
    private var sentState: [String: Bool] = [:]
    private var keys: Set<String> = []
    private var cards: Set<String> = []

    nonisolated static let markdown: MarkdownStore = {
        let store = MarkdownStore()
        Task.detached(priority: .utility) { store.warm() }
        return store
    }()

    override init() {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.setURLSchemeHandler(BundleScheme(), forURLScheme: BundleScheme.scheme)
        config.preferences.javaScriptCanOpenWindowsAutomatically = false
        config.dataDetectorTypes = []
        web = PageWebView(frame: .zero, configuration: config)
        super.init()
        web.page = self
        config.userContentController.add(WeakHandler(self), contentWorld: bridge, name: "senate")
        if let url = Bundle.main.url(forResource: "conversation", withExtension: "js"),
           let source = try? String(contentsOf: url, encoding: .utf8) {
            config.userContentController.addUserScript(
                WKUserScript(source: source, injectionTime: .atDocumentEnd, forMainFrameOnly: true, in: bridge))
        }
        web.navigationDelegate = self
        web.isOpaque = false
        web.backgroundColor = .clear
        web.scrollView.keyboardDismissMode = .interactive
        web.allowsLinkPreview = false
        load()
    }

    private func load() {
        let schemes = ["^https?:", "^wss?:", "^file:", "^ftp:", "^data:", "^blob:"]
        let rules = "[" + schemes.map { #"{"trigger":{"url-filter":""# + $0 + #""},"action":{"type":"block"}}"# }
            .joined(separator: ",") + "]"
        WKContentRuleListStore.default().compileContentRuleList(
            forIdentifier: "senate-no-network", encodedContentRuleList: rules
        ) { [weak self] list, _ in
            MainActor.assumeIsolated {
                guard let self, let list else { return }
                self.web.configuration.userContentController.removeAllContentRuleLists()
                self.web.configuration.userContentController.add(list)
                self.web.load(URLRequest(url: BundleScheme.page))
            }
        }
    }

    // MARK: To the page

    /// Send what changed since the page last heard: everything at first,
    /// changed and new rows after (an upsert), or everything again.
    func push() {
        guard ready else { return }
        let ids = rows.map(\.id)
        var op: [String: Any]
        if order.isEmpty || ids.isEmpty || ids.count < order.count || Array(ids.prefix(order.count)) != order {
            op = ["type": "reset", "rows": rows.map(encode)]
        } else {
            let changed = rows.filter { row in sent[row.id] != row }
            if changed.isEmpty && state == sentState { return }
            op = ["type": "upsert", "rows": changed.map(encode)]
        }
        op["state"] = state
        sent = Dictionary(uniqueKeysWithValues: rows.map { ($0.id, $0) })
        order = ids
        sentState = state
        call("window.senate.apply(op)", ["op": op])
    }

    private func call(_ js: String, _ args: [String: Any]) {
        guard ready else { return }
        web.callAsyncJavaScript(js, arguments: args, in: nil, in: bridge) { _ in }
    }

    private func markdown(_ key: String, _ text: String) -> [String: Any] {
        keys.insert(key)
        let u = Self.markdown.update(key: key, text: text)
        return ["key": key,
                "blocks": u.blocks.map { b -> [String: Any] in
                    var o: [String: Any] = ["id": b.id, "kind": b.kind, "len": b.sourceLen, "lines": b.lines]
                    if let l = b.language { o["lang"] = l }
                    return o
                },
                "replaced": u.replaced, "appended": u.appended, "inserted": u.inserted, "removed": u.removed,
                "micros": u.micros]
    }

    private func names(_ text: String) -> String { MentionText.plain(text, committee: committee) }

    private func encode(_ row: ConversationRow) -> [String: Any] {
        let session = timeline?.sessionId ?? ""
        var out: [String: Any] = ["id": row.id, "thinking": row.thinking]
        switch row.kind {
        case let .user(text): out["kind"] = "user"; out["text"] = text
        case let .assistant(text):
            out["kind"] = "assistant"
            out["md"] = markdown("s/\(session)/\(row.id)", names(text))
        case let .tools(members):
            out["kind"] = "group"
            out["members"] = members.map(encode)
        case let .tool(call):
            out["kind"] = "tool"
            var tool: [String: Any] = ["callId": call.callId, "name": call.name, "kind": call.kind,
                                       "status": call.status, "title": call.title]
            if let o = call.output { tool["output"] = o }
            if let d = call.diff { tool["diff"] = d }
            if let e = call.exitCode { tool["exit"] = e }
            if let m = call.mcp { tool["mcp"] = m }
            out["tool"] = tool
        case let .todo(items):
            out["kind"] = "todo"
            out["todo"] = items.map { ["text": $0.text, "status": $0.status] }
        case let .notice(level, text): out["kind"] = "notice"; out["text"] = text; out["level"] = level
        case let .senate(m):
            out["kind"] = "senate"
            out["md"] = markdown("s/\(session)/\(row.id)", names(m.text))
            var s: [String: Any] = [:]
            if let f = m.from { s["from"] = names(f) }
            if let k = m.kindLabel { s["kindLabel"] = k }
            if let c = m.committee { s["committee"] = c }
            if let th = m.thread {
                s["thread"] = th
                if let c = m.committee { cards.insert("\(c)#\(th)") }
            }
            out["senate"] = s
        }
        return out
    }

    private func sendTheme() {
        var vars: [String: String] = [:]
        let colors: [(String, UIColor)] = [
            ("fg", .label), ("dim", .secondaryLabel), ("accent", .tintColor), ("agent", .systemIndigo),
            ("surface", .systemBackground), ("container", .secondarySystemBackground),
            ("high", .tertiarySystemBackground), ("outline", .separator), ("success", .systemGreen),
            ("danger", .systemRed), ("success-bg", .systemGreen.withAlphaComponent(0.12)),
            ("danger-bg", .systemRed.withAlphaComponent(0.12)), ("committee", .systemTeal),
            ("attention", .systemOrange), ("attention-bg", .systemOrange.withAlphaComponent(0.12)),
            ("tok-keyword", .systemPink), ("tok-string", .systemRed), ("tok-number", .systemBlue),
            ("tok-comment", .systemGray), ("tok-type", .systemTeal), ("tok-name", .systemIndigo),
            ("tok-operator", .label),
        ]
        for (prefix, style) in [("light", UIUserInterfaceStyle.light), ("dark", .dark)] {
            let traits = UITraitCollection(userInterfaceStyle: style)
            for (key, color) in colors {
                var r: CGFloat = 0, g: CGFloat = 0, b: CGFloat = 0, a: CGFloat = 0
                color.resolvedColor(with: traits).getRed(&r, green: &g, blue: &b, alpha: &a)
                vars["\(prefix)-\(key)"] = String(format: "rgb(%d %d %d / %.2f)", Int(r * 255), Int(g * 255), Int(b * 255), a)
            }
        }
        vars["content-font"] = "ui-monospace, Menlo, monospace"
        call("window.senate.theme(vars)", ["vars": vars])
        call("window.senate.labels(l)", ["l": [
            "thinking": String(localized: "Thinking"), "copy": String(localized: "Copy"),
            "commands": String(localized: "%lld commands"), "earlier": String(localized: "Show earlier"),
            "working": String(localized: "working"),
        ]])
    }

    // MARK: From the page

    fileprivate func handle(_ body: [String: Any]?, mainFrame: Bool) {
        guard mainFrame, let body, let action = body["action"] as? String else { return }
        switch action {
        case "ready":
            ready = true
            sent = [:]
            order = []
            sendTheme()
            push()
        case "older":
            Task { await timeline?.loadOlder() }
        case "render":
            guard let key = body["key"] as? String, keys.contains(key),
                  let ids = body["ids"] as? [String], !ids.isEmpty, ids.count <= 4000,
                  ids.allSatisfy(Self.isBlockId), let full = body["full"] as? Bool else { return }
            Task.detached(priority: .userInitiated) {
                let r = Self.markdown.render(key: key, ids: ids, full: full)
                let result: [String: Any] = [
                    "blocks": r.blocks.map { b -> [String: Any] in
                        var o: [String: Any] = ["id": b.id]
                        if let h = b.html { o["html"] = h }
                        if !b.code.isEmpty { o["code"] = b.code.map { ["index": $0.index, "from": $0.fromLine, "lines": $0.lines] } }
                        return o
                    },
                    "full": full, "highlighted": r.highlightedLines, "codeLines": r.codeLines, "micros": r.micros,
                ]
                let sendable = UncheckedSendable(result)
                await MainActor.run { self.call("window.senate.blocks(key, r)", ["key": key, "r": sendable.value]) }
            }
        case "link":
            guard let href = body["href"] as? String, href.utf8.count < 4096, let url = URL(string: href),
                  let scheme = url.scheme?.lowercased(), ["http", "https", "mailto"].contains(scheme) else { return }
            UIApplication.shared.open(url)
        case "copy":
            guard let text = body["text"] as? String, text.utf8.count < 4_000_000 else { return }
            UIPasteboard.general.string = text
        case "thread":
            guard let committee = body["committee"] as? String,
                  let thread = (body["thread"] as? NSNumber)?.uint64Value,
                  cards.contains("\(committee)#\(thread)"),
                  let url = URL(string: "senate://thread/\(committee)/\(thread)") else { return }
            UIApplication.shared.open(url)
        default:
            return
        }
    }

    nonisolated static func isBlockId(_ id: String) -> Bool {
        let parts = id.split(separator: ":", omittingEmptySubsequences: false)
        return id.utf8.count < 24 && parts.count == 2
            && parts.allSatisfy { !$0.isEmpty && $0.allSatisfy { $0.isASCII && $0.isNumber } }
    }

    // MARK: Navigation: the page only

    func webView(_: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
        action.request.url == BundleScheme.page ? .allow : .cancel
    }

    func webViewWebContentProcessDidTerminate(_: WKWebView) {
        ready = false
        load()
    }
}

/// A value the compiler cannot see is only handed over, not shared.
nonisolated struct UncheckedSendable<T>: @unchecked Sendable {
    let value: T
    init(_ value: T) { self.value = value }
}

private final class WeakHandler: NSObject, WKScriptMessageHandler {
    weak var target: ConversationPage?
    init(_ target: ConversationPage) { self.target = target }

    func userContentController(_: WKUserContentController, didReceive message: WKScriptMessage) {
        target?.handle(message.body as? [String: Any], mainFrame: message.frameInfo.isMainFrame)
    }
}

/// `senate-app://bundle/<name>`: the page's files from the app bundle,
/// and nothing else; the page comes with its Content-Security-Policy.
private final class BundleScheme: NSObject, WKURLSchemeHandler {
    static let scheme = "senate-app"
    static let page = URL(string: "senate-app://bundle/conversation.html")!
    private static let files: [String: String] = [
        "conversation.html": "text/html", "conversation.css": "text/css", "style-senate.css": "text/css",
    ]
    static let policy = [
        "default-src 'none'", "script-src 'none'", "style-src senate-app:", "img-src 'none'",
        "font-src 'none'", "connect-src 'none'", "media-src 'none'", "object-src 'none'",
        "frame-src 'none'", "child-src 'none'", "worker-src 'none'", "manifest-src 'none'",
        "base-uri 'none'", "form-action 'none'", "frame-ancestors 'none'",
        "require-trusted-types-for 'script'", "trusted-types senate",
    ].joined(separator: "; ")

    func webView(_: WKWebView, start task: any WKURLSchemeTask) {
        guard let url = task.request.url, url.host == "bundle", url.pathComponents.count == 2,
              let type = Self.files[url.lastPathComponent],
              let file = Bundle.main.url(forResource: url.deletingPathExtension().lastPathComponent,
                                         withExtension: url.pathExtension),
              let data = try? Data(contentsOf: file)
        else {
            task.didFailWithError(URLError(.fileDoesNotExist))
            return
        }
        var headers = ["Content-Type": "\(type); charset=utf-8", "X-Content-Type-Options": "nosniff"]
        if type == "text/html" { headers["Content-Security-Policy"] = Self.policy }
        task.didReceive(HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: headers)!)
        task.didReceive(data)
        task.didFinish()
    }

    func webView(_: WKWebView, stop _: any WKURLSchemeTask) {}
}
