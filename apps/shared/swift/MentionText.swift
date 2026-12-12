import SenateCore
import SwiftUI
#if os(macOS)
import AppKit
#else
import UIKit
#endif

/// A text with its mentions shown as names: `[senator::claude-a956…]` reads
/// `senate-chair`, `[speaker::copilot]` reads `copilot (Speaker)`, in the
/// font around it with a quiet tint for what it names. The id stays one
/// step away: in the tooltip, in the context menu (Copy), and for VoiceOver.
/// The core splits the text and names each mention for the committee the
/// text belongs to (`\.mentionCommittee`); this view never resolves a name.
struct MentionText: View {
    let text: String
    @Environment(\.mentionCommittee) private var committee

    init(_ text: String) {
        self.text = text
    }

    var body: some View {
        let parts = Mentions.shared.parts(text, committee: committee)
        let ids = parts.compactMap(\.id)
        let line = parts.reduce(Text(verbatim: "")) { sum, part in
            Text("\(sum)\(piece(part))")
        }
        if ids.isEmpty {
            line
        } else {
            line
                .help(ids.map { "[\($0)]" }.joined(separator: "\n"))
                .contextMenu {
                    ForEach(ids, id: \.self) { id in
                        Button(L("mention.copy", "[\(id)]")) { Mentions.copy(id) }
                    }
                }
                .accessibilityCustomContent(Text(verbatim: L("a11y.ids")), Text(verbatim: ids.joined(separator: ", ")))
        }
    }

    private func piece(_ part: TextPart) -> Text {
        guard let kind = part.mention else { return Text(verbatim: part.text) }
        return Text(verbatim: part.display ?? part.text)
            .fontWeight(.medium)
            .foregroundStyle(MentionText.color(kind))
    }

    static func color(_ kind: MentionKind) -> Color {
        switch kind {
        case .senior: Theme.onSurface
        case .junior, .anyAgent: Theme.agent
        case .speaker, .speakerFor: Theme.speaker
        case .committee: Theme.committee
        case .guest: Theme.onSurfaceVariant
        }
    }
}

extension EnvironmentValues {
    /// The committee the texts below belong to: names are aliases there.
    @Entry var mentionCommittee: String?
}

/// Split texts, kept until the core's names change (`mentionNamesVersion`):
/// drawing a list of a thousand rows splits nothing twice.
@Observable
final class Mentions {
    static let shared = Mentions()

    /// Read by every `MentionText`, so they redraw when names change.
    private(set) var version: UInt64 = 0
    @ObservationIgnored private var cache: [Key: [TextPart]] = [:]

    private struct Key: Hashable {
        let text: String
        let committee: String?
    }

    func parts(_ text: String, committee: String?) -> [TextPart] {
        _ = version
        let key = Key(text: text, committee: committee)
        if let hit = cache[key] { return hit }
        // Plain text needs no trip to the core.
        let parts = text.contains("[")
            ? splitMentions(text: text, committee: committee)
            : [TextPart(text: text, mention: nil, display: nil, id: nil)]
        if cache.count > 10_000 { cache.removeAll(keepingCapacity: true) }
        cache[key] = parts
        return parts
    }

    /// The text with each mention as its name and nothing else: for a menu
    /// or a tooltip, which show plain text.
    func plain(_ text: String, committee: String?) -> String {
        parts(text, committee: committee).map { $0.display ?? $0.text }.joined()
    }

    /// Called with each state: drop what was split under the old names.
    func update() {
        let now = mentionNamesVersion()
        if now != version {
            cache.removeAll(keepingCapacity: true)
            version = now
        }
    }

    /// The id inside a senator mention: `[senator::claude]` → `claude`.
    static func id(_ mention: String) -> String {
        let prefix = "[senator::"
        guard mention.hasPrefix(prefix), mention.hasSuffix("]") else { return mention }
        return String(mention.dropFirst(prefix.count).dropLast())
    }

    /// Copy a mention's id, bracketed as it is written in running text.
    static func copy(_ id: String) {
        copyText("[\(id)]")
    }

    /// An alias on a committee (`committee::alias`), not a primary name.
    nonisolated static func isAlias(_ label: String?) -> Bool {
        guard let label, let r = label.range(of: "::") else { return false }
        return !label[..<r.lowerBound].isEmpty && !label[r.upperBound...].isEmpty
    }

    static func copyText(_ text: String) {
        #if os(macOS)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        #else
        UIPasteboard.general.string = text
        #endif
    }
}

/// One clock for every "how long ago" in the app, ticking every half
/// minute: a thousand rows share it instead of a timer each.
@Observable
final class Clock {
    static let shared = Clock()
    private(set) var now = Date.now

    private init() {
        Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(30))
                self?.now = .now
            }
        }
    }
}

/// A `MentionText` rewritten as the clock ticks with how long ago `date`
/// was: `build` gets that short age (`3m`) and returns the text.
struct TimedMention: View {
    let date: Date
    let build: (String) -> String

    var body: some View {
        MentionText(build(Ago.text(date, now: Clock.shared.now)))
    }
}

/// How long ago `date` was, short (`3m`), kept current.
struct Ago: View {
    let date: Date

    var body: some View {
        Text(verbatim: Ago.text(date, now: Clock.shared.now))
            .monospacedDigit()
            .accessibilityLabel(date.formatted(.relative(presentation: .named)))
    }

    /// `42s`, `3m`, `5h`, `2d`.
    nonisolated static func text(_ date: Date, now: Date) -> String {
        let s = max(0, Int(now.timeIntervalSince(date)))
        switch s {
        case ..<60: return "\(s)s"
        case ..<3600: return "\(s / 60)m"
        case ..<86400: return "\(s / 3600)h"
        default: return "\(s / 86400)d"
        }
    }
}

/// A session's copy items: its alias (`committee::alias`, when it has one)
/// and its senator's primary name, the form `senate attach` and `senate
/// ask` take. Short labels; the value is what is copied.
struct CopySenator: View {
    let label: String?
    let mention: String

    var body: some View {
        if Mentions.isAlias(label), let label {
            Button(L("copy.senator_alias")) { Mentions.copyText(label) }
        }
        Button(L("copy.senator_id")) { Mentions.copyText(Mentions.id(mention)) }
    }
}

/// Renders Markdown (headings, lists, blockquotes, fenced code blocks, and
/// inline bold/italic/code/links) while preserving Senate mention styling,
/// tooltips, and context-menu ID copy.
struct MarkdownMentionText: View {
    let text: String
    @Environment(\.mentionCommittee) private var committee

    init(_ text: String) {
        self.text = text
    }

    var body: some View {
        let blocks = Self.parseBlocks(text)
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { _, block in
                switch block {
                case let .heading(level, content):
                    inlineView(content)
                        .font(level <= 2 ? Theme.Fonts.heading : .headline)
                        .fontWeight(.semibold)
                        .padding(.top, Theme.Space.xs)
                case let .code(content):
                    CodeBlock(text: content)
                case let .quote(content):
                    HStack(alignment: .top, spacing: Theme.Space.s) {
                        RoundedRectangle(cornerRadius: 1.5)
                            .fill(Theme.outline)
                            .frame(width: 3)
                        inlineView(content)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                    .fixedSize(horizontal: false, vertical: true)
                case let .listItem(indent, marker, content):
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text(verbatim: marker)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .monospacedDigit()
                        inlineView(content)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .padding(.leading, CGFloat(indent) * 14)
                case let .paragraph(content):
                    inlineView(content)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder private func inlineView(_ source: String) -> some View {
        let parts = Mentions.shared.parts(source, committee: committee)
        let ids = parts.compactMap(\.id)
        let line = parts.reduce(Text(verbatim: "")) { sum, part in
            Text("\(sum)\(styledPiece(part))")
        }
        if ids.isEmpty {
            line
        } else {
            line
                .help(ids.map { "[\($0)]" }.joined(separator: "\n"))
                .contextMenu {
                    ForEach(ids, id: \.self) { id in
                        Button(L("mention.copy", "[\(id)]")) { Mentions.copy(id) }
                    }
                }
                .accessibilityCustomContent(Text(verbatim: L("a11y.ids")), Text(verbatim: ids.joined(separator: ", ")))
        }
    }

    private func styledPiece(_ part: TextPart) -> Text {
        if let kind = part.mention {
            return Text(verbatim: part.display ?? part.text)
                .fontWeight(.medium)
                .foregroundStyle(MentionText.color(kind))
        }
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .inlineOnlyPreservingWhitespace
        )
        guard var attributed = try? AttributedString(markdown: part.text, options: options) else {
            return Text(verbatim: part.text)
        }
        for run in attributed.runs {
            if let intent = run.inlinePresentationIntent, intent.contains(.code) {
                attributed[run.range].font = Theme.Fonts.code
                attributed[run.range].backgroundColor = Theme.containerHigh
            }
        }
        return Text(attributed)
    }

    enum Block: Equatable {
        case heading(Int, String)
        case code(String)
        case quote(String)
        case listItem(Int, String, String)
        case paragraph(String)
    }

    static func parseBlocks(_ raw: String) -> [Block] {
        let lines = raw.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline).map(String.init)
        var blocks: [Block] = []
        var paragraphLines: [String] = []
        var inCode = false
        var codeLines: [String] = []

        func flushParagraph() {
            guard !paragraphLines.isEmpty else { return }
            blocks.append(.paragraph(paragraphLines.joined(separator: "\n")))
            paragraphLines.removeAll(keepingCapacity: true)
        }

        for line in lines {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.hasPrefix("```") {
                if inCode {
                    blocks.append(.code(codeLines.joined(separator: "\n")))
                    codeLines.removeAll(keepingCapacity: true)
                    inCode = false
                } else {
                    flushParagraph()
                    inCode = true
                }
                continue
            }
            if inCode {
                codeLines.append(line)
                continue
            }
            if trimmed.isEmpty {
                flushParagraph()
                continue
            }
            if let heading = parseHeading(trimmed) {
                flushParagraph()
                blocks.append(.heading(heading.0, heading.1))
                continue
            }
            if trimmed.hasPrefix("> ") || trimmed == ">" {
                flushParagraph()
                let content = trimmed.count > 2 ? String(trimmed.dropFirst(2)) : ""
                blocks.append(.quote(content))
                continue
            }
            if let item = parseListItem(line) {
                flushParagraph()
                blocks.append(.listItem(item.0, item.1, item.2))
                continue
            }
            paragraphLines.append(line)
        }

        if inCode {
            blocks.append(.code(codeLines.joined(separator: "\n")))
        } else {
            flushParagraph()
        }
        return blocks
    }

    private static func parseHeading(_ trimmed: String) -> (Int, String)? {
        let hashes = trimmed.prefix { $0 == "#" }.count
        guard (1...6).contains(hashes),
              trimmed.dropFirst(hashes).first == " "
        else { return nil }
        return (hashes, String(trimmed.dropFirst(hashes + 1)))
    }

    private static func parseListItem(_ line: String) -> (Int, String, String)? {
        let leadingSpaces = line.prefix { $0 == " " || $0 == "\t" }.reduce(0) { $0 + ($1 == "\t" ? 2 : 1) }
        let rest = line.drop { $0 == " " || $0 == "\t" }
        let indent = leadingSpaces / 2
        if rest.hasPrefix("- ") || rest.hasPrefix("* ") {
            return (indent, "•", String(rest.dropFirst(2)))
        }
        let digits = rest.prefix { $0.isNumber }
        if !digits.isEmpty, rest.dropFirst(digits.count).hasPrefix(". ") {
            return (indent, "\(digits).", String(rest.dropFirst(digits.count + 2)))
        }
        return nil
    }
}

/// A command or a path, as typed.
struct CodeBlock: View {
    let text: String
    var lines: Int? = nil

    var body: some View {
        Text(verbatim: text)
            .font(Theme.Fonts.code)
            .foregroundStyle(Theme.onSurface)
            .lineLimit(lines)
            .textSelection(.enabled)
            .padding(.horizontal, Theme.Space.m)
            .padding(.vertical, Theme.Space.s)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
    }
}
