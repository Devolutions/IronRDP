import Combine
import SwiftUI

struct RunningApp: Identifiable {
    let id: pid_t
    let bundleIdentifier: String
    let bundleURL: URL?
    let name: String
    let isHidden: Bool
    let icon: NSImage

    var canQuit: Bool {
        bundleIdentifier.lowercased() != "com.apple.finder"
    }

    @MainActor
    static func current() -> [RunningApp] {
        let selfBundle = Bundle.main.bundleIdentifier
        let selfPid = ProcessInfo.processInfo.processIdentifier
        return NSWorkspace.shared.runningApplications.compactMap { app in
            guard !app.isTerminated,
                  app.activationPolicy == .regular,
                  app.processIdentifier > 0,
                  app.processIdentifier != selfPid,
                  let identifier = app.bundleIdentifier,
                  !identifier.isEmpty,
                  identifier != selfBundle,
                  !identifier.contains(where: { $0.isNewline || $0 == "\t" }) else { return nil }
            let name = app.localizedName
                ?? app.bundleURL?.deletingPathExtension().lastPathComponent
                ?? identifier
            let icon = app.icon
                ?? app.bundleURL.map { NSWorkspace.shared.icon(forFile: $0.path) }
                ?? NSImage(size: NSSize(width: 36, height: 36))
            return RunningApp(
                id: app.processIdentifier,
                bundleIdentifier: identifier,
                bundleURL: app.bundleURL?.resolvingSymlinksInPath(),
                name: name,
                isHidden: app.isHidden,
                icon: icon
            )
        }
        .sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
    }
}

struct Application: Identifiable {
    let id: URL
    let bundleIdentifier: String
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
        bundleIdentifier = identifier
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
    private static let workspaceNotifications = Publishers.MergeMany([
        NSWorkspace.didLaunchApplicationNotification,
        NSWorkspace.didTerminateApplicationNotification,
        NSWorkspace.didHideApplicationNotification,
        NSWorkspace.didUnhideApplicationNotification,
        NSWorkspace.didActivateApplicationNotification,
    ].map { NSWorkspace.shared.notificationCenter.publisher(for: $0) })

    @State private var runningApps: [RunningApp] = []
    @State private var applications: [Application] = []
    @State private var query = ""
    @State private var status = "Loading applications…"
    @State private var opening = false
    @FocusState private var focused: Bool

    private var isPathQuery: Bool {
        (query as NSString).expandingTildeInPath.hasPrefix("/")
    }

    private var runningMatches: [RunningApp] {
        guard !isPathQuery else { return [] }
        return runningApps.filter { query.isEmpty || $0.name.localizedStandardContains(query) }
    }

    private var installedMatches: [Application] {
        let path = (query as NSString).expandingTildeInPath
        if path.hasPrefix("/") {
            return [Application(URL(fileURLWithPath: path))].compactMap { $0 }
        }
        let activeBundles = Set(runningApps.map { $0.bundleIdentifier.lowercased() })
        return applications.filter {
            !activeBundles.contains($0.bundleIdentifier.lowercased())
                && (query.isEmpty || $0.name.localizedStandardContains(query))
        }
    }

    var body: some View {
        let active = runningMatches
        let installed = installedMatches
        let hasResults = !active.isEmpty || !installed.isEmpty
        VStack(spacing: 0) {
            TextField("Search applications or enter a full .app path", text: $query)
                .textFieldStyle(.roundedBorder)
                .focused($focused)
                .onSubmit {
                    if let app = active.first {
                        openRunning(app)
                    } else if let app = installed.first {
                        open(app)
                    }
                }
                .onChange(of: query) { status = "" }
                .padding()
            Divider()
            List {
                if !active.isEmpty {
                    Section("Running") {
                        ForEach(active) { app in
                            HStack(spacing: 12) {
                                Button { openRunning(app) } label: {
                                    HStack(spacing: 12) {
                                        Image(nsImage: app.icon)
                                            .resizable().frame(width: 36, height: 36)
                                        VStack(alignment: .leading) {
                                            HStack(spacing: 6) {
                                                Text(app.name).font(.headline)
                                                Circle().fill(.green).frame(width: 7, height: 7)
                                            }
                                            Text(app.isHidden ? "Hidden" : "Running")
                                                .font(.caption).foregroundStyle(.secondary)
                                        }
                                        Spacer()
                                        if app.id == active.first?.id {
                                            Image(systemName: "return").foregroundStyle(.secondary)
                                        }
                                    }
                                    .padding(.vertical, 4)
                                    .contentShape(Rectangle())
                                }
                                .buttonStyle(.plain)
                                .disabled(opening)
                                if app.canQuit {
                                    Button("Quit") { quit(app) }
                                        .buttonStyle(.bordered)
                                        .controlSize(.small)
                                        .disabled(opening)
                                }
                            }
                        }
                    }
                }
                if !installed.isEmpty {
                    Section("Applications") {
                        ForEach(installed) { app in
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
                                    if active.isEmpty && app.id == installed.first?.id {
                                        Image(systemName: "return").foregroundStyle(.secondary)
                                    }
                                }
                                .padding(.vertical, 4)
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .disabled(opening)
                        }
                    }
                }
            }
            .listStyle(.plain)
            .id(query)
            Divider()
            Text(status.isEmpty ? (hasResults ? "Click an app or press Return to open the first result" : "No matching applications") : status)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(12)
        }
        .frame(minWidth: 400, minHeight: 300)
        .task {
            focused = true
            runningApps = RunningApp.current()
            applications = await Task.detached { Application.installed() }.value
            status = ""
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didBecomeKeyNotification)) { _ in
            focused = true
            runningApps = RunningApp.current()
        }
        .onReceive(Self.workspaceNotifications) { _ in
            runningApps = RunningApp.current()
        }
    }

    private func open(_ app: Application) {
        openBundle(at: app.id, name: app.name)
    }

    private func openRunning(_ app: RunningApp) {
        guard !opening else { return }
        if let running = NSRunningApplication(processIdentifier: app.id), running.isHidden {
            running.unhide()
        }
        if let url = app.bundleURL {
            openBundle(at: url, name: app.name)
            return
        }
        guard let running = NSRunningApplication(processIdentifier: app.id), !running.isTerminated else {
            runningApps = RunningApp.current()
            status = "\(app.name) is no longer running"
            return
        }
        running.activate(options: [.activateAllWindows])
        FileHandle.standardOutput.write(Data("\(app.id)\t\(app.bundleIdentifier)\n".utf8))
        query = ""
        status = "Activated \(app.name)"
    }

    private func openBundle(at url: URL, name: String) {
        guard !opening else { return }
        opening = true
        status = "Opening \(name)…"
        NSWorkspace.shared.openApplication(at: url, configuration: .init()) { running, error in
            DispatchQueue.main.async {
                opening = false
                guard let running, running.processIdentifier > 0, let identifier = running.bundleIdentifier,
                      !identifier.contains(where: { $0.isNewline || $0 == "\t" }) else {
                    status = error?.localizedDescription ?? "Cannot identify the process for \(name)"
                    return
                }
                FileHandle.standardOutput.write(Data("\(running.processIdentifier)\t\(identifier)\n".utf8))
                runningApps = RunningApp.current()
                query = ""
                status = "Opened \(name)"
            }
        }
    }

    private func quit(_ app: RunningApp) {
        guard app.canQuit, let running = NSRunningApplication(processIdentifier: app.id) else {
            runningApps = RunningApp.current()
            return
        }
        if running.terminate() {
            status = "Quitting \(app.name)…"
        } else {
            status = "macOS refused to quit \(app.name)"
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
