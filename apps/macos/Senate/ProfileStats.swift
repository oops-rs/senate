import SenateCore
import SwiftUI

/// The person's activity on this Mac, on the profile, the way a code host
/// shows a year of contributions: how many things they did in the last
/// year over a full year of days (with the streak), the year's headline
/// numbers, then an overview: the hours of the day they work, the
/// committees and repos they spend it on.
///
/// Cheap to keep on screen: it reads nothing observable from the store in
/// its body (the core's state ticks pass it by); the year is asked for
/// once, and again only while the history is still being read; its cells
/// are worked out once per report, not per frame; the heatmap and the hours
/// are each one `Canvas`, and hovering redraws only the one hovered.
struct ProfileStats: View {
    let store: CoreStore
    @State private var year: StatsReport?
    @State private var cells: [Heatmap.Cell] = []
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.l) {
            HStack(alignment: .center, spacing: Theme.Space.s) {
                Text(verbatim: L("stats.title"))
                    .font(.system(size: 17, weight: .semibold))
                    .accessibilityAddTraits(.isHeader)
                if let year, year.currentStreak > 0 {
                    StreakPill(current: year.currentStreak, longest: year.longestStreak)
                }
                Spacer(minLength: 0)
            }
            if let error {
                Text(verbatim: error).foregroundStyle(Theme.onSurfaceVariant)
            } else if let year {
                if year.indexing { Indexing(report: year) }
                Panel(title: L("stats.year_count", Int64(Self.activities(year.days))),
                      note: L("stats.streaks", Int64(year.currentStreak), Int64(year.longestStreak)),
                      prominent: true) {
                    Heatmap(cells: cells)
                }
                Headline(days: year.days)
                if Self.activities(year.days) == 0 && year.days.allSatisfy({ $0.activeSecs == 0 }) {
                    Text(verbatim: L("stats.empty"))
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .padding(.horizontal, Theme.Space.s)
                } else {
                    VStack(alignment: .leading, spacing: Theme.Space.m) {
                        Text(verbatim: L("stats.overview"))
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(Theme.onSurface)
                            .accessibilityAddTraits(.isHeader)
                        ViewThatFits(in: .horizontal) {
                            HStack(alignment: .top, spacing: Theme.Space.m) { overview(year) }
                            VStack(alignment: .leading, spacing: Theme.Space.m) { overview(year) }
                        }
                    }
                }
                ForEach(year.notes, id: \.self) { note in
                    Text(verbatim: note).font(Theme.Fonts.meta).foregroundStyle(Theme.onSurfaceVariant)
                }
            } else {
                ProgressView().controlSize(.small)
            }
        }
        .font(Theme.Fonts.text)
        .foregroundStyle(Theme.onSurface)
        .frame(maxWidth: .infinity, alignment: .leading)
        .task { await load() }
    }

    @ViewBuilder private func overview(_ report: StatsReport) -> some View {
        Panel(title: L("stats.top_committees")) {
            Ranked(ranks: report.topCommittees, tint: Theme.committee) { store.place = .committee($0) }
        }
        .frame(minWidth: 220, maxWidth: .infinity)
        Panel(title: L("stats.top_repos")) { Ranked(ranks: report.topRepos, tint: Theme.primary) }
            .frame(minWidth: 220, maxWidth: .infinity)
        Panel(title: L("stats.hours")) { Hours(hours: report.hours) }
            .frame(minWidth: 300, maxWidth: .infinity)
    }

    /// What the person did, the count over the heatmap: the prompts they
    /// gave and the messages they posted.
    static func activities(_ days: [StatsDay]) -> UInt64 {
        days.reduce(0) { $0 + $1.prompts + $1.messages }
    }

    /// The year, once; while the history is still being read, again every
    /// few seconds, what is shown kept until new numbers replace it (and
    /// not replaced by the same ones, so nothing redraws for nothing).
    private func load() async {
        guard let core = store.core else { return }
        let tz = TimeZone.current.identifier
        while !Task.isCancelled {
            let today = Date()
            do {
                let next = try await core.stats(
                    from: StatsRange.day(today, minus: 364), to: StatsRange.day(today), tz: tz)
                if next != year {
                    cells = Heatmap.cells(next.days, through: today)
                    year = next
                }
                error = nil
            } catch {
                self.error = describe(error)
                return
            }
            guard year?.indexing == true else { return }
            try? await Task.sleep(for: .seconds(3))
        }
    }
}

/// Days as the core's stats name them.
enum StatsRange {
    nonisolated static func day(_ date: Date, minus days: Int = 0) -> String {
        let cal = Calendar.current
        let d = cal.date(byAdding: .day, value: -days, to: date) ?? date
        let c = cal.dateComponents([.year, .month, .day], from: d)
        return String(format: "%04d-%02d-%02d", c.year ?? 0, c.month ?? 0, c.day ?? 0)
    }
}

// MARK: - Surfaces

/// A quiet raised surface of the stats: a title (and a note), then its
/// content.
private struct Panel<Content: View>: View {
    let title: String
    var note: String?
    /// The title as the surface's heading (the year's count), not a label.
    var prominent = false
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            HStack(alignment: .firstTextBaseline) {
                Text(verbatim: title)
                    .font(prominent ? .system(size: 13, weight: .semibold) : Theme.Fonts.label)
                    .foregroundStyle(prominent ? Theme.onSurface : Theme.onSurfaceVariant)
                    .monospacedDigit()
                    .accessibilityAddTraits(.isHeader)
                Spacer(minLength: Theme.Space.s)
                if let note {
                    Text(verbatim: note)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                }
            }
            content
        }
        .padding(Theme.Space.l)
        .frame(maxWidth: .infinity, alignment: .topLeading)
        .background(Theme.container, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(Theme.outline.opacity(0.5), lineWidth: 0.5)
        }
    }
}

/// The current streak, the longest in its tooltip.
private struct StreakPill: View {
    let current: UInt32
    let longest: UInt32

    var body: some View {
        Label(L("stats.streak_pill", Int64(current)), systemImage: "flame.fill")
            .font(Theme.Fonts.chip)
            .foregroundStyle(Theme.attention)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(Theme.attentionContainer, in: Capsule())
            .help(L("stats.streaks", Int64(current), Int64(longest)))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(L("stats.streak_pill", Int64(current)))
            .accessibilityValue(L("stats.streaks", Int64(current), Int64(longest)))
    }
}

// MARK: - Headline numbers

/// Five numbers for the year, each a tile.
struct Headline: View {
    let days: [StatsDay]

    var body: some View {
        let sum = { (k: KeyPath<StatsDay, UInt64>) in days.reduce(0) { $0 + $1[keyPath: k] } }
        let tiles: [(symbol: String, value: String, label: String)] = [
            ("clock.fill", Self.duration(sum(\.activeSecs)), L("stats.active")),
            ("rectangle.stack.fill", String(sum(\.sessions)), L("stats.sessions")),
            ("text.bubble.fill", String(sum(\.prompts)), L("stats.prompts")),
            ("hammer.fill", String(sum(\.toolCalls)), L("stats.tool_calls")),
            ("bubble.left.and.bubble.right.fill", String(sum(\.messages)), L("stats.messages")),
        ]
        // One strip of five when it fits; else a grid of them.
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 0) {
                ForEach(Array(tiles.enumerated()), id: \.offset) { i, tile in
                    if i > 0 {
                        Rectangle()
                            .fill(Theme.outline)
                            .frame(width: 0.5, height: 36)
                            .padding(.horizontal, Theme.Space.m)
                    }
                    Self.tile(symbol: tile.symbol, value: tile.value, label: tile.label)
                }
            }
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 104), spacing: Theme.Space.l, alignment: .leading)],
                      alignment: .leading, spacing: Theme.Space.m) {
                ForEach(tiles, id: \.label) { tile in
                    Self.tile(symbol: tile.symbol, value: tile.value, label: tile.label)
                }
            }
        }
        .padding(.horizontal, Theme.Space.l)
        .padding(.vertical, Theme.Space.m + 2)
        .background(Theme.container, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .strokeBorder(Theme.outline.opacity(0.5), lineWidth: 0.5)
        }
    }

    /// A number large, what it counts above it with its symbol.
    private static func tile(symbol: String, value: String, label: String) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            Label {
                Text(verbatim: label)
            } icon: {
                Image(systemName: symbol).foregroundStyle(Theme.primary)
            }
            .font(Theme.Fonts.meta)
            .foregroundStyle(Theme.onSurfaceVariant)
            .lineLimit(1)
            Text(verbatim: value)
                .font(.system(size: 22, weight: .semibold, design: .rounded))
                .monospacedDigit()
                .lineLimit(1)
                .contentTransition(.numericText())
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }

    static func duration(_ secs: UInt64) -> String {
        let h = secs / 3600, m = (secs % 3600) / 60
        return h > 0 ? "\(h)h \(m)m" : "\(m)m"
    }
}

// MARK: - Heatmap

/// A day a square, a week a column (Monday at the top), darker the longer
/// the person was active; a year, or half of one when narrow. One `Canvas`:
/// the months over the columns, the weekdays beside the rows; the hovered
/// day outlined, with its date, active time and sessions.
struct Heatmap: View {
    /// The year's days, worked out once per report (`cells(_:through:)`).
    let cells: [Cell]
    @State private var width: CGFloat = 0
    @State private var hovered: Int?

    private static let gap: CGFloat = 3
    private static let gutter: CGFloat = 28
    private static let monthRow: CGFloat = 16

    /// Where each day sits, for the width given.
    private struct Geometry {
        let weeks: Int
        let firstWeek: Int
        let side: CGFloat

        init(width: CGFloat, lastWeek: Int) {
            weeks = width > 0 && width < 520 ? 26 : 53
            firstWeek = lastWeek - weeks + 1
            let fit = (width - Heatmap.gutter + Heatmap.gap) / CGFloat(weeks) - Heatmap.gap
            side = min(18, max(7, fit.isFinite ? fit : 11))
        }

        var height: CGFloat { Heatmap.monthRow + 7 * (side + Heatmap.gap) - Heatmap.gap }

        func rect(week: Int, weekday: Int) -> CGRect {
            CGRect(x: Heatmap.gutter + CGFloat(week - firstWeek) * (side + Heatmap.gap),
                   y: Heatmap.monthRow + CGFloat(weekday) * (side + Heatmap.gap),
                   width: side, height: side)
        }
    }

    var body: some View {
        let geometry = Geometry(width: width, lastWeek: cells.last?.week ?? 0)
        let top = cells.lazy.map(\.secs).max() ?? 0
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            Canvas { context, size in draw(&context, geometry, top: top, width: size.width) }
                .frame(maxWidth: .infinity, alignment: .leading)
                .frame(height: geometry.height)
                .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width = $0 }
                .onContinuousHover { phase in
                    switch phase {
                    case let .active(point): hovered = index(at: point, geometry)
                    case .ended: hovered = nil
                    }
                }
                .overlay(alignment: .topLeading) {
                    if let hovered, cells.indices.contains(hovered) {
                        let cell = cells[hovered]
                        let rect = geometry.rect(week: cell.week, weekday: cell.weekday)
                        Tip(text: Self.tip(cell))
                            .fixedSize()
                            .position(x: min(max(rect.midX, 90), max(width - 90, 90)), y: rect.minY - 14)
                            .allowsHitTesting(false)
                    }
                }
            HStack(spacing: 4) {
                Spacer()
                Text(verbatim: L("stats.less"))
                ForEach([0, 0.3, 0.5, 0.75, 1.0], id: \.self) { level in
                    RoundedRectangle(cornerRadius: 2.5)
                        .fill(level == 0 ? Theme.containerHigh : Theme.primary.opacity(level))
                        .frame(width: 10, height: 10)
                }
                Text(verbatim: L("stats.more"))
            }
            .font(.system(size: 10))
            .foregroundStyle(Theme.onSurfaceVariant)
            .accessibilityHidden(true)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(L("stats.heatmap"))
        .accessibilityValue(summary)
    }

    private func draw(_ context: inout GraphicsContext, _ g: Geometry, top: UInt64, width: CGFloat) {
        func label(_ s: String) -> Text {
            Text(verbatim: s).font(.system(size: 10)).foregroundStyle(Theme.onSurfaceVariant)
        }
        // The weekdays: Monday, Wednesday, Friday.
        let weekdays = Calendar.current.shortWeekdaySymbols
        for (row, symbol) in [(0, 1), (2, 3), (4, 5)] where weekdays.indices.contains(symbol) {
            let y = Self.monthRow + CGFloat(row) * (g.side + Self.gap) + g.side / 2
            context.draw(label(weekdays[symbol]), at: CGPoint(x: 0, y: y), anchor: .leading)
        }
        let months = Calendar.current.shortMonthSymbols
        var lastLabelX = -CGFloat.infinity
        let hover = hovered.flatMap { cells.indices.contains($0) ? cells[$0].id : nil }
        for cell in cells where cell.week >= g.firstWeek {
            let rect = g.rect(week: cell.week, weekday: cell.weekday)
            // A month's name over the column of its first Monday, when
            // there is room for it.
            if cell.weekday == 0, cell.dayOfMonth <= 7, rect.minX - lastLabelX > 26, rect.minX + 24 <= width,
               months.indices.contains(cell.month - 1) {
                context.draw(label(months[cell.month - 1]), at: CGPoint(x: rect.minX, y: 0), anchor: .topLeading)
                lastLabelX = rect.minX
            }
            let color = cell.secs == 0 ? Theme.containerHigh : Theme.primary.opacity(Self.level(cell.secs, top))
            let path = Path(roundedRect: rect, cornerRadius: max(2, g.side * 0.22), style: .continuous)
            context.fill(path, with: .color(color))
            if cell.id == hover {
                context.stroke(path.strokedPath(.init(lineWidth: 1.5)), with: .color(Theme.onSurface))
            }
        }
    }

    /// The day under the pointer.
    private func index(at point: CGPoint, _ g: Geometry) -> Int? {
        let step = g.side + Self.gap
        let x = point.x - Self.gutter, y = point.y - Self.monthRow
        guard x >= 0, y >= 0, let first = cells.first else { return nil }
        let column = Int(x / step), row = Int(y / step)
        guard row < 7, x - CGFloat(column) * step <= g.side, y - CGFloat(row) * step <= g.side else { return nil }
        let offset = (g.firstWeek + column) * 7 + row - (first.week * 7 + first.weekday)
        return cells.indices.contains(offset) ? offset : nil
    }

    /// Four steps of colour, by how the day compares with the busiest.
    static func level(_ secs: UInt64, _ top: UInt64) -> Double {
        guard top > 0 else { return 0 }
        let r = Double(secs) / Double(top)
        return r > 0.75 ? 1 : r > 0.5 ? 0.75 : r > 0.25 ? 0.5 : 0.3
    }

    struct Cell: Identifiable, Equatable {
        let id: String
        let week: Int
        let weekday: Int
        let secs: UInt64
        var sessions: UInt64 = 0

        /// 1–12, from the date.
        var month: Int { Int(id.dropFirst(5).prefix(2)) ?? 0 }
        var dayOfMonth: Int { Int(id.suffix(2)) ?? 0 }
    }

    /// Every day of the year through `through`, those without activity
    /// at zero; weeks counted from the Monday of the first.
    static func cells(_ days: [StatsDay], through: Date) -> [Cell] {
        var cal = Calendar(identifier: .gregorian)
        cal.firstWeekday = 2
        let end = cal.startOfDay(for: through)
        guard let first = cal.date(byAdding: .day, value: -364, to: end),
              let start = cal.dateInterval(of: .weekOfYear, for: first)?.start else { return [] }
        var byDay: [String: (secs: UInt64, sessions: UInt64)] = [:]
        for d in days {
            let old = byDay[d.date] ?? (0, 0)
            byDay[d.date] = (old.secs + d.activeSecs, old.sessions + d.sessions)
        }
        var out: [Cell] = []
        out.reserveCapacity(371)
        var day = first
        while day <= end {
            let key = StatsRange.day(day)
            let offset = cal.dateComponents([.day], from: start, to: day).day ?? 0
            let found = byDay[key]
            out.append(Cell(id: key, week: offset / 7, weekday: offset % 7, secs: found?.secs ?? 0,
                            sessions: found?.sessions ?? 0))
            guard let next = cal.date(byAdding: .day, value: 1, to: day) else { break }
            day = next
        }
        return out
    }

    private static let parser: DateFormatter = {
        let f = DateFormatter()
        f.calendar = Calendar(identifier: .gregorian)
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyy-MM-dd"
        return f
    }()

    /// `Tue, 24 Nov · 1h 2m active · 3 sessions`.
    static func tip(_ cell: Cell) -> String {
        let date = parser.date(from: cell.id)
            .map { $0.formatted(.dateTime.weekday(.abbreviated).day().month(.abbreviated)) } ?? cell.id
        guard cell.secs > 0 || cell.sessions > 0 else { return L("stats.day_idle", date) }
        return L("stats.day_tip", date, Headline.duration(cell.secs), Int64(cell.sessions))
    }

    /// The days active of all, the time in all, and the busiest day.
    private var summary: String {
        let active = cells.filter { $0.secs > 0 }
        guard let best = active.max(by: { $0.secs < $1.secs }) else { return L("stats.empty") }
        let total = active.reduce(0) { $0 + $1.secs }
        let date = Self.parser.date(from: best.id)
            .map { $0.formatted(.dateTime.weekday(.wide).day().month(.wide)) } ?? best.id
        return L("stats.heatmap_summary", Int64(active.count), Int64(cells.count), Headline.duration(total),
                 date, Headline.duration(best.secs))
    }
}

/// What the pointer is over, floating above it.
private struct Tip: View {
    let text: String

    var body: some View {
        Text(verbatim: text)
            .font(Theme.Fonts.meta.weight(.medium))
            .monospacedDigit()
            .foregroundStyle(Theme.onSurface)
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            .overlay {
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(Theme.outline.opacity(0.6), lineWidth: 0.5)
            }
            .shadow(color: .black.opacity(0.12), radius: 4, y: 1)
    }
}

// MARK: - Hours

/// When in the day the person works: a bar an hour, one `Canvas`; the
/// busiest hour full strength, the hovered one told.
private struct Hours: View {
    let hours: [UInt64]
    @State private var width: CGFloat = 0
    @State private var hovered: Int?

    private static let plot: CGFloat = 84
    private static let axis: CGFloat = 16
    private static let gap: CGFloat = 3

    var body: some View {
        let top = hours.max() ?? 0
        let peak = top > 0 ? hours.firstIndex(of: top) : nil
        Canvas { context, size in
            let bar = max(2, (size.width - 23 * Self.gap) / 24)
            for (hour, count) in hours.prefix(24).enumerated() {
                let x = CGFloat(hour) * (bar + Self.gap)
                let h = top > 0 ? max(count > 0 ? 3 : 0, Self.plot * CGFloat(count) / CGFloat(top)) : 0
                // The track, then the bar.
                let track = CGRect(x: x, y: 0, width: bar, height: Self.plot)
                context.fill(Path(roundedRect: track, cornerRadius: min(3, bar / 2)),
                             with: .color(Theme.containerHigh.opacity(0.6)))
                if h > 0 {
                    let rect = CGRect(x: x, y: Self.plot - h, width: bar, height: h)
                    let strong = hour == hovered || (hovered == nil && hour == peak)
                    context.fill(Path(roundedRect: rect, cornerRadius: min(3, bar / 2)),
                                 with: .color(Theme.primary.opacity(strong ? 1 : 0.55)))
                }
                if hour % 6 == 0 || hour == 23 {
                    let text = Text(verbatim: String(format: "%02d", hour))
                        .font(.system(size: 10)).foregroundStyle(Theme.onSurfaceVariant)
                    context.draw(text, at: CGPoint(x: x + bar / 2, y: Self.plot + 4), anchor: .top)
                }
            }
        }
        .frame(maxWidth: .infinity)
        .frame(height: Self.plot + Self.axis)
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width = $0 }
        .onContinuousHover { phase in
            switch phase {
            case let .active(point):
                let step = width / 24
                let hour = step > 0 ? Int(point.x / step) : -1
                hovered = (0..<min(24, hours.count)).contains(hour) && point.y <= Self.plot ? hour : nil
            case .ended: hovered = nil
            }
        }
        .overlay(alignment: .topLeading) {
            if let hovered, hours.indices.contains(hovered) {
                let step = width / 24
                Tip(text: L("stats.hour_tip", String(format: "%02d:00", hovered), Int64(hours[hovered])))
                    .fixedSize()
                    .position(x: min(max(step * (CGFloat(hovered) + 0.5), 60), max(width - 60, 60)), y: -6)
                    .allowsHitTesting(false)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(L("stats.hours"))
        .accessibilityValue(summary)
    }

    private var summary: String {
        guard let top = hours.enumerated().max(by: { $0.element < $1.element }), top.element > 0 else {
            return L("stats.empty")
        }
        let total = hours.prefix(24).reduce(0, +)
        return L("stats.hours_summary", String(format: "%02d:00", top.offset), Int64(total))
    }
}

// MARK: - Ranked

/// The few things the person spent the most time on, each with a bar of its
/// share of the first; a committee opens when clicked.
private struct Ranked: View {
    let ranks: [StatsRank]
    let tint: Color
    var open: ((String) -> Void)?

    var body: some View {
        let shown = Array(ranks.prefix(5))
        let top = max(shown.first?.count ?? 1, 1)
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            if shown.isEmpty {
                Text(verbatim: "—").foregroundStyle(Theme.onSurfaceVariant)
            }
            ForEach(Array(shown.enumerated()), id: \.offset) { _, r in
                RankRow(rank: r, share: Double(r.count) / Double(top), tint: tint, open: open)
            }
        }
    }
}

private struct RankRow: View {
    let rank: StatsRank
    let share: Double
    let tint: Color
    let open: ((String) -> Void)?
    @State private var hovered = false

    var body: some View {
        let row = VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline) {
                Text(verbatim: rank.name)
                    .font(Theme.Fonts.row.weight(.medium))
                    .foregroundStyle(open != nil && hovered ? tint : Theme.onSurface)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Spacer(minLength: Theme.Space.s)
                Text(verbatim: Headline.duration(rank.count))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .monospacedDigit()
            }
            Capsule()
                .fill(Theme.containerHigh)
                .frame(height: 4)
                .overlay(alignment: .leading) {
                    GeometryReader { g in
                        Capsule().fill(tint.opacity(0.85)).frame(width: max(4, g.size.width * share))
                    }
                }
        }
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        if let open {
            Button { open(rank.name) } label: { row }
                .buttonStyle(.plain)
                .onHover { hovered = $0 }
                .help(L("committees.open", rank.name))
        } else {
            row
        }
    }
}

/// The history is still being read: what is shown is partial.
private struct Indexing: View {
    let report: StatsReport

    var body: some View {
        HStack(spacing: Theme.Space.s) {
            if let done = report.indexed, let total = report.total, total > 0 {
                ProgressView(value: Double(done), total: Double(total)).frame(width: 120)
                Text(verbatim: L("stats.indexing_progress", Int64(done), Int64(total)))
            } else {
                ProgressView().controlSize(.small)
                Text(verbatim: L("stats.indexing"))
            }
        }
        .font(Theme.Fonts.meta)
        .foregroundStyle(Theme.onSurfaceVariant)
    }
}
