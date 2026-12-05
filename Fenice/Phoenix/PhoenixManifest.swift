import Foundation

/// The latest full Phoenix desktop package, as listed in Discord's update manifest.
struct PhoenixRelease: Sendable, Equatable {
    let version: String
    let sha256: String
    let size: Int64
    let url: URL
    let architecture: PhoenixHostPatcher.Architecture
}

enum PhoenixManifest {
    struct ManifestError: LocalizedError {
        let errorDescription: String?
        init(_ message: String) { errorDescription = message }
    }

    private struct Response: Decodable {
        struct Full: Decodable {
            let host_version: [Int]
            let package_sha256: String
            let package_size: Int64
            let url: String
        }

        let full: Full?
    }

    /// Mirrors `downloadDesktop` in DiscordPhoenixPatcher's src/lib/desktop/download.ts.
    static func latest(for architecture: PhoenixHostPatcher.Architecture) async throws -> PhoenixRelease {
        var components = URLComponents(string: "https://updates.discord.com/distributions/phoenix/manifests/latest")!
        components.queryItems = [
            URLQueryItem(name: "platform", value: "osx"),
            URLQueryItem(name: "arch", value: architecture.rawValue),
            URLQueryItem(name: "channel", value: "development"),
        ]
        var request = URLRequest(url: components.url!)
        request.cachePolicy = .reloadIgnoringLocalCacheData
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse, http.statusCode == 200 else {
            let status = (response as? HTTPURLResponse)?.statusCode ?? 0
            throw ManifestError("Discord's desktop manifest returned HTTP \(status).")
        }

        guard let full = try JSONDecoder().decode(Response.self, from: data).full,
              !full.host_version.isEmpty,
              full.host_version.allSatisfy({ $0 >= 0 }),
              full.package_size > 0,
              full.package_sha256.wholeMatch(of: /[a-f0-9]{64}/) != nil
        else {
            throw ManifestError("Missing full package in Discord's desktop manifest.")
        }

        let version = full.host_version.map(String.init).joined(separator: ".")
        guard let url = URL(string: full.url),
              url.scheme == "https",
              url.host() == "development.dl2.discordapp.net",
              url.port == nil,
              url.path() == "/distro/phoenix/development/osx/\(architecture.rawValue)/\(version)/full.distro"
        else {
            throw ManifestError("Unexpected desktop package URL in Discord's manifest.")
        }

        return PhoenixRelease(
            version: version,
            sha256: full.package_sha256,
            size: full.package_size,
            url: url,
            architecture: architecture
        )
    }
}
