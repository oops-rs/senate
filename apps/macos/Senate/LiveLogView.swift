import AppKit
import SwiftUI

/// The daemon's log (`senated.log` in the Senate home), live, in a window
/// of its own: monospaced, following the end as lines arrive, with Clear
/// and Copy. Opened from Settings; no Terminal.app.
struct LiveLogView: View {
    static let windowID = "live-log"

    let store: CoreStore
    @State private var tail = LogTail()
    @State private var follow = true

    private var path: String? {
        store.senateHome.flatMap { $0.isEmpty ? nil : LogTail.path(home: $0) }
    }

    var body: some View {
        Group {
            if path == nil || tail.missing {
                ContentUnavailableView {
                    Label(L("livelog.missing"), systemImage: "doc.text.magnifyingglass")
                } description: {
                    Text(verbatim: L("livelog.missing_detail", path ?? LogTail.fileName))
                }
            } else {
                lines
            }
        }
        .frame(minWidth: 480, minHeight: 280)
        .background(Theme.surface)
        .navigationTitle(L("livelog.title"))
        .navigationSubtitle(path ?? "")
        .toolbar {
            ToolbarItemGroup(placement: .primaryAction) {
                Toggle(isOn: $follow) {
                    Label(L("livelog.follow"), systemImage: "arrow.down.to.line")
                }
                .help(L("livelog.follow"))
                Button { copy() } label: {
                    Label(L("livelog.copy"), systemImage: "doc.on.doc")
                }
                .help(L("livelog.copy"))
                .disabled(tail.lines.isEmpty)
                Button { tail.clear() } label: {
                    Label(L("livelog.clear"), systemImage: "trash")
                }
                .help(L("livelog.clear"))
                .disabled(tail.lines.isEmpty)
            }
        }
        .task(id: path) {
            guard let path else { return }
            await tail.run(path: path)
        }
    }

    private var lines: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 1) {
                    ForEach(tail.lines) { line in
                        Text(verbatim: line.text)
                            .font(.system(size: 11, design: .monospaced))
                            .foregroundStyle(Theme.onSurface)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .id(line.id)
                    }
                }
                .padding(.horizontal, Theme.Space.m)
                .padding(.vertical, Theme.Space.s)
            }
            .defaultScrollAnchor(.bottom)
            .onChange(of: tail.lines.last?.id) { _, last in
                guard follow, let last else { return }
                proxy.scrollTo(last, anchor: .bottom)
            }
            .onChange(of: follow) { _, on in
                guard on, let last = tail.lines.last?.id else { return }
                proxy.scrollTo(last, anchor: .bottom)
            }
        }
        .accessibilityIdentifier("live-log")
    }

    private func copy() {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(tail.text, forType: .string)
    }
}

/// Follows a growing file: its last part at first, then each line added.
/// Starts over when the file is truncated or replaced (log rotation).
@MainActor @Observable
final class LogTail {
    struct Line: Identifiable, Equatable {
        let id: Int
        let text: String
    }

    static let fileName = "senated.log"
    /// The most lines kept: older ones drop off the top.
    static let maxLines = 5000
    /// How much of an existing file is read at first.
    nonisolated static let initialBytes: UInt64 = 128 * 1024
    static let interval = Duration.milliseconds(500)

    private(set) var lines: [Line] = []
    private(set) var missing = false
    @ObservationIgnored private var offset: UInt64 = 0
    @ObservationIgnored private var partial = ""
    @ObservationIgnored private var nextId = 0

    static func path(home: String) -> String {
        (home as NSString).appendingPathComponent(fileName)
    }

    var text: String { lines.map(\.text).joined(separator: "\n") }

    /// Empties the window (the file stays as it is).
    func clear() {
        lines = []
        partial = ""
    }

    /// Reads `path` until cancelled.
    func run(path: String) async {
        lines = []
        partial = ""
        offset = 0
        var first = true
        while !Task.isCancelled {
            let from = offset
            let initial = first
            let read = await Task.detached { Self.read(path: path, from: from, initial: initial) }.value
            if let read {
                missing = false
                if read.restarted { partial = "" }
                offset = read.offset
                append(read.data, dropFirstPartial: read.skippedHead)
                first = false
            } else {
                missing = true
                offset = 0
            }
            try? await Task.sleep(for: Self.interval)
        }
    }

    /// Adds what was read, line by line; an unfinished last line waits for
    /// the rest.
    func append(_ data: Data, dropFirstPartial: Bool = false) {
        guard !data.isEmpty else { return }
        var chunk = partial + String(decoding: data, as: UTF8.self)
        if dropFirstPartial, let newline = chunk.firstIndex(of: "\n") {
            // Started mid-file: the first line is cut.
            chunk = String(chunk[chunk.index(after: newline)...])
        }
        var parts = chunk.components(separatedBy: "\n")
        partial = parts.removeLast()
        guard !parts.isEmpty else { return }
        var added = lines
        for part in parts {
            added.append(Line(id: nextId, text: part.hasSuffix("\r") ? String(part.dropLast()) : part))
            nextId += 1
        }
        if added.count > Self.maxLines { added.removeFirst(added.count - Self.maxLines) }
        lines = added
    }

    struct Read: Sendable {
        var data: Data
        var offset: UInt64
        /// The file is shorter than read before: read from its start.
        var restarted: Bool
        /// Reading began mid-file, so the first line is partial.
        var skippedHead: Bool
    }

    /// What `path` holds past `offset`; nil while there is no such file.
    nonisolated static func read(path: String, from offset: UInt64, initial: Bool) -> Read? {
        guard let handle = FileHandle(forReadingAtPath: path) else { return nil }
        defer { try? handle.close() }
        guard let size = try? handle.seekToEnd() else { return nil }
        var start = offset
        var restarted = false
        var skippedHead = false
        if size < offset {
            start = 0
            restarted = true
        }
        if initial && size > initialBytes {
            start = size - initialBytes
            skippedHead = true
        }
        guard size > start else { return Read(data: Data(), offset: size, restarted: restarted, skippedHead: false) }
        do {
            try handle.seek(toOffset: start)
            let data = try handle.read(upToCount: Int(size - start)) ?? Data()
            return Read(data: data, offset: start + UInt64(data.count), restarted: restarted, skippedHead: skippedHead)
        } catch {
            return nil
        }
    }
}
