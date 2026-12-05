import Foundation

/// Port of `desktopFiles` + `extractDesktop` from DiscordPhoenixPatcher: unpacks the `files/` tree of
/// the decompressed `full.distro` tar and patches the Phoenix host executable on the way out.
enum DesktopExtractor {
    struct ExtractError: LocalizedError {
        let errorDescription: String?
        init(_ message: String) { errorDescription = message }
    }

    static let executables = [
        "Discord Development.app/Contents/MacOS/Discord Development",
        "Discord Phoenix.app/Contents/MacOS/Discord",
    ]

    static func extract(
        tar: URL,
        to directory: URL,
        architecture: PhoenixHostPatcher.Architecture,
        onProgress: @Sendable (_ completed: Int64, _ total: Int64, _ name: String) -> Void
    ) throws {
        let handle = try FileHandle(forReadingFrom: tar)
        defer { try? handle.close() }
        let total = Int64((try? tar.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0)
        let fileManager = FileManager.default

        func readExactly(_ count: Int) throws -> Data {
            var data = Data(capacity: count)
            while data.count < count {
                guard let chunk = try handle.read(upToCount: min(count - data.count, 4 << 20)), !chunk.isEmpty else {
                    throw ExtractError("Incomplete desktop tar archive.")
                }
                data.append(chunk)
            }
            return data
        }

        var names = Set<String>()
        var longName: String?
        var offset: Int64 = 0

        while true {
            try Task.checkCancellation()
            let header = try readExactly(512)
            if header.allSatisfy({ $0 == 0 }) { break }

            let checksum = try octalField(header[148..<156])
            var unsigned = header
            unsigned.replaceSubrange(148..<156, with: repeatElement(32, count: 8))
            guard unsigned.reduce(0, { $0 + Int($1) }) == checksum else {
                throw ExtractError("Invalid desktop tar header checksum.")
            }

            let size = try octalField(header[124..<136])
            let padding = (512 - size % 512) % 512
            let start = offset + 512
            offset = start + Int64(size + padding)
            let type = header[156]

            if type == 0x4C { // GNU long-name record, used for paths inside the macOS bundle.
                longName = stringField(try readExactly(size))
                try handle.seek(toOffset: UInt64(offset))
                continue
            }
            let path = longName ?? stringField(header[0..<100])
            longName = nil
            if path == "delta_manifest.json" {
                try handle.seek(toOffset: UInt64(offset))
                continue
            }
            guard type == 0 || type == 0x30, path.hasPrefix("files/") else {
                throw ExtractError("Unexpected desktop tar entry: \(path)")
            }
            let name = String(path.dropFirst("files/".count))
            let parts = name.split(separator: "/", omittingEmptySubsequences: false)
            guard !parts.contains(where: { $0.isEmpty || $0 == "." || $0 == ".." }),
                  !name.contains(where: { $0 == "\\" || $0 == ":" || $0 == "\0" }),
                  names.insert(name).inserted
            else {
                throw ExtractError("Invalid or duplicate desktop file: \(name)")
            }

            let permissions = try octalField(header[100..<108]) & 0o777
            let destination = parts.reduce(directory) { $0.appending(path: String($1), directoryHint: .notDirectory) }
            try fileManager.createDirectory(at: destination.deletingLastPathComponent(), withIntermediateDirectories: true)
            guard fileManager.createFile(atPath: destination.path, contents: nil) else {
                throw ExtractError("Could not create \(name).")
            }

            if executables.contains(name) {
                onProgress(start, total, "Patching \(name)")
                var bytes = try readExactly(size)
                try PhoenixHostPatcher.patch(&bytes, architecture: architecture)
                try bytes.write(to: destination)
            } else {
                onProgress(start, total, "Extracting \(name)")
                let writer = try FileHandle(forWritingTo: destination)
                defer { try? writer.close() }
                var remaining = size
                while remaining > 0 {
                    let chunk = try readExactly(min(remaining, 4 << 20))
                    try writer.write(contentsOf: chunk)
                    remaining -= chunk.count
                }
            }
            try fileManager.setAttributes([.posixPermissions: permissions], ofItemAtPath: destination.path)
            try handle.seek(toOffset: UInt64(offset))
        }

        guard executables.contains(where: names.contains) else {
            throw ExtractError("The archive is missing \(executables.joined(separator: " or ")).")
        }
    }

    private static func stringField(_ bytes: Data) -> String {
        let end = bytes.firstIndex(of: 0) ?? bytes.endIndex
        return String(decoding: bytes[bytes.startIndex..<end], as: UTF8.self)
    }

    private static func octalField(_ bytes: Data) throws -> Int {
        let field = stringField(bytes).trimmingCharacters(in: .whitespaces)
        guard !field.isEmpty, let value = Int(field, radix: 8) else {
            throw ExtractError("Invalid number in the desktop tar header.")
        }
        return value
    }
}
