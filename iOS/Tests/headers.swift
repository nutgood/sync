// Read only the harness's synthetic iPad captures. A navigation item can
// have the correct title in SwiftUI while iPadOS hides it behind the tabs.
import Foundation
#if canImport(Vision)
import Vision
#endif

// Fractional coordinates from the top left of the entire screenshot.
struct Line {
    var text: String
    let left: Double
    let midY: Double
}

enum RecognitionError: Error {
    case missingReader, invalidPage, readerFailed(Int32)
}

// Vision can fail on every image in a headless VM. Give the CPU reader
// exactly the same screenshots and use the same assertions on both hosts.
func recognize(_ input: URL, using executable: String) throws -> [Line] {
    let process = Process()
    let pipe = Pipe()
    process.executableURL = URL(fileURLWithPath: executable)
    process.arguments = [input.path, "stdout", "-l", "eng", "--psm", "11", "tsv"]
    process.standardOutput = pipe
    try process.run()
    let output = pipe.fileHandleForReading.readDataToEndOfFile()
    process.waitUntilExit()
    guard process.terminationStatus == 0 else {
        throw RecognitionError.readerFailed(process.terminationStatus)
    }

    // The TSV has one page rectangle, then line rectangles followed by
    // words. Preserve line boundaries so separate labels cannot form a title.
    var lines = [Line]()
    var width = 0.0, height = 0.0
    for row in String(decoding: output, as: UTF8.self).split(separator: "\n") {
        let fields = row.split(separator: "\t", maxSplits: 11, omittingEmptySubsequences: false)
        guard fields.count == 12 else { throw RecognitionError.invalidPage }
        switch fields[0] {
        case "1":
            guard let w = Double(fields[8]), let h = Double(fields[9]), w > 0, h > 0 else {
                throw RecognitionError.invalidPage
            }
            width = w
            height = h
        case "4":
            guard width > 0, height > 0, let x = Double(fields[6]),
                  let y = Double(fields[7]), let h = Double(fields[9]) else {
                throw RecognitionError.invalidPage
            }
            lines.append(Line(text: "", left: x / width, midY: (y + h / 2) / height))
        case "5":
            guard let index = lines.indices.last else { throw RecognitionError.invalidPage }
            if !lines[index].text.isEmpty { lines[index].text += " " }
            lines[index].text += fields[11]
        default:
            continue
        }
    }
    return lines
}

func recognize(_ input: URL) throws -> [Line] {
    if let executable = ProcessInfo.processInfo.environment["DRIVE_IOS_TESSERACT"] {
        return try recognize(input, using: executable)
    }
    #if canImport(Vision)
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.recognitionLanguages = ["en-US"]
    request.usesLanguageCorrection = false
    try VNImageRequestHandler(url: input, options: [:]).perform([request])
    return (request.results ?? []).compactMap { observation in
        guard let text = observation.topCandidates(1).first?.string else { return nil }
        let bounds = observation.boundingBox
        return Line(text: text, left: Double(bounds.minX), midY: 1 - Double(bounds.midY))
    }
    #else
    throw RecognitionError.missingReader
    #endif
}

guard CommandLine.arguments.count == 2 else {
    print("Expected the directory of Drive simulator screenshots")
    exit(2)
}
let folder = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
let expected = [
    ("wide-text", "My Drive"), ("larger-text", "My Drive"), ("large-returned", "My Drive"),
    ("large-search", "Done"), ("large-results", "Done"),
    ("large-starred", "Starred"), ("large-offline", "Offline"),
    ("large-activity", "Activity"), ("large-settings", "Settings"),
]
var failed = false
for (shot, title) in expected {
    let input = folder.appendingPathComponent("tablet-\(shot).png")
    guard FileManager.default.isReadableFile(atPath: input.path) else {
        print("Missing tablet screenshot \(shot)")
        failed = true
        continue
    }
    let observations: [Line]
    do {
        observations = try recognize(input)
    } catch {
        print("Could not check \(shot) (\(error))")
        failed = true
        continue
    }
    // Ignore the tab labels, status bar and list contents. Large root
    // titles sit on the leading edge. Done sits on the trailing edge.
    let lines = observations.filter { line in
        line.midY > 0.075 && line.midY < 0.32 && (title == "Done" || line.left < 0.15)
    }.map(\.text)
    let statusVisible = title != "My Drive" || lines.contains {
        $0.split(whereSeparator: { !$0.isLetter }).contains("Encrypted")
    }
    let counted = shot != "large-results" || lines.contains("2 results")
    if !lines.contains(title) || !statusVisible || !counted {
        print("Missing header in \(shot) for \(title). Read \(lines)")
        failed = true
    }
}
if failed { exit(1) }
print("Verified \(expected.count) iPad navigation and search screenshots with large text")
