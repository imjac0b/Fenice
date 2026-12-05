import AppKit
import Foundation
import Observation

@MainActor
@Observable
final class PhoenixInstaller {
    struct Installed: Equatable {
        let url: URL
        /// The Phoenix host version Fenice installed, if Fenice installed it.
        let version: String?
    }

    enum State: Equatable {
        case idle
        case checking
        case working(status: String, fraction: Double?)
        case finished(String)
        case failed(String)
    }

    struct InstallError: LocalizedError {
        let errorDescription: String?
        init(_ message: String) { errorDescription = message }
    }

    static let applications = URL(filePath: "/Applications", directoryHint: .isDirectory)
    static let bundleNames = ["Discord Development.app", "Discord Phoenix.app"]
    private static let versionsKey = "installedVersions"

    let architecture = PhoenixInstaller.hostArchitecture()
    private(set) var latest: PhoenixRelease?
    private(set) var installed: Installed?
    private(set) var state: State = .idle
    private var task: Task<Void, Never>?

    var isBusy: Bool {
        switch state {
        case .checking, .working: true
        default: false
        }
    }

    var updateAvailable: Bool {
        guard let latest else { return false }
        return installed?.version != latest.version
    }

    init() {
        refreshInstalled()
    }

    // MARK: - Actions

    func checkForUpdates() {
        guard !isBusy else { return }
        state = .checking
        task = Task {
            do {
                latest = try await PhoenixManifest.latest(for: architecture)
                refreshInstalled()
                state = .idle
            } catch {
                state = .failed(error.localizedDescription)
            }
        }
    }

    func install() {
        guard !isBusy else { return }
        state = .working(status: "Looking up the latest Phoenix build…", fraction: nil)
        task = Task {
            do {
                let release = try await PhoenixManifest.latest(for: architecture)
                latest = release
                let apps = try await perform(release)
                remember(version: release.version, for: apps)
                refreshInstalled()
                state = .finished("Installed Discord Phoenix \(release.version).")
            } catch is CancellationError {
                state = .idle
            } catch let error as URLError where error.code == .cancelled {
                state = .idle
            } catch {
                state = .failed(error.localizedDescription)
            }
        }
    }

    func cancel() {
        task?.cancel()
    }

    func open() {
        guard let installed else { return }
        NSWorkspace.shared.openApplication(at: installed.url, configuration: .init())
    }

    func revealInFinder() {
        guard let installed else { return }
        NSWorkspace.shared.activateFileViewerSelecting([installed.url])
    }

    // MARK: - Install pipeline

    private func perform(_ release: PhoenixRelease) async throws -> [URL] {
        let fileManager = FileManager.default
        guard fileManager.isWritableFile(atPath: Self.applications.path) else {
            throw InstallError("Fenice can't write to /Applications. Sign in with an administrator account and try again.")
        }

        // Stage on the same volume as /Applications so the final move is a rename.
        let workspace = try fileManager.url(
            for: .itemReplacementDirectory, in: .userDomainMask, appropriateFor: Self.applications, create: true
        )
        defer { try? fileManager.removeItem(at: workspace) }

        let distro = workspace.appending(path: "full.distro")
        let tar = workspace.appending(path: "full.tar")
        let staging = workspace.appending(path: "app", directoryHint: .isDirectory)
        let size = release.size

        let report: @Sendable (String, Double?) -> Void = { [weak self] status, fraction in
            Task { @MainActor in
                guard let self, self.isBusy else { return }
                self.state = .working(status: status, fraction: fraction)
            }
        }

        report("Downloading Phoenix \(release.version)…", 0)
        try await PackageDownloader.download(release.url, expectedSize: size, to: distro) { written, total in
            report("Downloading Phoenix \(release.version)…", Double(written) / Double(max(total, 1)))
        }

        try await Task.detached(priority: .userInitiated) {
            report("Verifying and unpacking…", 0)
            let digest = try BrotliDecoder.decode(distro, to: tar) { consumed in
                report("Verifying and unpacking…", Double(consumed) / Double(max(size, 1)))
            }
            guard digest == release.sha256 else {
                throw InstallError("The downloaded package does not match Discord's SHA-256 digest.")
            }
            try? FileManager.default.removeItem(at: distro)

            try DesktopExtractor.extract(tar: tar, to: staging, architecture: release.architecture) { done, total, _ in
                report("Patching and extracting…", Double(done) / Double(max(total, 1)))
            }
            try? FileManager.default.removeItem(at: tar)
        }.value

        let bundles = try fileManager.contentsOfDirectory(at: staging, includingPropertiesForKeys: nil)
            .filter { $0.pathExtension == "app" }
        guard !bundles.isEmpty else { throw InstallError("No macOS .app bundle found in the package.") }

        try await Task.detached(priority: .userInitiated) {
            for bundle in bundles {
                report("Re-signing \(bundle.lastPathComponent)…", nil)
                try AdHocSigner.resign(bundle)
            }
        }.value

        try Task.checkCancellation()
        var installedApps: [URL] = []
        for bundle in bundles {
            let destination = Self.applications.appending(path: bundle.lastPathComponent, directoryHint: .isDirectory)
            report("Installing \(bundle.lastPathComponent)…", nil)
            try await quitRunningApp(at: destination)
            if fileManager.fileExists(atPath: destination.path) {
                _ = try fileManager.replaceItemAt(destination, withItemAt: bundle)
            } else {
                try fileManager.moveItem(at: bundle, to: destination)
            }
            installedApps.append(destination)
        }
        return installedApps
    }

    private func quitRunningApp(at url: URL) async throws {
        let target = url.standardizedFileURL.resolvingSymlinksInPath()
        let running = NSWorkspace.shared.runningApplications.filter {
            $0.bundleURL?.standardizedFileURL.resolvingSymlinksInPath() == target
        }
        guard !running.isEmpty else { return }
        running.forEach { $0.terminate() }
        for _ in 0..<60 where running.contains(where: { !$0.isTerminated }) {
            try await Task.sleep(for: .milliseconds(250))
        }
        if running.contains(where: { !$0.isTerminated }) {
            throw InstallError("\(url.deletingPathExtension().lastPathComponent) is still running. Quit it and try again.")
        }
    }

    // MARK: - Installed state

    private func refreshInstalled() {
        let versions = UserDefaults.standard.dictionary(forKey: Self.versionsKey) as? [String: String] ?? [:]
        installed = Self.bundleNames
            .map { Self.applications.appending(path: $0, directoryHint: .isDirectory) }
            .first { FileManager.default.fileExists(atPath: $0.path) }
            .map { Installed(url: $0, version: versions[$0.path]) }
    }

    private func remember(version: String, for apps: [URL]) {
        var versions = UserDefaults.standard.dictionary(forKey: Self.versionsKey) as? [String: String] ?? [:]
        for app in apps { versions[app.path] = version }
        UserDefaults.standard.set(versions, forKey: Self.versionsKey)
    }

    /// The real CPU, even when Fenice itself runs under Rosetta.
    private static func hostArchitecture() -> PhoenixHostPatcher.Architecture {
        var value: Int32 = 0
        var size = MemoryLayout<Int32>.size
        let found = sysctlbyname("hw.optional.arm64", &value, &size, nil, 0) == 0
        return found && value == 1 ? .arm64 : .x64
    }
}
