// Read only the harness's synthetic iPad captures. A navigation item can
// have the correct title in SwiftUI while iPadOS hides it behind the tabs.
import Foundation
import Vision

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
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.recognitionLanguages = ["en-US"]
    request.usesLanguageCorrection = false
    guard FileManager.default.isReadableFile(atPath: input.path) else {
        print("Missing tablet screenshot \(shot)")
        failed = true
        continue
    }
    do {
        try VNImageRequestHandler(url: input, options: [:]).perform([request])
    } catch {
        print("Could not check \(shot) (\(error.localizedDescription))")
        failed = true
        continue
    }
    // Ignore the tab labels, status bar and list contents. Vision coordinates
    // use a bottom-left origin. Large root titles sit on the leading edge.
    let lines = (request.results ?? []).compactMap { observation -> String? in
        let bounds = observation.boundingBox
        if title == "Done" {
            guard bounds.midY > 0.55 else { return nil }
        } else {
            guard bounds.midY < 0.925, bounds.midY > 0.68, bounds.minX < 0.15 else { return nil }
        }
        return observation.topCandidates(1).first?.string
    }
    let statusVisible = title != "My Drive" || lines.contains { $0.localizedCaseInsensitiveContains("Encrypted") }
    let counted = shot != "large-results" || lines.contains("2 results")
    if !lines.contains(title) || !statusVisible || !counted {
        print("Missing header in \(shot) for \(title). Read \(lines)")
        failed = true
    }
}
if failed { exit(1) }
print("Verified \(expected.count) iPad navigation and search screenshots with large text")
