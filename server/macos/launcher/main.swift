import SwiftUI

struct Application: Identifiable {
    let id: URL
    let name: String
    @MainActor private static let icons = NSCache<NSURL, NSImage>()

    @MainActor var icon: NSImage {
        if let cached = Self.icons.object(forKey: id as NSURL) { return cached }
        let image = NSWorkspace.shared.icon(forFile: id.path)
        Self.icons.setObject(image, forKey: id as NSURL)
        return image
    }

    init?(_ url: URL) {
        guard url.pathExtension.lowercased() == "app",
              let bundle = Bundle(url: url), bundle.executableURL != nil,
              let identifier = bundle.bundleIdentifier,
              identifier != Bundle.main.bundleIdentifier else { return nil }
        id = url
        name = (bundle.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String)
            ?? url.deletingPathExtension().lastPathComponent
    }

    static func installed() -> [Application] {
        let files = FileManager.default
        let roots = files.urls(for: .applicationDirectory, in: [.localDomainMask, .userDomainMask, .systemDomainMask])
            + [URL(fileURLWithPath: "/System/Library/CoreServices/Applications")]
        var urls = Set([URL(fileURLWithPath: "/System/Library/CoreServices/Finder.app")])
        for root in roots {
            guard let entries = files.enumerator(at: root, includingPropertiesForKeys: [],
                                                 options: [.skipsHiddenFiles, .skipsPackageDescendants]) else { continue }
            for case let url as URL in entries where url.pathExtension.lowercased() == "app" {
                urls.insert(url.resolvingSymlinksInPath())
            }
        }
        return urls.compactMap(Application.init).sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
    }
}

struct Launcher: View {
    @State private var applications: [Application] = []
    @State private var query = ""
    @State private var status = "Loading applications…"
    @State private var opening = false
    @FocusState private var focused: Bool

    private var matches: [Application] {
        let path = (query as NSString).expandingTildeInPath
        if path.hasPrefix("/") {
            return [Application(URL(fileURLWithPath: path))].compactMap { $0 }
        }
        return applications.filter { query.isEmpty || $0.name.localizedStandardContains(query) }
    }

    var body: some View {
        let results = matches
        VStack(spacing: 0) {
            TextField("Search applications or enter a full .app path", text: $query)
                .textFieldStyle(.roundedBorder)
                .focused($focused)
                .onSubmit { if let app = results.first { open(app) } }
                .onChange(of: query) { status = "" }
                .padding()
            Divider()
            List(results) { app in
                Button { open(app) } label: {
                    HStack(spacing: 12) {
                        Image(nsImage: app.icon)
                            .resizable().frame(width: 36, height: 36)
                        VStack(alignment: .leading) {
                            Text(app.name).font(.headline)
                            Text(app.id.path).font(.caption).foregroundStyle(.secondary)
                                .lineLimit(1).truncationMode(.middle)
                        }
                        Spacer()
                        if app.id == results.first?.id {
                            Image(systemName: "return").foregroundStyle(.secondary)
                        }
                    }
                    .padding(.vertical, 4)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .disabled(opening)
            }
            .listStyle(.plain)
            .id(query)
            Divider()
            Text(status.isEmpty ? (results.isEmpty ? "No matching applications" : "Click an app or press Return to open the first result") : status)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(12)
        }
        .frame(minWidth: 400, minHeight: 300)
        .task {
            focused = true
            applications = await Task.detached { Application.installed() }.value
            status = ""
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didBecomeKeyNotification)) { _ in
            focused = true
        }
    }

    private func open(_ app: Application) {
        guard !opening else { return }
        opening = true
        status = "Opening \(app.name)…"
        NSWorkspace.shared.openApplication(at: app.id, configuration: .init()) { running, error in
            DispatchQueue.main.async {
                opening = false
                guard let running, running.processIdentifier > 0, let identifier = running.bundleIdentifier,
                      !identifier.contains(where: { $0.isNewline || $0 == "\t" }) else {
                    status = error?.localizedDescription ?? "Cannot identify the process for \(app.name)"
                    return
                }
                FileHandle.standardOutput.write(Data("\(running.processIdentifier)\t\(identifier)\n".utf8))
                query = ""
                status = "Opened \(app.name)"
            }
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    private let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 540, height: 540),
                                  styleMask: [.titled, .closable, .miniaturizable, .resizable],
                                  backing: .buffered, defer: false)

    func applicationDidFinishLaunching(_ notification: Notification) {
        window.title = "Mac Apps"
        window.contentView = NSHostingView(rootView: Launcher())
        window.center()
        show()
        FileHandle.standardOutput.write(Data("ready\n".utf8))
        // The server owns the other end of stdin, so a server exit also closes the launcher.
        DispatchQueue.global().async {
            while readLine() == "show" {
                DispatchQueue.main.async { self.show() }
            }
            DispatchQueue.main.async { NSApp.terminate(nil) }
        }
    }

    private func show() {
        avoidModalPanels()
        window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    // RemoteApp captures the launcher without other apps' panels, but those panels still intercept input.
    private func avoidModalPanels() {
        guard let screen = NSScreen.screens.first,
              let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                                       kCGNullWindowID) as? [[String: Any]] else { return }
        let panels = windows.compactMap { entry -> CGRect? in
            guard entry[kCGWindowLayer as String] as? Int == NSWindow.Level.modalPanel.rawValue,
                  let bounds = entry[kCGWindowBounds as String] as? NSDictionary,
                  var rect = CGRect(dictionaryRepresentation: bounds) else { return nil }
            // Quartz measures from the top of the main screen, AppKit from the bottom.
            rect.origin.y = screen.frame.maxY - rect.maxY
            return rect
        }
        let frame = window.frame
        guard panels.contains(where: frame.intersects) else { return }
        for panel in panels {
            let candidates = [
                frame.offsetBy(dx: panel.maxX - frame.minX, dy: 0),
                frame.offsetBy(dx: panel.minX - frame.maxX, dy: 0),
                frame.offsetBy(dx: 0, dy: panel.minY - frame.maxY),
                frame.offsetBy(dx: 0, dy: panel.maxY - frame.minY)
            ]
            if let clear = candidates.first(where: { candidate in
                screen.visibleFrame.contains(candidate) && !panels.contains(where: candidate.intersects)
            }) {
                window.setFrameOrigin(clear.origin)
                return
            }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

let app = NSApplication.shared
let delegate = AppDelegate()
app.delegate = delegate
app.setActivationPolicy(.regular)
app.run()
