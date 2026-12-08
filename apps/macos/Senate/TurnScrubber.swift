import SenateCore
import SwiftUI

struct TurnMarker: Identifiable, Equatable {
    let id: UInt64
    let prompt: String
    var replyPreview: String?
    let timestamp: Date?

    static func timeline(_ entries: [TimelineEntry], nameMentions: (String) -> String) -> [Self] {
        var markers: [Self] = []
        for entry in entries {
            switch entry.body {
            case let .user(text):
                // ConversationRows uses the entry's seq for every user row.
                markers.append(.init(id: entry.seq, prompt: excerpt(text, lines: 1), timestamp: entry.at))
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

enum TurnScrubberLayout {
    static func tickWidth(distance: Int) -> CGFloat {
        switch distance {
        case 0: 18
        case 1: 13
        case 2: 10
        case 3: 8
        default: 6
        }
    }

    static func index(at y: CGFloat, height: CGFloat, count: Int) -> Int? {
        guard height > 0, count > 0 else { return nil }
        let fraction = min(max(y / height, 0), 1)
        return min(Int(fraction * CGFloat(count)), count - 1)
    }

    static func sampledIndices(count: Int, height: CGFloat) -> [Int] {
        let slots = min(count, 60, Int(max(0, height) / 5))
        guard slots >= 2 else { return [] }
        return (0..<slots).map { slot in
            Int((Double(slot) * Double(count - 1) / Double(slots - 1)).rounded())
        }
    }

    static func previewCenter(at y: CGFloat, cardHeight: CGFloat, height: CGFloat) -> CGFloat {
        let edge = min(cardHeight / 2 + 8, height / 2)
        return min(max(y, edge), height - edge)
    }
}

struct TurnScrubber: View {
    let markers: [TurnMarker]
    let activeID: UInt64?
    let jump: (UInt64) -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var hoverY: CGFloat?
    @GestureState private var dragY: CGFloat?
    @State private var previewHeight: CGFloat = 92

    private let railWidth: CGFloat = 24
    private let inset: CGFloat = 6

    var body: some View {
        GeometryReader { geometry in
            let size = geometry.size
            let sampled = TurnScrubberLayout.sampledIndices(count: markers.count, height: size.height - 24)
            if sampled.count >= 2 {
                let height = min(CGFloat(sampled.count) * 11, size.height - 24)
                let pitch = height / CGFloat(sampled.count)
                let selected = (dragY ?? hoverY).flatMap {
                    TurnScrubberLayout.index(at: $0, height: height, count: sampled.count)
                }
                let active = markers.firstIndex { $0.id == activeID }.map {
                    Int((Double($0) * Double(sampled.count - 1) / Double(markers.count - 1)).rounded())
                }
                VStack(spacing: 0) {
                    ForEach(Array(sampled.enumerated()), id: \.element) { slot, _ in
                        let distance = selected.map { abs($0 - slot) } ?? 4
                        Capsule()
                            .fill(tickColor(distance: distance, active: slot == active))
                            .frame(width: TurnScrubberLayout.tickWidth(distance: distance), height: 2)
                            .frame(width: railWidth, height: pitch, alignment: .trailing)
                    }
                }
                .animation(reduceMotion ? nil : .interactiveSpring(response: 0.22, dampingFraction: 0.83), value: selected)
                .contentShape(Rectangle())
                .onContinuousHover { phase in
                    switch phase {
                    case let .active(point): hoverY = point.y
                    case .ended: hoverY = nil
                    }
                }
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .updating($dragY) { value, state, _ in state = value.location.y }
                        .onEnded { value in
                            let point = value.location
                            hoverY = (0...railWidth).contains(point.x) && (0...height).contains(point.y) ? point.y : nil
                            guard let slot = TurnScrubberLayout.index(at: point.y, height: height, count: sampled.count)
                            else { return }
                            jump(markers[sampled[slot]].id)
                        }
                )
                .accessibilityRepresentation {
                    ForEach(markers) { marker in
                        Button(marker.prompt) { jump(marker.id) }
                            .accessibilityAddTraits(marker.id == activeID ? .isSelected : [])
                    }
                }
                .position(x: size.width - inset - railWidth / 2, y: size.height / 2)

                let width = min(280, size.width - railWidth - inset - 16)
                if let selected, width > 0, size.height >= 100 {
                    let y = (size.height - height) / 2 + (CGFloat(selected) + 0.5) * pitch
                    preview(markers[sampled[selected]])
                        .frame(width: width)
                        .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { previewHeight = $0 }
                        .position(x: size.width - inset - railWidth - 6 - width / 2,
                                  y: TurnScrubberLayout.previewCenter(at: y, cardHeight: previewHeight, height: size.height))
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                }
            }
        }
        .environment(\.layoutDirection, .leftToRight)
    }

    private func tickColor(distance: Int, active: Bool) -> Color {
        if distance == 0 { return .primary }
        if active { return .accentColor }
        return .secondary.opacity(distance <= 3 ? 0.8 : 0.48)
    }

    private func preview(_ marker: TurnMarker) -> some View {
        let shape = RoundedRectangle(cornerRadius: 12)
        return VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 10) {
                Text(verbatim: marker.prompt)
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                Spacer(minLength: 0)
                if let timestamp = marker.timestamp {
                    Text(timestamp, format: .dateTime.hour().minute())
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                        .fixedSize()
                }
            }
            if let reply = marker.replyPreview {
                Text(verbatim: TurnMarker.plainMarkdown(reply))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(3)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(10)
        .background(.regularMaterial, in: shape)
        .overlay { shape.strokeBorder(.primary.opacity(0.12), lineWidth: 0.5) }
        .shadow(color: .black.opacity(0.16), radius: 10, y: 4)
    }
}
