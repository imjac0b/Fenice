import Foundation

/// Port of DiscordPhoenixPatcher's `patchPhoenixHost` (src/lib/apk/native.ts + macho.ts), Mach-O only.
///
/// The Phoenix host gates access behind the `2026-11-phoenix-app-access` experiment. The patch finds
/// the one function that references the experiment's table entry and makes it return `Some(true)`.
enum PhoenixHostPatcher {
    static let experiment = "2026-11-phoenix-app-access"

    enum Architecture: String, Sendable {
        case arm64
        case x64

        var machOMachine: UInt32 {
            switch self {
            case .arm64: 0x0100_000C
            case .x64: 0x0100_0007
            }
        }

        /// `mov w0, #1; ret` on arm64, `mov al, 1; ret` on x86_64.
        var returnTrue: [UInt8] {
            switch self {
            case .arm64: [0x20, 0x00, 0x80, 0x52, 0xC0, 0x03, 0x5F, 0xD6]
            case .x64: [0xB0, 0x01, 0xC3]
            }
        }
    }

    struct PatchError: LocalizedError {
        let errorDescription: String?
        init(_ message: String) { errorDescription = message }
    }

    /// Patches `data` in place and returns the file offset that was overwritten.
    @discardableResult
    static func patch(_ data: inout Data, architecture: Architecture) throws -> Int {
        try data.withUnsafeMutableBytes { raw in
            try patch(raw, architecture: architecture)
        }
    }

    private struct CodeRange {
        let start: Int
        let end: Int
    }

    private static func patch(_ bytes: UnsafeMutableRawBufferPointer, architecture: Architecture) throws -> Int {
        let macho = try MachO(bytes)
        guard macho.machine == architecture.machOMachine else {
            throw PatchError("Phoenix host Mach-O architecture does not match \(architecture.rawValue).")
        }
        let code = try macho.section("__TEXT,__text", executable: true)
        let slots = try experimentSlots(macho, rodata: macho.section("__TEXT,__const"))
        let findFunction = try macho.functionLookup(code: code)

        let references: [CodeRange] = switch architecture {
        case .arm64: arm64References(bytes, code: code, slots: slots)
        case .x64: x64References(bytes, code: code, slots: slots)
        }

        let returnTrue = architecture.returnTrue
        var evaluator: Int?
        for reference in references {
            let offset = try findFunction(reference, returnTrue.count)
            if let evaluator, evaluator != offset {
                throw PatchError("Multiple Phoenix host functions reference \(experiment).")
            }
            evaluator = offset
        }
        guard let evaluator else {
            throw PatchError("No Phoenix host function references \(experiment).")
        }

        // Rust returns Some(true) as 1 in the low byte of the return register.
        let fileOffset = code.range.lowerBound + evaluator
        for (index, byte) in returnTrue.enumerated() {
            bytes[fileOffset + index] = byte
        }
        return fileOffset
    }

    // MARK: - Experiment table

    private static func experimentSlots(_ macho: MachO, rodata: MachO.Section) throws -> Set<Int> {
        let name = Array(experiment.utf8)
        let bytes = macho.bytes
        var strings = Set<Int>()
        let last = rodata.range.upperBound - name.count
        var index = rodata.range.lowerBound
        while index <= last {
            if bytes[index] == name[0] {
                var matches = true
                for offset in 1..<name.count where bytes[index + offset] != name[offset] {
                    matches = false
                    break
                }
                if matches { strings.insert(rodata.address + index - rodata.range.lowerBound) }
            }
            index += 1
        }
        guard !strings.isEmpty else {
            throw PatchError("Missing Phoenix host experiment \(experiment).")
        }

        // Rust &str values are stored as (pointer, length) pairs.
        var slots = Set<Int>()
        for segment in macho.dataSegments {
            let alignment = (8 - segment.address % 8) % 8
            var offset = alignment
            while offset <= segment.range.count - 16 {
                let position = segment.range.lowerBound + offset
                if bytes.u32(position + 8) == UInt32(name.count), bytes.u32(position + 12) == 0,
                   strings.contains(macho.decodePointer(bytes.u64(position))) {
                    slots.insert(segment.address + offset)
                }
                offset += 8
            }
        }
        guard !slots.isEmpty else {
            throw PatchError("Missing Phoenix host table for experiment \(experiment).")
        }
        return slots
    }

    // MARK: - Code references

    private static func arm64References(
        _ bytes: UnsafeMutableRawBufferPointer, code: MachO.Section, slots: Set<Int>
    ) -> [CodeRange] {
        var references: [CodeRange] = []
        let base = code.range.lowerBound
        let length = code.range.count
        var offset = 0
        while offset <= length - 8 {
            defer { offset += 4 }
            let instruction = bytes.u32(base + offset)
            guard instruction & 0x9F00_0000 == 0x9000_0000 else { continue }

            // ADRP forms the page address. A nearby ADD or LDR supplies the offset.
            let immediate = ((instruction >> 5) & 0x7FFFF) * 4 + ((instruction >> 29) & 3)
            let signed = Int(Int32(bitPattern: immediate << 11) >> 11)
            let pc = code.address + offset
            let page = pc - pc % 4096 + signed * 4096
            let register = instruction & 31
            let end = min(offset + 16, length - 4)
            var next = offset + 4
            while next <= end {
                let partner = bytes.u32(base + next)
                if (partner >> 5) & 31 == register {
                    let displacement = Int((partner >> 10) & 0xFFF)
                    let opcode = partner & 0xFFC0_0000
                    if (opcode == 0x9100_0000 && slots.contains(page + displacement))
                        || (opcode == 0xF940_0000 && slots.contains(page + displacement * 8)) {
                        references.append(CodeRange(start: pc, end: code.address + next + 4))
                        break
                    }
                }
                next += 4
            }
        }
        return references
    }

    private static func x64References(
        _ bytes: UnsafeMutableRawBufferPointer, code: MachO.Section, slots: Set<Int>
    ) -> [CodeRange] {
        var references: [CodeRange] = []
        let base = code.range.lowerBound
        let length = code.range.count
        for opcode: UInt8 in [0x8B, 0x8D] {
            var index = 1
            while index <= length - 6 {
                defer { index += 1 }
                guard bytes[base + index] == opcode else { continue }
                let prefix = bytes[base + index - 1]
                guard prefix == 0x48 || prefix == 0x4C, bytes[base + index + 1] & 0xC7 == 5 else { continue }

                // RIP-relative MOV or LEA addresses are based on the next instruction.
                let pc = code.address + index - 1
                let displacement = Int(Int32(bitPattern: bytes.u32(base + index + 2)))
                if slots.contains(pc + 7 + displacement) {
                    references.append(CodeRange(start: pc, end: pc + 7))
                }
            }
        }
        return references
    }

    // MARK: - Mach-O reader

    private struct MachO {
        struct Section {
            let address: Int
            let range: Range<Int>
            let executable: Bool
        }

        struct Segment {
            let address: Int
            let range: Range<Int>
        }

        let bytes: UnsafeMutableRawBufferPointer
        let machine: UInt32
        let dataSegments: [Segment]
        private let sections: [String: Section]
        private let functionStarts: Range<Int>?
        private let pointerFormat: UInt16?
        private let textBase: Int

        // S_ZEROFILL, S_GB_ZEROFILL and S_THREAD_LOCAL_ZEROFILL have no file contents.
        private static let zeroFillTypes: Set<UInt32> = [0x1, 0xC, 0x12]

        init(_ bytes: UnsafeMutableRawBufferPointer) throws {
            guard bytes.count >= 32, bytes.u32(0) == 0xFEED_FACF else {
                throw PatchError("Expected a thin 64-bit Mach-O executable.")
            }
            self.bytes = bytes
            machine = bytes.u32(4)

            func name(_ offset: Int) -> String {
                let field = UnsafeRawBufferPointer(rebasing: bytes[offset..<offset + 16])
                let end = field.firstIndex(of: 0) ?? 16
                return String(decoding: field[0..<end], as: UTF8.self)
            }

            var dataSegments: [Segment] = []
            var sections: [String: Section] = [:]
            var functionStarts: Range<Int>?
            var pointerFormat: UInt16?
            var textBase = 0

            var command = 32
            for _ in 0..<bytes.u32(16) {
                let type = bytes.u32(command)
                let size = Int(bytes.u32(command + 4))
                guard size >= 8, command + size <= bytes.count else {
                    throw PatchError("Invalid Mach-O load command.")
                }
                switch type {
                case 0x19: // LC_SEGMENT_64
                    let segment = name(command + 8)
                    let address = Int(bytes.u64(command + 24))
                    let offset = Int(bytes.u64(command + 40))
                    let fileSize = Int(bytes.u64(command + 48))
                    let executable = bytes.u32(command + 60) & 4 != 0
                    guard offset + fileSize <= bytes.count else {
                        throw PatchError("Mach-O segment is outside the file.")
                    }
                    if segment == "__TEXT" { textBase = address }
                    if fileSize > 0, segment != "__LINKEDIT", !executable {
                        dataSegments.append(Segment(address: address, range: offset..<offset + fileSize))
                    }
                    for index in 0..<Int(bytes.u32(command + 64)) {
                        let header = command + 72 + index * 80
                        let flags = bytes.u32(header + 64)
                        if Self.zeroFillTypes.contains(flags & 0xFF) { continue }
                        let sectionOffset = Int(bytes.u32(header + 48))
                        let sectionSize = Int(bytes.u64(header + 40))
                        guard sectionOffset + sectionSize <= bytes.count else {
                            throw PatchError("Mach-O section is outside the file.")
                        }
                        sections[name(header + 16) + "," + name(header)] = Section(
                            address: Int(bytes.u64(header + 32)),
                            range: sectionOffset..<sectionOffset + sectionSize,
                            executable: flags & 0x8000_0400 != 0
                        )
                    }
                case 0x26: // LC_FUNCTION_STARTS
                    let offset = Int(bytes.u32(command + 8))
                    functionStarts = offset..<offset + Int(bytes.u32(command + 12))
                case 0x8000_0034: // LC_DYLD_CHAINED_FIXUPS
                    let fixups = Int(bytes.u32(command + 8))
                    let starts = fixups + Int(bytes.u32(fixups + 4))
                    for segment in 0..<Int(bytes.u32(starts)) {
                        let offset = Int(bytes.u32(starts + 4 + segment * 4))
                        if offset != 0 { pointerFormat = bytes.u16(starts + offset + 6) }
                    }
                default:
                    break
                }
                command += size
            }

            if let pointerFormat, pointerFormat != 2, pointerFormat != 6 {
                throw PatchError("Unsupported Mach-O chained pointer format \(pointerFormat).")
            }
            self.dataSegments = dataSegments
            self.sections = sections
            self.functionStarts = functionStarts
            self.pointerFormat = pointerFormat
            self.textBase = textBase
        }

        func section(_ name: String, executable: Bool = false) throws -> Section {
            guard let entry = sections[name], !entry.range.isEmpty, !executable || entry.executable else {
                throw PatchError("Missing Mach-O section \(name).")
            }
            return entry
        }

        func decodePointer(_ value: UInt64) -> Int {
            guard let pointerFormat else { return Int(truncatingIfNeeded: value) }
            // Chained binds have the top bit set and never point at our strings.
            if value >> 63 != 0 { return -1 }
            // Chained rebases keep the target in the low 36 bits and the top byte in bits 36 to 43.
            let target = Int(value & 0xF_FFFF_FFFF) + (Int((value >> 36) & 0xFF) << 56)
            return pointerFormat == 6 ? textBase + target : target
        }

        func functionLookup(code: Section) throws -> (CodeRange, Int) throws -> Int {
            guard let functionStarts else {
                throw PatchError("Phoenix host patching requires Mach-O function starts.")
            }
            var starts: [Int] = []
            var address = textBase
            var offset = functionStarts.lowerBound
            while offset < functionStarts.upperBound, bytes[offset] != 0 {
                var delta = 0
                var shift = 0
                var byte: UInt8
                repeat {
                    byte = bytes[offset]
                    offset += 1
                    delta += Int(byte & 0x7F) << shift
                    shift += 7
                } while byte & 0x80 != 0
                address += delta
                starts.append(address)
            }
            let codeEnd = code.address + code.range.count

            return { [starts] reference, patchSize in
                var low = 0
                var high = starts.count
                while low < high {
                    let middle = (low + high) / 2
                    if starts[middle] <= reference.start { low = middle + 1 } else { high = middle }
                }
                let index = low - 1
                guard index >= 0 else {
                    throw PatchError("Phoenix host experiment reference has no function boundary.")
                }
                let start = starts[index]
                let end = min(index + 1 < starts.count ? starts[index + 1] : codeEnd, codeEnd)
                guard start >= code.address, reference.end <= end, start + patchSize <= end else {
                    throw PatchError("Phoenix host experiment reference is outside a patchable function.")
                }
                return start - code.address
            }
        }
    }
}

private extension UnsafeMutableRawBufferPointer {
    func u16(_ offset: Int) -> UInt16 { UInt16(littleEndian: loadUnaligned(fromByteOffset: offset, as: UInt16.self)) }
    func u32(_ offset: Int) -> UInt32 { UInt32(littleEndian: loadUnaligned(fromByteOffset: offset, as: UInt32.self)) }
    func u64(_ offset: Int) -> UInt64 { UInt64(littleEndian: loadUnaligned(fromByteOffset: offset, as: UInt64.self)) }
}
