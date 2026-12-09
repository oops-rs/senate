import SenateCore
import SwiftUI

extension SenateLine {
    /// Whether this Senate-relayed message was written by the local user
    /// (e.g. sent from Senate.app's Composer), so it renders as a right-aligned
    /// user bubble and appears as a turn in `TurnScrubber`.
    func isFromPerson(_ person: String?) -> Bool {
        guard let from = from?.trimmingCharacters(in: .whitespacesAndNewlines), !from.isEmpty else {
            return false
        }
        if from.contains("(your user)") { return true }
        guard let person = person?.trimmingCharacters(in: .whitespacesAndNewlines), !person.isEmpty else {
            return false
        }
        let senderId = Mentions.id(from)
        let personId = Mentions.id(person)
        return !senderId.isEmpty && senderId.caseInsensitiveCompare(personId) == .orderedSame
    }
}

struct TurnMarker: Identifiable, Equatable {
    let id: UInt64
    let prompt: String
    var replyPreview: String?
    let timestamp: Date?

    static func timeline(
        _ entries: [TimelineEntry],
        person: String? = nil,
        nameMentions: (String) -> String
    ) -> [Self] {
        var markers: [Self] = []
        for entry in entries {
            switch entry.body {
            case let .user(text):
                // ConversationRows uses the entry's seq for every user row.
                markers.append(.init(id: entry.seq, prompt: excerpt(text, lines: 1), timestamp: entry.at))
            case let .senate(message) where message.isFromPerson(person):
                markers.append(.init(
                    id: entry.seq,
                    prompt: nameMentions(excerpt(message.text, lines: 1)),
                    timestamp: entry.at
                ))
            case let .assistant(text):
                addReply(text, to: &markers, nameMentions: nameMentions)
            default:
                break
            }
        }
        return markers
    }

    static func thread(_ events: some Sequence<ThreadEvent>, nameMentions: (String) -> String) -> [Self] {
        var markers: [Self] = []
        for event in events where event.status == nil {
            switch (event.mine, event.kind) {
            case (true, "question"), (true, "request"), (true, "answer"):
                markers.append(.init(id: event.seq, prompt: nameMentions(excerpt(event.body, lines: 1)),
                                     timestamp: event.at))
            case (false, "answer"):
                addReply(event.body, to: &markers, nameMentions: nameMentions)
            default:
                break
            }
        }
        return markers
    }

    private static func addReply(_ text: String, to markers: inout [Self], nameMentions: (String) -> String) {
        guard let last = markers.indices.last, markers[last].replyPreview == nil else { return }
        let preview = excerpt(text, lines: 2)
        if !preview.isEmpty { markers[last].replyPreview = nameMentions(preview) }
    }

    static func plainMarkdown(_ text: String) -> String {
        let parsed = try? AttributedString(markdown: text, options: .init(
            interpretedSyntax: .inlineOnlyPreservingWhitespace
        ))
        return parsed.map { String($0.characters) } ?? text
    }

    private static func excerpt(_ text: String, lines: Int) -> String {
        // Bound the work even for very large messages. Keep the first nonblank lines.
        text.prefix(2_048).split(whereSeparator: \.isNewline).lazy
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
            .prefix(lines)
            .map { String($0.prefix(180)) }
            .joined(separator: "\n")
    }
}

/// Geometry of the turn rail inside the conversation's scroll viewport.
/// `W` is the viewport width; `H` the viewport height less `edge` above
/// and below. Ticks grow leftward from one fixed right end.
enum TurnScrubberLayout {
    static let tick = CGSize(width: 10, height: 2)
    /// The turn being read: thicker, accent-colored, never narrower than this.
    static let activeTick = CGSize(width: 14, height: 3)
    /// Hover wave widths from the peak outward; the last one is the rest width.
    static let wave: [CGFloat] = [28, 22, 16, 12, 10]
    static let pitch: CGFloat = 12
    static let densePitch: CGFloat = 8
    static let maxSlots = 60
    /// Rail and preview card keep this far from the viewport's top and bottom.
    static let edge: CGFloat = 12
    /// Ticks' right end, measured from the viewport's right edge.
    static let tickInset: CGFloat = 16
    static let hitWidth: CGFloat = 44
    /// Left free at the far right for dragging a split-view divider.
    static let dividerGap: CGFloat = 4
    static let previewGap: CGFloat = 8
    static let previewMaxWidth: CGFloat = 304
    static let previewMinViewport: CGFloat = 200
    static let previewPadding: CGFloat = 12
    static let previewRadius: CGFloat = 12
    static let previewDelay: Duration = .milliseconds(120)
    static let waveDuration: Double = 0.14

    /// `distance` from the wave's peak, or nil when nothing is hovered.
    static func tickSize(distance: Int?, active: Bool) -> CGSize {
        var width = distance.map { wave[min(max($0, 0), wave.count - 1)] } ?? tick.width
        if active { width = max(width, activeTick.width) }
        return CGSize(width: width, height: active || distance == 0 ? activeTick.height : tick.height)
    }

    /// Ticks drawn for `count` turns in a rail of net height `height`; 0 hides the rail.
    static func slotCount(count: Int, height: CGFloat) -> Int {
        let slots = min(count, maxSlots, Int((max(0, height) / densePitch).rounded(.down)))
        return slots >= 2 ? slots : 0
    }

    static func spacing(slots: Int, height: CGFloat) -> CGFloat {
        slots > 0 ? min(pitch, height / CGFloat(slots)) : 0
    }

    /// Which turns the ticks stand for: evenly spread, first and last kept.
    static func sampledIndices(count: Int, height: CGFloat) -> [Int] {
        let slots = slotCount(count: count, height: height)
        guard slots >= 2 else { return [] }
        return (0..<slots).map { slot in
            Int((Double(slot) * Double(count - 1) / Double(slots - 1)).rounded())
        }
    }

    /// The tick nearest to turn `index` of `count`.
    static func slot(of index: Int, count: Int, slots: Int) -> Int {
        guard count > 1, slots > 1 else { return 0 }
        let clamped = min(max(index, 0), count - 1)
        return Int((Double(clamped) * Double(slots - 1) / Double(count - 1)).rounded())
    }

    static func index(at y: CGFloat, height: CGFloat, count: Int) -> Int? {
        guard height > 0, count > 0 else { return nil }
        let fraction = min(max(y / height, 0), 1)
        return min(Int(fraction * CGFloat(count)), count - 1)
    }

    /// The continuous pointer zone, in viewport x: `[W − 48, W − 4]`.
    static func hitZone(width: CGFloat) -> ClosedRange<CGFloat> {
        (width - dividerGap - hitWidth)...(width - dividerGap)
    }

    /// Left end of the widest wave tick.
    static func peakLeft(width: CGFloat) -> CGFloat {
        width - tickInset - wave[0]
    }

    /// The card's right edge: `previewGap` left of the hit zone.
    static func previewTrailing(width: CGFloat) -> CGFloat {
        hitZone(width: width).lowerBound - previewGap
    }

    /// The card's width, or nil when the viewport only has room for ticks.
    static func previewWidth(viewport: CGSize, cardHeight: CGFloat) -> CGFloat? {
        guard viewport.width >= previewMinViewport, viewport.height >= cardHeight + 2 * edge else { return nil }
        return min(previewMaxWidth, viewport.width - 72)
    }

    /// The tick released over, or nil (cancel) when released outside the hit zone.
    static func release(at point: CGPoint, zone: CGSize, slots: Int) -> Int? {
        guard (0...zone.width).contains(point.x), (0...zone.height).contains(point.y) else { return nil }
        return index(at: point.y, height: zone.height, count: slots)
    }

    static func previewCenter(at y: CGFloat, cardHeight: CGFloat, height: CGFloat) -> CGFloat {
        let half = min(cardHeight / 2 + edge, height / 2)
        return min(max(y, half), height - half)
    }
}

struct TurnScrubber: View {
    let markers: [TurnMarker]
    let activeID: UInt64?
    let jump: (UInt64) -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var hoverY: CGFloat?
    @State private var hoverSettled = false
    @GestureState private var dragY: CGFloat?
    /// The turn the keyboard is on: any turn, not only the drawn ones.
    @State private var keyIndex: Int?
    @State private var previewHeight: CGFloat = 64
    @FocusState private var focused: Bool

    private typealias Layout = TurnScrubberLayout

    var body: some View {
        GeometryReader { geometry in
            let size = geometry.size
            let net = size.height - 2 * Layout.edge
            let sampled = Layout.sampledIndices(count: markers.count, height: net)
            if sampled.count >= 2 {
                let spacing = Layout.spacing(slots: sampled.count, height: net)
                let railHeight = spacing * CGFloat(sampled.count)
                let railTop = (size.height - railHeight) / 2
                let pointerSlot = (dragY ?? hoverY).flatMap {
                    Layout.index(at: $0, height: railHeight, count: sampled.count)
                }
                let key = focused ? keyIndex.flatMap { markers.indices.contains($0) ? $0 : nil } : nil
                let candidate = pointerSlot.map { sampled[$0] } ?? key
                let peak = pointerSlot ?? key.map { Layout.slot(of: $0, count: markers.count, slots: sampled.count) }
                let activeIndex = markers.firstIndex { $0.id == activeID }
                let activeSlot = activeIndex.map { Layout.slot(of: $0, count: markers.count, slots: sampled.count) }
                let zone = Layout.hitZone(width: size.width)

                rail(slots: sampled.count, spacing: spacing, peak: peak, activeSlot: activeSlot)
                    .frame(width: Layout.hitWidth, height: railHeight)
                    .contentShape(Rectangle())
                    .onContinuousHover { phase in
                        switch phase {
                        case let .active(point): hoverY = point.y
                        case .ended: hoverY = nil
                        }
                    }
                    .task(id: hoverY != nil) {
                        guard hoverY != nil else { hoverSettled = false; return }
                        try? await Task.sleep(for: Layout.previewDelay)
                        if !Task.isCancelled { hoverSettled = true }
                    }
                    .gesture(
                        DragGesture(minimumDistance: 0)
                            .updating($dragY) { value, state, _ in state = value.location.y }
                            .onEnded { value in
                                // Dragging only moves the candidate: jump when let go
                                // inside the zone, cancel outside it.
                                let zoneSize = CGSize(width: Layout.hitWidth, height: railHeight)
                                guard let slot = Layout.release(at: value.location, zone: zoneSize, slots: sampled.count)
                                else { return }
                                jump(markers[sampled[slot]].id)
                            }
                    )
                    .focusable(interactions: .activate)
                    .focused($focused)
                    .onKeyPress(.upArrow) { step(-1, from: activeIndex) }
                    .onKeyPress(.downArrow) { step(1, from: activeIndex) }
                    .onKeyPress(.return) {
                        guard let key else { return .ignored }
                        jump(markers[key].id)
                        return .handled
                    }
                    .onKeyPress(.escape) {
                        guard keyIndex != nil else { return .ignored }
                        keyIndex = nil
                        return .handled
                    }
                    .onChange(of: focused) { _, now in if !now { keyIndex = nil } }
                    .accessibilityRepresentation {
                        ForEach(Array(markers.enumerated()), id: \.element.id) { index, marker in
                            Button { jump(marker.id) } label: { Text(verbatim: marker.prompt) }
                                .accessibilityValue(L("a11y.turn_of", Int64(index + 1), Int64(markers.count)))
                                .accessibilityAddTraits(marker.id == activeID ? .isSelected : [])
                        }
                    }
                    .position(x: (zone.lowerBound + zone.upperBound) / 2, y: railTop + railHeight / 2)

                let previewing = dragY != nil || key != nil || (hoverY != nil && hoverSettled)
                if previewing, let candidate, let peak,
                   let width = Layout.previewWidth(viewport: size, cardHeight: previewHeight) {
                    let y = railTop + (CGFloat(peak) + 0.5) * spacing
                    preview(markers[candidate])
                        .frame(width: width)
                        .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { previewHeight = $0 }
                        .position(x: Layout.previewTrailing(width: size.width) - width / 2,
                                  y: Layout.previewCenter(at: y, cardHeight: previewHeight, height: size.height))
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                }
            }
        }
        .environment(\.layoutDirection, .leftToRight)
    }

    private func rail(slots: Int, spacing: CGFloat, peak: Int?, activeSlot: Int?) -> some View {
        VStack(spacing: 0) {
            ForEach(0..<slots, id: \.self) { slot in
                let distance = peak.map { abs($0 - slot) }
                let active = slot == activeSlot
                let size = Layout.tickSize(distance: distance, active: active)
                Capsule()
                    .fill(tickColor(distance: distance, active: active))
                    .frame(width: size.width, height: size.height)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .trailing)
                    .frame(height: spacing)
            }
        }
        .padding(.trailing, Layout.tickInset - Layout.dividerGap)
        .animation(reduceMotion ? nil : .easeOut(duration: Layout.waveDuration), value: peak)
    }

    private func step(_ delta: Int, from active: Int?) -> KeyPress.Result {
        guard !markers.isEmpty else { return .ignored }
        let current = keyIndex.flatMap { markers.indices.contains($0) ? $0 : nil }
            ?? active ?? (delta > 0 ? -1 : markers.count)
        keyIndex = min(max(current + delta, 0), markers.count - 1)
        return .handled
    }

    private func tickColor(distance: Int?, active: Bool) -> Color {
        if distance == 0 { return .primary }
        if active { return .accentColor }
        return .secondary.opacity(distance.map { $0 <= 3 } ?? false ? 0.8 : 0.48)
    }

    private func preview(_ marker: TurnMarker) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(verbatim: marker.prompt)
                    .font(.system(size: 13, weight: .semibold))
                    .lineLimit(1)
                Spacer(minLength: 0)
                if let timestamp = marker.timestamp {
                    Text(timestamp, format: .dateTime.hour().minute())
                        .font(.system(size: 11).monospacedDigit())
                        .foregroundStyle(.secondary)
                        .fixedSize()
                }
            }
            if let reply = marker.replyPreview {
                Text(verbatim: TurnMarker.plainMarkdown(reply))
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(Layout.previewPadding)
        .glassEffect(.regular, in: RoundedRectangle(cornerRadius: Layout.previewRadius))
    }
}
