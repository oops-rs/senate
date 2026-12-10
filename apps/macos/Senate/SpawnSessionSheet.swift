import AppKit
import SwiftUI
import SenateCore

/// What the sidebar's quick spawn starts a session on.
struct SpawnTarget: Identifiable, Equatable {
    let committee: String
    var id: String { committee }
}

/// A new hosted session on this Mac, from a committee's `+` in the sidebar:
/// a launch profile or a runtime, the committee (filled in), a directory, a
/// name and a first prompt. Started as the person (the daemon's spawn);
/// once this machine lists it, its page opens.
struct SpawnSessionSheet: View {
    let store: CoreStore
    let target: SpawnTarget
    @Environment(\.dismiss) private var dismiss

    @State private var profiles: [LaunchProfileView] = []
    @State private var profile = ""
    @State private var runtime = "claude"
    @State private var committee = ""
    @State private var cwd = ""
    @State private var alias = ""
    @State private var prompt = ""
    @State private var starting = false
    @State private var failure: String?

    private var committees: [String] {
        var all = store.roster.map(\.committee)
        for g in store.state.groups { if let c = g.committee, !all.contains(c) { all.append(c) } }
        if !all.contains(target.committee) { all.append(target.committee) }
        return all.sorted()
    }

    private var ready: Bool {
        !committee.isEmpty && !cwd.trimmingCharacters(in: .whitespaces).isEmpty && !starting && store.state.online
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(verbatim: L("spawn.title", committee.isEmpty ? target.committee : committee))
                .font(Theme.Fonts.heading)
                .padding([.horizontal, .top], Theme.Space.l)
                .padding(.bottom, Theme.Space.s)
            Form {
                Section {
                    Picker(L("spawn.profile"), selection: $profile) {
                        Text(verbatim: L("spawn.no_profile")).tag("")
                        ForEach(profiles, id: \.name) { p in
                            Text(verbatim: "\(p.name) · \(p.runtime)").tag(p.name)
                        }
                    }
                    if profile.isEmpty {
                        Picker(L("spawn.runtime"), selection: $runtime) {
                            Text(verbatim: "Claude Code").tag("claude")
                            Text(verbatim: "Codex").tag("codex")
                            Text(verbatim: "Antigravity").tag("agy")
                        }
                    } else if let note = profiles.first(where: { $0.name == profile })?.note, !note.isEmpty {
                        Text(verbatim: note)
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                }
                Section {
                    Picker(L("spawn.committee"), selection: $committee) {
                        ForEach(committees, id: \.self) { Text(verbatim: $0).tag($0) }
                    }
                    HStack(spacing: Theme.Space.xs) {
                        TextField(L("spawn.directory"), text: $cwd, prompt: Text(verbatim: L("spawn.directory_placeholder")))
                            .font(Theme.Fonts.code)
                        let dirs = store.sessionDirectories
                        if !dirs.isEmpty {
                            Menu {
                                ForEach(dirs, id: \.self) { dir in Button(dir) { cwd = dir } }
                            } label: {
                                Image(systemName: "clock")
                            }
                            .menuIndicator(.hidden)
                            .fixedSize()
                            .help(L("spawn.recent"))
                            .accessibilityLabel(L("spawn.recent"))
                        }
                        Button(L("spawn.choose")) { choose() }
                    }
                }
                Section {
                    TextField(L("spawn.alias"), text: $alias, prompt: Text(verbatim: L("spawn.optional")))
                    TextField(L("spawn.prompt"), text: $prompt, prompt: Text(verbatim: L("spawn.optional")), axis: .vertical)
                        .lineLimit(2...6)
                }
            }
            .formStyle(.grouped)
            .frame(minHeight: 330)
            if let failure {
                Text(verbatim: failure)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.danger)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, Theme.Space.l)
            }
            HStack(spacing: Theme.Space.s) {
                Spacer()
                if starting { ProgressView().controlSize(.small) }
                Button(L("link.cancel")) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button(L("spawn.start")) { start() }
                    .keyboardShortcut(.defaultAction)
                    .buttonStyle(.borderedProminent)
                    .disabled(!ready)
            }
            .padding(Theme.Space.l)
        }
        .frame(width: 460)
        .task {
            if committee.isEmpty { committee = target.committee }
            if cwd.isEmpty {
                let here = store.state.groups.first { $0.committee == target.committee }?.sessions.first?.dir
                cwd = here ?? store.sessionDirectories.first ?? ""
            }
            profiles = await store.launchProfiles()
        }
    }

    private func choose() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        if !cwd.isEmpty { panel.directoryURL = URL(fileURLWithPath: cwd, isDirectory: true) }
        if panel.runModal() == .OK, let url = panel.url { cwd = url.path }
    }

    private func start() {
        starting = true
        failure = nil
        Task {
            let spawned = await store.spawnSession(
                committee: committee,
                profile: profile.isEmpty ? nil : profile,
                runtime: profile.isEmpty ? runtime : nil,
                cwd: cwd,
                alias: alias.trimmingCharacters(in: .whitespaces).isEmpty ? nil : alias.trimmingCharacters(in: .whitespaces),
                prompt: prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : prompt
            )
            starting = false
            guard let spawned else {
                failure = store.actionError
                return
            }
            store.folded.remove(committee)
            dismiss()
            await store.openWhenListed(spawned.sessionId)
        }
    }
}
