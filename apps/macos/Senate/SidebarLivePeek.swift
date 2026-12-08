import AppKit
import SenateCore
import SwiftUI

struct SidebarArrivals {
    var committees: Set<String> = []
    var sessions: [String: Set<String>] = [:]

    var isEmpty: Bool { committees.isEmpty && sessions.isEmpty }

    init(previous: [SessionGroup], visible: [SessionGroup]) {
        let oldGroups = Set(previous.map(\.id))
        let oldSessions = Set(previous.flatMap(\.sessions).map(\.sessionId))
        for group in visible {
            if !oldGroups.contains(group.id) { committees.insert(group.id) }
            let added = Set(group.sessions.map(\.sessionId)).subtracting(oldSessions)
            if !added.isEmpty { sessions[group.id] = added }
        }
    }
}

/// Reveal the label in place, with a colored edge that sweeps across it.
/// The modifier leaves the row's layout, accessibility and hit region intact.
struct SidebarArrivalSweep: ViewModifier {
    let arrival: ContinuousClock.Instant?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var position = 1.0

    private var edge: LinearGradient {
        LinearGradient(
            colors: [Color(red: 56/255, green: 189/255, blue: 248/255),
                     Color(red: 168/255, green: 85/255, blue: 247/255),
                     Color(red: 245/255, green: 158/255, blue: 11/255)],
            startPoint: .leading, endPoint: .trailing
        )
    }

    func body(content: Content) -> some View {
        if let arrival, !reduceMotion {
            sweep(content, at: arrival)
        } else {
            content
        }
    }

    private func sweep(_ content: Content, at arrival: ContinuousClock.Instant) -> some View {
        content
            .mask(alignment: .leading) {
                Rectangle().scaleEffect(x: position, y: 1, anchor: .leading)
            }
            .overlay {
                GeometryReader { geometry in
                    edge
                        .frame(width: geometry.size.width * 0.28)
                        .offset(x: geometry.size.width * (position * 1.28 - 0.28))
                }
                .clipped()
                .mask { content }
                .accessibilityHidden(true)
                .allowsHitTesting(false)
            }
            .task(id: arrival) {
                guard arrival.duration(to: .now) < .seconds(1) else {
                    position = 1
                    return
                }
                position = 0
                // Separate the initial mask from its animation transaction.
                do { try await Task.sleep(for: .milliseconds(16)) } catch { return }
                withAnimation(.easeInOut(duration: 0.7)) { position = 1 }
            }
    }
}

/// Observe interactions inside the sidebar without taking the first responder
/// or intercepting the event. Scrolling counts as interacting too.
struct SidebarPeekInteraction: NSViewRepresentable {
    let onInteraction: () -> Void

    func makeNSView(context: Context) -> Probe {
        let view = Probe()
        view.onInteraction = onInteraction
        return view
    }

    func updateNSView(_ view: Probe, context: Context) {
        view.onInteraction = onInteraction
    }

    static func dismantleNSView(_ view: Probe, coordinator: ()) {
        view.stop()
    }

    final class Probe: NSView {
        var onInteraction: (() -> Void)?
        private var monitor: Any?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            stop()
            guard window != nil else { return }
            monitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown, .scrollWheel]) {
                [weak self] event in
                MainActor.assumeIsolated {
                    if let self, let window = self.window, event.window === window,
                       self.visibleRect.contains(self.convert(event.locationInWindow, from: nil)) {
                        self.onInteraction?()
                    }
                }
                return event
            }
        }

        func stop() {
            if let monitor { NSEvent.removeMonitor(monitor) }
            monitor = nil
        }
    }
}
