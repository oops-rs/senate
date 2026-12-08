import AppKit
import SwiftUI
import SenateCore

/// One place Quick Jump can open.
struct QuickJumpItem: Identifiable, Equatable {
    enum Kind: Equatable { case place, secretary, committee, session, thread }

    let id: String
    let kind: Kind
    let title: String
    let subtitle: String
    let symbol: String
    let place: CoreStore.Place
    /// The committee to unfold in the sidebar when it opens (a session's).
    var committee: String?
}

/// Quick Jump's list and its fuzzy filter.
enum QuickJump {
    /// The most results listed.
    static let limit = 60

    /// Everything Quick Jump can open, in the order it lists them unfiltered:
    /// the Inbox and the Secretary, then sessions (what waits on you first),
    /// committees, and the committees' open threads.
    static func items(_ store: CoreStore) -> [QuickJumpItem] {
        var out: [QuickJumpItem] = [
            QuickJumpItem(id: "inbox", kind: .place, title: CoreStore.Section.inbox.title,
                          subtitle: L("quickjump.kind_place"), symbol: CoreStore.Section.inbox.symbol,
                          place: .section(.inbox)),
            QuickJumpItem(id: "secretary", kind: .secretary, title: L("sidebar.secretary"),
                          subtitle: store.secretarySession?.statusLabel ?? L("quickjump.kind_secretary"),
                          symbol: "person.crop.circle", place: .secretary),
        ]
        guard store.state.online else { return out }
        let secretaryId = store.secretarySession?.sessionId
        let sessions = store.state.groups.flatMap(\.sessions)
            .filter { (store.showInactive || $0.active) && $0.sessionId != secretaryId }
            .sorted { rank($0) != rank($1) ? rank($0) < rank($1) : $0.lastActivity > $1.lastActivity }
        out += sessions.map { s in
            QuickJumpItem(
                id: "session:\(s.sessionId)", kind: .session, title: s.shortDisplayName,
                subtitle: [s.committee, s.runtime, s.statusLabel].compactMap { $0 }.joined(separator: " · "),
                symbol: s.hosted != nil ? "apple.terminal" : "text.bubble",
                place: .session(s.sessionId), committee: s.committee ?? ""
            )
        }
        var committees: [String] = []
        for c in store.roster where store.showInactive || store.isActive(c) { committees.append(c.committee) }
        for g in store.state.groups { if let c = g.committee, !committees.contains(c) { committees.append(c) } }
        out += committees.map { c in
            QuickJumpItem(id: "committee:\(c)", kind: .committee, title: c, subtitle: L("quickjump.kind_committee"),
                          symbol: "person.3", place: .committee(c))
        }
        var seen = Set<String>()
        let waiting = store.state.inbox.filter(\.forPerson).map {
            ($0.key, $0.title, $0.committee, $0.stateLabel)
        }
        let listed = store.threads.rows.values.flatMap { $0 }
            .filter { $0.state != "archived" }
            .sorted { $0.lastSeq > $1.lastSeq }
            .map { (ThreadsModel.key($0), $0.title, $0.committee, ThreadStateMark.label($0.state, waiting: $0.waitsOn != nil)) }
        for (key, title, committee, state) in waiting + listed where seen.insert(key).inserted {
            out.append(QuickJumpItem(
                id: "thread:\(key)", kind: .thread, title: Mentions.shared.plain(title, committee: committee),
                subtitle: [committee, state].filter { !$0.isEmpty }.joined(separator: " · "),
                symbol: "bubble.left.and.bubble.right", place: .thread(key)
            ))
        }
        return out
    }

    /// What waits first, then what works, then the rest.
    private static func rank(_ s: SessionLine) -> Int {
        switch s.status {
        case .needsYou, .notResponding: 0
        case .working, .unread: 1
        case .idle: 2
        case .paused, .stopped: 3
        }
    }

    /// The items that match `query`, best first (unfiltered, as they are).
    static func filter(_ items: [QuickJumpItem], query: String) -> [QuickJumpItem] {
        let q = query.trimmingCharacters(in: .whitespaces)
        guard !q.isEmpty else { return Array(items.prefix(limit)) }
        let scored = items.enumerated().compactMap { i, item -> (Int, Int, QuickJumpItem)? in
            let title = score(q, item.title)
            let subtitle = score(q, item.subtitle).map { $0 / 3 }
            guard let best = [title, subtitle].compactMap({ $0 }).max() else { return nil }
            return (best, i, item)
        }
        return scored
            .sorted { $0.0 != $1.0 ? $0.0 > $1.0 : $0.1 < $1.1 }
            .prefix(limit)
            .map(\.2)
    }

    /// How well `query` matches `text` as a fuzzy subsequence (letters in
    /// order, not necessarily together), ignoring case and accents; nil
    /// when it does not. A run of letters, a letter starting a word and a
    /// match at the start count more.
    nonisolated static func score(_ query: String, _ text: String) -> Int? {
        let fold: (String) -> [Character] = {
            Array($0.folding(options: [.caseInsensitive, .diacriticInsensitive, .widthInsensitive], locale: nil))
        }
        let q = fold(query).filter { !$0.isWhitespace }
        let t = fold(text)
        guard !q.isEmpty else { return 0 }
        guard q.count <= t.count else { return nil }
        var score = 0
        var qi = 0
        var previous = -2
        for (ti, c) in t.enumerated() where qi < q.count {
            guard c == q[qi] else { continue }
            var points = 1
            if ti == previous + 1 { points += 5 }
            if ti == 0 {
                points += 8
            } else if " :-_/.·[@".contains(t[ti - 1]) {
                points += 6
            }
            score += points
            previous = ti
            qi += 1
        }
        guard qi == q.count else { return nil }
        // A shorter text matched as well is the closer one.
        return score * 100 - min(t.count, 99)
    }
}

/// The Quick Jump palette (⌘K): type to filter Secretary, committees,
/// sessions and threads; ↑ ↓ move, Return opens, Escape closes.
struct QuickJumpView: View {
    let store: CoreStore
    @State private var query = ""
    @State private var selected = 0
    @State private var monitor: Any?
    @FocusState private var focused: Bool

    private var askText: String? {
        let text = query.trimmingCharacters(in: .whitespacesAndNewlines)
        return text.isEmpty ? nil : text
    }

    private var canAsk: Bool { store.state.online && !store.secretaryOverlay.working }

    var body: some View {
        let items = QuickJump.items(store)
        let results = QuickJump.filter(items, query: query)
        VStack(spacing: 0) {
            HStack(spacing: Theme.Space.s) {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 16))
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .accessibilityHidden(true)
                TextField(L("quickjump.placeholder"), text: $query)
                    .textFieldStyle(.plain)
                    .font(.system(size: 17))
                    .focused($focused)
                    .onSubmit { choose(results) }
                    .accessibilityIdentifier("quick-jump-field")
            }
            .padding(.horizontal, Theme.Space.l)
            .frame(height: 48)
            Divider()
            if results.isEmpty && askText == nil {
                Text(verbatim: L("quickjump.empty"))
                    .font(Theme.Fonts.row)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .frame(maxWidth: .infinity, minHeight: 80)
            } else {
                ScrollViewReader { proxy in
                    ScrollView {
                        LazyVStack(spacing: 1) {
                            ForEach(Array(results.enumerated()), id: \.element.id) { i, item in
                                QuickJumpRow(item: item, selected: i == selected)
                                    .id(i)
                                    .contentShape(Rectangle())
                                    .onTapGesture { open(item) }
                                    .onHover { if $0 { selected = i } }
                            }
                            if let askText {
                                Button { ask(askText) } label: {
                                    QuickJumpRow(
                                        title: L("quickjump.ask_secretary", askText),
                                        subtitle: "", symbol: "sparkle", selected: results.count == selected
                                    )
                                }
                                .buttonStyle(.plain)
                                .disabled(!canAsk)
                                .id(results.count)
                                .onHover { if $0 && canAsk { selected = results.count } }
                                .accessibilityIdentifier("quick-jump-ask-secretary")
                            }
                        }
                        .padding(Theme.Space.xs)
                    }
                    .frame(maxHeight: 340)
                    .onChange(of: selected) { _, i in proxy.scrollTo(i) }
                }
            }
            Divider()
            Text(verbatim: L("quickjump.hint"))
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, Theme.Space.l)
                .frame(height: 28)
        }
        .frame(width: 580)
        .fixedSize(horizontal: false, vertical: true)
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .overlay {
            RoundedRectangle(cornerRadius: Theme.Radius.card)
                .strokeBorder(Theme.outline, lineWidth: 0.75)
        }
        .shadow(color: .black.opacity(0.25), radius: 24, y: 8)
        .onChange(of: query) { selected = 0 }
        .onAppear {
            focused = true
            // ↑ ↓ and Escape before the text field takes them (its editor
            // would move the caret instead).
            monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
                let code = event.keyCode
                return MainActor.assumeIsolated { key(code) } ? nil : event
            }
        }
        .onDisappear {
            if let monitor { NSEvent.removeMonitor(monitor) }
            monitor = nil
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(L("quickjump.title"))
        .accessibilityAddTraits(.isModal)
    }

    /// Handled: ↑, ↓ and Escape (Return is the field's submit).
    private func key(_ code: UInt16) -> Bool {
        let count = QuickJump.filter(QuickJump.items(store), query: query).count + (askText != nil && canAsk ? 1 : 0)
        switch code {
        case 126: // ↑
            if count > 0 { selected = (selected - 1 + count) % count }
            return true
        case 125: // ↓
            if count > 0 { selected = (selected + 1) % count }
            return true
        case 53: // Escape
            store.quickJumpShown = false
            return true
        default:
            return false
        }
    }

    private func choose(_ results: [QuickJumpItem]) {
        if selected == results.count, let askText, canAsk {
            ask(askText)
            return
        }
        guard results.indices.contains(selected) else { return }
        open(results[selected])
    }

    private func ask(_ text: String) {
        store.quickJumpShown = false
        store.secretaryOverlay.open()
        store.sendSecretaryOverlay(text, forceContext: true)
    }

    private func open(_ item: QuickJumpItem) {
        store.quickJumpShown = false
        if let committee = item.committee { store.folded.remove(committee) }
        store.select(item.place)
    }
}

private struct QuickJumpRow: View {
    let title: String
    let subtitle: String
    let symbol: String
    let selected: Bool

    init(title: String, subtitle: String, symbol: String, selected: Bool) {
        self.title = title
        self.subtitle = subtitle
        self.symbol = symbol
        self.selected = selected
    }

    init(item: QuickJumpItem, selected: Bool) {
        self.init(title: item.title, subtitle: item.subtitle, symbol: item.symbol, selected: selected)
    }

    var body: some View {
        HStack(spacing: Theme.Space.s) {
            Image(systemName: symbol)
                .font(.system(size: 13))
                .foregroundStyle(selected ? Theme.onPrimary : Theme.onSurfaceVariant)
                .frame(width: 20)
                .accessibilityHidden(true)
            Text(verbatim: title)
                .font(Theme.Fonts.row.weight(.medium))
                .foregroundStyle(selected ? Theme.onPrimary : Theme.onSurface)
                .lineLimit(1)
            Text(verbatim: subtitle)
                .font(Theme.Fonts.meta)
                .foregroundStyle(selected ? Theme.onPrimary.opacity(0.8) : Theme.onSurfaceVariant)
                .lineLimit(1)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, Theme.Space.s)
        .frame(height: 30)
        .background(selected ? Theme.primary : .clear, in: RoundedRectangle(cornerRadius: 6))
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(selected ? [.isButton, .isSelected] : .isButton)
    }
}
