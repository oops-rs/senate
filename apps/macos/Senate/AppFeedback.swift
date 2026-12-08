import SwiftUI

struct AppToast: Identifiable {
    enum Kind {
        case info, warning, error

        var symbol: String {
            switch self {
            case .info: "info.circle"
            case .warning: "exclamationmark.triangle"
            case .error: "exclamationmark.circle"
            }
        }

        var color: Color {
            switch self {
            case .info: Theme.primary
            case .warning: Theme.attention
            case .error: .red
            }
        }
    }

    let kind: Kind
    let message: String
    let id = UUID()
}

struct AppToastView: View {
    let toast: AppToast
    let dismiss: () -> Void
    @State private var remaining: Duration = .seconds(6)
    @State private var deadline: ContinuousClock.Instant? = .now + .seconds(6)

    var body: some View {
        HStack(spacing: Theme.Space.s) {
            Image(systemName: toast.kind.symbol)
                .foregroundStyle(toast.kind.color)
                .accessibilityHidden(true)
            Text(verbatim: toast.message)
                .font(Theme.Fonts.text)
                .lineLimit(2)
            if toast.kind == .error {
                action("feedback.copy", symbol: "doc.on.doc") { Mentions.copyText(toast.message) }
            }
            action("a11y.dismiss", symbol: "xmark", perform: dismiss)
        }
        .padding(.leading, Theme.Space.m)
        .padding(.trailing, Theme.Space.s)
        .padding(.vertical, Theme.Space.xs)
        .background(.regularMaterial, in: Capsule())
        .overlay { Capsule().strokeBorder(.quaternary, lineWidth: 0.5).allowsHitTesting(false) }
        .shadow(color: .black.opacity(0.15), radius: 8, y: 3)
        .contentShape(Capsule())
        .onHover { hovering in
            if hovering, let deadline {
                remaining = max(.zero, ContinuousClock.now.duration(to: deadline))
                self.deadline = nil
            } else if !hovering, deadline == nil {
                deadline = .now + remaining
            }
        }
        .task(id: deadline) { [deadline] in
            guard let deadline else { return }
            do { try await ContinuousClock().sleep(until: deadline) } catch { return }
            guard !Task.isCancelled, self.deadline == deadline else { return }
            dismiss()
        }
    }

    private func action(_ key: String, symbol: String, perform: @escaping () -> Void) -> some View {
        Button(action: perform) {
            Image(systemName: symbol)
                .frame(width: 24, height: 24)
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .help(L(key))
        .accessibilityLabel(L(key))
    }
}

struct CoreWarningToolbarItem: View {
    let store: CoreStore
    let message: String
    @State private var showing = false

    var body: some View {
        Button { showing.toggle() } label: {
            Label(L("feedback.core_warning"), systemImage: "exclamationmark.triangle")
                .foregroundStyle(Theme.attention)
        }
        .help(L("feedback.core_warning"))
        .popover(isPresented: $showing, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: Theme.Space.m) {
                Text(verbatim: L("feedback.core_warning"))
                    .font(.headline)
                ViewThatFits(in: .vertical) {
                    warningText.fixedSize(horizontal: false, vertical: true)
                    ScrollView { warningText }
                }
                .frame(maxHeight: 180, alignment: .topLeading)
                HStack {
                    Button(L("feedback.copy")) { Mentions.copyText(message) }
                    Spacer()
                    Button(L("feedback.retry")) {
                        showing = false
                        store.refresh()
                    }
                    Button(L("a11y.dismiss")) {
                        showing = false
                        store.dismissCoreError()
                    }
                }
            }
            .padding(Theme.Space.l)
            .frame(width: 360)
        }
    }

    private var warningText: some View {
        Text(verbatim: message)
            .textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}
