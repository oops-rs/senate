import SwiftUI

/// Looks up `key` in the main bundle's string catalog, falling back to
/// `fallback` until the key is added to `Localizable.xcstrings`.
nonisolated func LFallback(_ key: String, _ fallback: String, _ args: CVarArg...) -> String {
    let format = Bundle.main.localizedString(forKey: key, value: fallback, table: nil)
    guard !args.isEmpty else { return format }
    return withVaList(args) { NSString(format: format, locale: Locale.current, arguments: $0) as String }
}

/// Top-trailing toolbar button that toggles a detail page's floating summary card.
struct SummaryToggleButton: View {
    @Binding var isPresented: Bool
    var hasAttention = false

    var body: some View {
        Button {
            withAnimation(.easeOut(duration: 0.16)) {
                isPresented.toggle()
            }
        } label: {
            Label(
                LFallback("summary.toggle", "Info"),
                systemImage: isPresented ? "info.circle.fill" : "info.circle"
            )
            .overlay(alignment: .topTrailing) {
                if hasAttention && !isPresented {
                    Circle()
                        .fill(Theme.attention)
                        .frame(width: 6, height: 6)
                        .offset(x: 2, y: -1)
                }
            }
        }
        .help(LFallback("summary.toggle_help", "Toggle summary panel"))
        .accessibilityLabel(LFallback("summary.toggle", "Info"))
        .accessibilityValue(isPresented ? "expanded" : "collapsed")
    }
}

/// A top-trailing floating rounded card overlay for lower-frequency metadata,
/// hidden by default and dismissible on toggle or Escape.
struct FloatingSummaryPanel<Content: View>: View {
    let title: String
    @Binding var isPresented: Bool
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: Theme.Space.s) {
                Text(verbatim: title)
                    .font(Theme.Fonts.heading)
                    .foregroundStyle(Theme.onSurface)
                Spacer(minLength: 0)
                Button {
                    withAnimation(.easeOut(duration: 0.14)) {
                        isPresented = false
                    }
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .frame(width: 22, height: 22)
                        .background(Theme.containerHigh, in: Circle())
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .help(LFallback("summary.close", "Close"))
                .accessibilityLabel(LFallback("summary.close", "Close"))
            }
            .padding(.horizontal, Theme.Space.l)
            .padding(.vertical, Theme.Space.m)

            Divider()

            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Space.m) {
                    content
                }
                .padding(Theme.Space.l)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxHeight: 420)
        }
        .frame(width: 340)
        .background(Theme.bright, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .overlay {
            RoundedRectangle(cornerRadius: Theme.Radius.card)
                .strokeBorder(Theme.outline, lineWidth: 0.75)
                .allowsHitTesting(false)
        }
        .shadow(color: .black.opacity(0.14), radius: 18, y: 6)
        .padding(.top, Theme.Space.s)
        .padding(.trailing, Theme.Space.m)
        .background {
            Button("") {
                withAnimation(.easeOut(duration: 0.14)) {
                    isPresented = false
                }
            }
            .keyboardShortcut(.cancelAction)
            .frame(width: 0, height: 0)
            .opacity(0)
            .accessibilityHidden(true)
        }
        .transition(.opacity.combined(with: .scale(scale: 0.97, anchor: .topTrailing)))
    }
}

/// One labeled metadata row inside a `FloatingSummaryPanel`.
struct SummaryRow<Content: View>: View {
    let label: String
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(verbatim: label)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
            content
                .font(Theme.Fonts.row)
                .foregroundStyle(Theme.onSurface)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// A labeled metadata value with an inline copy button and brief confirmation state.
struct SummaryCopyRow: View {
    let label: String
    let value: String
    var monospaced = false
    var truncateMiddle = false
    @State private var copied = false

    var body: some View {
        SummaryRow(label: label) {
            HStack(alignment: .center, spacing: Theme.Space.xs) {
                Text(verbatim: value)
                    .font(monospaced ? Theme.Fonts.code : Theme.Fonts.row)
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(truncateMiddle ? 1 : 2)
                    .truncationMode(truncateMiddle ? .middle : .tail)
                    .textSelection(.enabled)
                Spacer(minLength: 4)
                Button {
                    Mentions.copyText(value)
                    copied = true
                    Task {
                        try? await Task.sleep(for: .seconds(1.4))
                        copied = false
                    }
                } label: {
                    Image(systemName: copied ? "checkmark" : "doc.on.doc")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(copied ? Theme.success : Theme.onSurfaceVariant)
                        .frame(width: 22, height: 22)
                        .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 6))
                        .contentShape(RoundedRectangle(cornerRadius: 6))
                }
                .buttonStyle(.plain)
                .help(copied ? LFallback("summary.copied", "Copied") : LFallback("summary.copy", "Copy"))
                .accessibilityLabel(LFallback("summary.copy", "Copy") + " " + label)
            }
        }
    }
}
