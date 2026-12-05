import Compression
import CryptoKit
import Foundation

enum BrotliDecoder {
    struct DecodeError: LocalizedError {
        let errorDescription: String?
        init(_ message: String) { errorDescription = message }
    }

    /// Hashes `input` with SHA-256 while Brotli-decoding it into `output`. Returns the hex digest.
    static func decode(
        _ input: URL,
        to output: URL,
        onProgress: @Sendable (Int64) -> Void
    ) throws -> String {
        let reader = try FileHandle(forReadingFrom: input)
        defer { try? reader.close() }
        FileManager.default.createFile(atPath: output.path, contents: nil)
        let writer = try FileHandle(forWritingTo: output)
        defer { try? writer.close() }

        let chunkSize = 1 << 20
        let destination = UnsafeMutablePointer<UInt8>.allocate(capacity: chunkSize)
        defer { destination.deallocate() }

        var stream = compression_stream(
            dst_ptr: destination, dst_size: 0, src_ptr: UnsafePointer(destination), src_size: 0, state: nil
        )
        guard compression_stream_init(&stream, COMPRESSION_STREAM_DECODE, COMPRESSION_BROTLI) == COMPRESSION_STATUS_OK
        else {
            throw DecodeError("Could not start the Brotli decoder.")
        }
        defer { compression_stream_destroy(&stream) }

        var hash = SHA256()
        var consumed: Int64 = 0
        var status = COMPRESSION_STATUS_OK
        while status == COMPRESSION_STATUS_OK {
            try Task.checkCancellation()
            let chunk = try reader.read(upToCount: chunkSize) ?? Data()
            let isLast = chunk.isEmpty
            hash.update(data: chunk)
            consumed += Int64(chunk.count)
            onProgress(consumed)

            try chunk.withUnsafeBytes { (source: UnsafeRawBufferPointer) in
                stream.src_ptr = source.baseAddress?.assumingMemoryBound(to: UInt8.self) ?? UnsafePointer(destination)
                stream.src_size = source.count
                repeat {
                    stream.dst_ptr = destination
                    stream.dst_size = chunkSize
                    status = compression_stream_process(&stream, isLast ? Int32(COMPRESSION_STREAM_FINALIZE.rawValue) : 0)
                    guard status != COMPRESSION_STATUS_ERROR else {
                        throw DecodeError("The desktop package is not valid Brotli data.")
                    }
                    let produced = chunkSize - stream.dst_size
                    if produced > 0 {
                        try writer.write(contentsOf: UnsafeBufferPointer(start: destination, count: produced))
                    }
                    // Keep draining while the decoder filled the whole buffer.
                } while status == COMPRESSION_STATUS_OK && (stream.src_size > 0 || stream.dst_size == 0)
            }
            if isLast, status == COMPRESSION_STATUS_OK {
                throw DecodeError("The desktop package ended before the Brotli stream did.")
            }
        }

        return hash.finalize().map { String(format: "%02x", $0) }.joined()
    }
}
