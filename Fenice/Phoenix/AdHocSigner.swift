import Foundation

/// Ad-hoc re-signs the patched bundle, following DiscordPhoenixPatcher PR #5 (scripts/macosSign.ts).
///
/// Patching 8 bytes of `__TEXT,__text` breaks one CodeDirectory page hash, so macOS SIGKILLs the app
/// with "Invalid Page" the moment that page is loaded. Re-signing the outer bundle fixes the hash.
/// Only the outer `.app` is signed (no `--deep`) so Discord's helper apps keep their own signatures.
enum AdHocSigner {
    struct SignError: LocalizedError {
        let errorDescription: String?
        init(_ message: String) { errorDescription = message }
    }

    private static let codesign = URL(filePath: "/usr/bin/codesign")

    private static let allowedPrefixes = [
        "com.apple.security.automation.",
        "com.apple.security.cs.",
        "com.apple.security.device.",
        "com.apple.security.files.",
        "com.apple.security.network.",
        "com.apple.security.personal-information.",
    ]
    private static let allowedExact: Set<String> = ["com.apple.security.print"]

    static func resign(_ app: URL) throws {
        let entitlements = try safeEntitlements(of: app)
        let plist = try PropertyListSerialization.data(fromPropertyList: entitlements, format: .xml, options: 0)
        let file = FileManager.default.temporaryDirectory
            .appending(path: "fenice-entitlements-\(UUID().uuidString).plist")
        try plist.write(to: file)
        defer { try? FileManager.default.removeItem(at: file) }

        try run(["--force", "--sign", "-", "--options", "runtime", "--entitlements", file.path, app.path])
        try run(["--verify", "--strict", app.path])
    }

    /// Keeps boolean, non-team-bound entitlements and adds library validation opt-out.
    static func safeEntitlements(of app: URL) throws -> [String: Bool] {
        var result: [String: Bool] = [:]
        do {
            let xml = try run(["-d", "--entitlements", "-", "--xml", app.path])
            if !xml.isEmpty,
               let dictionary = try PropertyListSerialization.propertyList(from: xml, format: nil) as? [String: Any] {
                for (key, value) in dictionary {
                    guard allowedExact.contains(key) || allowedPrefixes.contains(where: key.hasPrefix) else { continue }
                    // Team-bound keys (keychain-access-groups, com.apple.developer.*, application-identifier)
                    // fall outside the allow-list and would get an ad-hoc app killed at launch.
                    if let flag = value as? Bool { result[key] = flag }
                }
            }
        } catch let error as SignError where error.errorDescription?.contains("not signed at all") == true {
            // An unsigned bundle has no entitlements to carry over.
        }
        // Ad-hoc signing clears Discord's Team ID, so Hardened Runtime needs this to load bundled dylibs.
        result["com.apple.security.cs.disable-library-validation"] = true
        return result
    }

    @discardableResult
    private static func run(_ arguments: [String]) throws -> Data {
        let process = Process()
        process.executableURL = codesign
        process.arguments = arguments
        let stdout = Pipe()
        let stderr = Pipe()
        process.standardOutput = stdout
        process.standardError = stderr
        try process.run()
        // Drain stderr on another thread so a chatty codesign can't fill a pipe and deadlock.
        let errorBox = Box()
        let group = DispatchGroup()
        DispatchQueue.global().async(group: group) {
            errorBox.data = stderr.fileHandleForReading.readDataToEndOfFile()
        }
        let output = stdout.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        group.wait()
        let errorOutput = String(decoding: errorBox.data, as: UTF8.self)
        guard process.terminationStatus == 0 else {
            let detail = errorOutput.trimmingCharacters(in: .whitespacesAndNewlines)
            throw SignError("codesign failed: \(detail.isEmpty ? "exit code \(process.terminationStatus)" : detail)")
        }
        return output
    }

    private final class Box: @unchecked Sendable { var data = Data() }
}
