import AppKit
import PhotosUI
import SwiftUI

/// The name and picture the person sets in this app: kept by the app on
/// this Mac (the name in its settings, the picture as a small round PNG in
/// Application Support), shown in the sidebar's foot, the account popover
/// and the profile page. Their Senate handle is not changed by it.
@MainActor
@Observable
final class LocalProfile {
    /// What to call them here; nil: their Senate handle.
    private(set) var displayName: String?
    /// Their picture, already round; nil: their initial.
    private(set) var picture: NSImage?

    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private let folder: URL
    private static let nameKey = "profile.displayName"
    static let side: CGFloat = 256

    init(defaults: UserDefaults = .standard, folder: URL? = nil) {
        self.defaults = defaults
        self.folder = folder ?? FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Senate", isDirectory: true)
        displayName = defaults.string(forKey: Self.nameKey).flatMap { $0.isEmpty ? nil : $0 }
        picture = NSImage(contentsOf: pictureURL)
    }

    private var pictureURL: URL { folder.appendingPathComponent("avatar.png") }

    /// The name shown: theirs here, else the Senate's.
    func name(_ handle: String?) -> String { displayName ?? handle ?? "Senate" }

    func setName(_ name: String) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        displayName = trimmed.isEmpty ? nil : String(trimmed.prefix(60))
        defaults.set(displayName, forKey: Self.nameKey)
    }

    /// Take a picture from a file.
    func setPicture(from url: URL) throws {
        guard let source = NSImage(contentsOf: url) else { throw CocoaError(.fileReadCorruptFile) }
        try setPicture(source)
    }

    /// Take a picture from image data (a photo the picker handed over).
    func setPicture(data: Data) throws {
        guard let source = NSImage(data: data), source.size.width > 0, source.size.height > 0 else {
            throw CocoaError(.fileReadCorruptFile)
        }
        try setPicture(source)
    }

    /// Cropped to its centre square, drawn in a circle, at 256 points;
    /// stored and shown.
    func setPicture(_ source: NSImage) throws {
        let round = Self.round(source)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        guard let tiff = round.tiffRepresentation, let bitmap = NSBitmapImageRep(data: tiff),
              let png = bitmap.representation(using: .png, properties: [:]) else {
            throw CocoaError(.fileWriteUnknown)
        }
        try png.write(to: pictureURL, options: .atomic)
        picture = round
    }

    func removePicture() {
        try? FileManager.default.removeItem(at: pictureURL)
        picture = nil
    }

    static func round(_ source: NSImage) -> NSImage {
        let size = source.size
        let edge = min(size.width, size.height)
        let crop = NSRect(x: (size.width - edge) / 2, y: (size.height - edge) / 2, width: edge, height: edge)
        let out = NSImage(size: NSSize(width: side, height: side))
        out.lockFocus()
        NSGraphicsContext.current?.imageInterpolation = .high
        NSBezierPath(ovalIn: NSRect(x: 0, y: 0, width: side, height: side)).addClip()
        source.draw(in: NSRect(x: 0, y: 0, width: side, height: side), from: crop, operation: .copy, fraction: 1)
        out.unlockFocus()
        return out
    }
}

/// Edit the name and picture this app shows for the person, laid out like
/// the system's account sheets: the picture centred on top (itself the
/// button that opens Photos, a small badge on it to remove it, Files in its
/// menu), the name under it.
struct ProfileEditor: View {
    let profile: LocalProfile
    let handle: String
    let done: () -> Void
    @State private var name = ""
    @State private var error: String?
    @State private var photo: PhotosPickerItem?

    var body: some View {
        VStack(spacing: Theme.Space.l) {
            Text(verbatim: L("profile.edit_title"))
                .font(Theme.Fonts.heading)
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityAddTraits(.isHeader)
            AvatarPicker(name: name.isEmpty ? handle : name, picture: profile.picture, photo: $photo,
                         files: chooseFile, remove: { profile.removePicture() })
                .padding(.vertical, Theme.Space.xs)
            VStack(alignment: .leading, spacing: Theme.Space.xs) {
                Text(verbatim: L("profile.display_name")).font(Theme.Fonts.label)
                TextField(handle, text: $name)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { save() }
                Text(verbatim: L("profile.local_note", handle))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.top, 2)
            }
            if let error {
                Text(verbatim: error)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.danger)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            HStack {
                Spacer()
                Button(L("desk.cancel")) { done() }
                    .keyboardShortcut(.cancelAction)
                Button(L("profile.done")) { save() }
                    .keyboardShortcut(.defaultAction)
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 400)
        .onAppear { name = profile.displayName ?? "" }
        .onChange(of: photo) { _, item in
            guard let item else { return }
            Task { await take(item) }
        }
    }

    private func save() {
        profile.setName(name)
        done()
    }

    /// The photo picked: its data, made the picture.
    private func take(_ item: PhotosPickerItem) async {
        defer { photo = nil }
        do {
            guard let data = try await item.loadTransferable(type: Data.self) else {
                throw CocoaError(.fileReadNoSuchFile)
            }
            try profile.setPicture(data: data)
            error = nil
        } catch {
            self.error = describe(error)
        }
    }

    private func chooseFile() {
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [.image]
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            try profile.setPicture(from: url)
            error = nil
        } catch {
            self.error = describe(error)
        }
    }
}

/// The picture as its own picker: a click opens Photos; on hover a dark
/// scrim with a camera says so; its menu also offers Files; when a picture
/// is set, a small badge on its corner removes it.
private struct AvatarPicker: View {
    let name: String
    let picture: NSImage?
    @Binding var photo: PhotosPickerItem?
    let files: () -> Void
    let remove: () -> Void
    @State private var hovered = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private static let size: CGFloat = 88

    var body: some View {
        // The picker's label is a Sendable closure: it gets copies.
        let lit = hovered, size = Self.size, outline = Theme.outline
        PhotosPicker(selection: $photo, matching: .images) {
            Avatar(name: name, online: nil, size: size, picture: picture)
                .overlay {
                    Circle()
                        .fill(.black.opacity(lit ? 0.42 : 0))
                        .overlay {
                            Image(systemName: "camera.fill")
                                .font(.system(size: 22, weight: .medium))
                                .foregroundStyle(.white)
                                .opacity(lit ? 1 : 0)
                        }
                }
                .overlay { Circle().strokeBorder(outline.opacity(0.6), lineWidth: 0.5) }
                .shadow(color: .black.opacity(0.12), radius: 6, y: 2)
                .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .animation(.easeOut(duration: 0.15), value: hovered)
        .help(L("profile.picture_change"))
        .accessibilityLabel(L("profile.picture_change"))
        .accessibilityHint(L("profile.picture_hint"))
        .accessibilityIdentifier("profile-picture")
        .contextMenu {
            Button(L("profile.picture_files"), action: files)
            if picture != nil {
                Button(L("profile.picture_remove"), role: .destructive, action: remove)
            }
        }
        .overlay(alignment: .topTrailing) {
            if picture != nil {
                Button(action: remove) {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 20))
                        .symbolRenderingMode(.palette)
                        .foregroundStyle(.white, Color(nsColor: .systemGray))
                        .background(Circle().fill(Color(nsColor: .windowBackgroundColor)).padding(1))
                }
                .buttonStyle(.plain)
                .offset(x: 2, y: -2)
                .help(L("profile.picture_remove"))
                .accessibilityLabel(L("profile.picture_remove"))
                .accessibilityIdentifier("profile-picture-remove")
                .transition(reduceMotion ? .opacity : .scale.combined(with: .opacity))
            }
        }
        .animation(.easeOut(duration: 0.15), value: picture != nil)
        .frame(maxWidth: .infinity)
    }
}
