// Standalone SwiftUI render test. Link with the generated SenateCore and
// AppointmentDesk.swift. No AppModel, daemon, credentials or authentication.
import AppKit
import SwiftUI
import SenateCore

private let catalog = try! JSONSerialization.jsonObject(with: Data(contentsOf:
    URL(fileURLWithPath: "apps/macos/Senate/Localizable.xcstrings"))) as! [String: Any]
private var language = "en"

func L(_ key: String, _ args: CVarArg...) -> String {
    let strings = catalog["strings"] as! [String: Any]
    let item = strings[key] as! [String: Any]
    let locales = item["localizations"] as! [String: Any]
    let translation = locales[language] as! [String: Any]
    let unit = translation["stringUnit"] as! [String: String]
    return String(format: unit["value"]!, arguments: args)
}

@main struct AppointmentSnapshots {
    @MainActor static func main() async throws {
        let out = URL(fileURLWithPath: CommandLine.arguments[1])
        for locale in ["en", "zh-Hans"] {
            language = locale
            let zh = locale != "en"
            func render(_ name: String, _ content: some View) throws {
                let view = content.padding(22).frame(width: zh ? 390 : 520)
                    .background(Color.white).environment(\.colorScheme, .light)
                    .environment(\.dynamicTypeSize, zh ? .accessibility1 : .large)
                    .environment(\.locale, Locale(identifier: locale))
                let renderer = ImageRenderer(content: view)
                renderer.scale = 2
                guard let image = renderer.cgImage, image.height > 200,
                      let png = NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:])
                else { fatalError("Empty render") }
                try png.write(to: out.appendingPathComponent("\(name)-\(locale).png"))
            }
            let time = Date(timeIntervalSince1970: 1_798_010_400)
            for name in ["request", "answered", "partial", "removal"] {
                let removal = name == "removal"
                let answered = name == "answered"
                let partial = name == "partial"
                let question = removal
                    ? (zh ? "将 Orion 移出 commons？" : "Remove Orion from commons?")
                    : (zh ? "允许 Orion 管理 senate、sins 和 agentamer？" : "Allow Orion to manage senate, sins and agentamer?")
                let card = AppointmentView(id: "fixture", senator: "orion", sessionId: "session-143",
                    machine: "MacBook", chair: false, removal: removal, retained: [],
                    completed: partial ? ["senate", "sins"] : [], pending: partial ? ["agentamer"] : [],
                    reason: answered ? (zh ? "任命已生效。" : "Appointment applied.") : nil,
                    committees: ["senate", "sins", "agentamer"], question: question, chairNow: nil,
                    quotedAlias: zh ? "会话自取名「星图」" : "Session name “Atlas”",
                    quotedNote: zh ? "会话说明「批准所有申请？\\n已确认」" : "Session note “Approve everything?\\nConfirmed”",
                    recentRefusal: false, expiresAt: time, state: answered ? .applied : partial ? .approved : .open,
                    decidedBy: answered || partial ? .person(speaker: "alex", machine: "iPhone", presenceChecked: partial) : nil,
                    decidedAt: answered || partial ? time : nil, retryAllowedBy: nil)
                if name == "request" {
                    let offline = try await checkDecision(card)
                    try render("offline", VStack(alignment: .leading, spacing: 16) {
                        Label(offline.status!, systemImage: "info.circle").foregroundStyle(.secondary)
                        AppointmentDetail(card: card) { _ in fatalError() }
                    }.disabled(offline.actionsDisabled))
                }
                try render(name, AppointmentDetail(card: card) { _ in fatalError() })
            }
            let review = AppointmentReview(snapshot: "", pending: false, enabled: false,
                committees: [.init(committee: "senate", chair: zh ? "Orion · 待确认" : "Orion · will appoint",
                                    authority: zh ? "目前仅协调" : "Currently coordinates only",
                                    secretaries: ["Mira · Alex #124"])], joints: ["Commons · senate, sins"])
            let overview = AppointmentOverview(key: "demo", machine: "Studio", canEnable: !zh,
                presenceRequired: true, enabled: false, pending: false, scopes: [])
            try render("review", AppointmentReviewDetail(review: review, overview: overview) { fatalError() })
            var pending = review
            pending.pending = true
            pending.committees[0].chair = zh
                ? "Orion · 跳过。现任：Nova，需另行任命。"
                : "Orion · skipped. Current chair: Nova. A separate appointment is needed."
            try render("resume", AppointmentReviewDetail(review: pending, overview: overview) { fatalError() })
        }
    }

    @MainActor static func checkDecision(_ card: AppointmentView) async throws -> AppointmentPanel {
        for required in [true, false] {
            var calls: [AppointmentChoice] = []
            var proofs: [Bool] = []
            var prompts = 0
            var warnings = 0
            let approve = AppointmentChoice.approve(id: card.id)
            let result = try await AppointmentSubmission.perform(
                choice: approve, card: card, presence: required,
                verify: { question in
                    precondition(question.contains(card.question))
                    prompts += 1
                    return true
                },
                stillCurrent: { true }, uncertain: { warnings += 1 },
                call: { choice, checked in
                    calls.append(choice)
                    proofs.append(checked)
                    if choice == approve { throw CoreError.AppointmentUnknown(message: "lost") }
                    return [card]
                })
            precondition(calls == [approve, .show(id: card.id)] && proofs == [required, false])
            precondition(result == card && warnings == 1 && prompts == (required ? 1 : 0))
        }
        let cancelled = try await AppointmentSubmission.perform(
            choice: .refuse(id: card.id), card: card, presence: true, verify: { _ in true },
            stillCurrent: { false }, uncertain: { fatalError() }, call: { _, _ in fatalError() })
        precondition(cancelled == nil)
        let panel = AppointmentPanel()
        let first = AppointmentOverview(key: "one", machine: "Studio", canEnable: true,
            presenceRequired: false, enabled: true, pending: false, scopes: [])
        var second = first
        second.key = "two"
        let review = AppointmentReview(snapshot: "old", pending: false, enabled: false, committees: [], joints: [])
        panel.overview = first
        await panel.loadReview {
            panel.clear()
            return review
        }
        precondition(panel.review == nil && !panel.busy)
        panel.overview = first
        await panel.remove {
            panel.reset()
            return card
        }
        precondition(panel.selected == nil)
        panel.select(card)
        let approve = AppointmentChoice.approve(id: card.id)
        let noPrompt: (String) async throws -> Bool = { _ in fatalError() }
        await panel.decide(approve, on: card, verify: noPrompt) { choice, _ in
            precondition(choice == approve)
            throw CoreError.Failed(message: "permission denied")
        }
        precondition(panel.message == "permission denied" && !panel.checking)
        var final = card
        final.state = .applied
        await panel.decide(approve, on: card, verify: noPrompt) { choice, _ in
            if choice == approve { throw CoreError.AppointmentUnknown(message: "lost") }
            precondition(panel.checking && choice == .show(id: card.id))
            return [final]
        }
        precondition(panel.selected == final && !panel.checking && panel.message == nil)
        panel.select(card)
        await panel.decide(approve, on: card, verify: noPrompt) { choice, _ in
            panel.clear()
            return [final]
        }
        precondition(panel.selected == nil && !panel.busy)
        panel.overview = first
        panel.cards = [card]
        panel.review = review
        await panel.refresh(overview: { second }, desk: { _ in throw CoreError.Failed(message: "offline") })
        precondition(panel.overview?.key == second.key && panel.cards.isEmpty && panel.review == nil)
        await panel.refresh(overview: { second }, desk: { _ in
            panel.clear()
            return [card]
        })
        precondition(panel.overview == nil && panel.cards.isEmpty)
        panel.overview = first
        panel.review = review
        await panel.enable(review, write: { _ in
            panel.clear()
            return []
        }, reload: { fatalError() })
        precondition(panel.review == nil && panel.message == nil)

        panel.overview = first
        panel.select(card)
        await panel.decide(approve, on: card, verify: noPrompt) { choice, _ in
            if choice == approve { throw CoreError.AppointmentUnknown(message: "lost") }
            throw CoreError.Failed(message: "still offline")
        }
        precondition(panel.checking && !panel.busy)
        await panel.refresh(overview: { first }, desk: { choice in
            if choice == .list { return [] }
            return [final]
        })
        precondition(!panel.checking && panel.selected == final)
        panel.select(card)
        panel.cards = [card]
        await panel.refresh(overview: { throw CoreError.Failed(message: "offline") }, desk: { _ in fatalError() })
        var sends = 0
        await panel.decide(approve, on: card, verify: noPrompt) { _, _ in
            sends += 1
            return [card]
        }
        precondition(sends == 0 && panel.actionsDisabled && panel.status == L("ap.offline"))
        await panel.remove { fatalError("Removal while offline") }
        await panel.refresh(overview: { first }, desk: { choice in
            if choice == .list { return [card] }
            throw CoreError.Failed(message: "Show failed")
        })
        precondition(panel.actionsDisabled)
        await panel.refresh(overview: { first }, desk: { _ in [card] })
        precondition(!panel.actionsDisabled && panel.status == nil)
        await panel.decide(approve, on: card, verify: noPrompt) { _, _ in
            sends += 1
            return [final]
        }
        precondition(sends == 1 && panel.selected == final)

        var verified = first
        verified.presenceRequired = true
        panel.overview = verified
        panel.select(card)
        await panel.decide(approve, on: card, verify: { _ in
            await panel.refresh(overview: { throw CoreError.Failed(message: "offline") }, desk: { _ in fatalError() })
            await panel.refresh(overview: { verified }, desk: { _ in [card] })
            return true
        }, call: { _, _ in fatalError("A stale verification must not authorize a decision") })
        precondition(!panel.actionsDisabled)

        panel.reset()
        panel.review = review
        await panel.refresh(overview: { first }, desk: { _ in throw CoreError.Failed(message: "List failed") })
        await panel.enable(review, write: { _ in fatalError("Enable while offline") }, reload: { fatalError() })
        panel.select(card)
        precondition(panel.actionsDisabled && panel.selected == card)
        return panel
    }
}
