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
    @MainActor static func main() throws {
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
                try render(name, AppointmentDetail(card: card) { _ in fatalError() })
            }
            let review = AppointmentReview(snapshot: "", pending: false, enabled: false,
                committees: [.init(committee: "senate", chair: zh ? "Orion · 待确认" : "Orion · will appoint",
                                    authority: zh ? "目前仅协调" : "Currently coordinates only",
                                    secretaries: ["Mira · Alex #124"])], joints: ["Commons · senate, sins"])
            let overview = AppointmentOverview(key: "demo", machine: "Studio", canEnable: !zh,
                presenceRequired: true, enabled: false, pending: false, scopes: [])
            try render("review", AppointmentReviewDetail(review: review, overview: overview) { fatalError() })
        }
    }
}
