import AppKit
import DriveKit
import SwiftUI
import UniformTypeIdentifiers

// The same folded paper mark used by Drive on the web. Draw it at the
// requested resolution so it remains sharp in the sidebar and welcome view.
package struct DriveMark: View {
    package init() {}
    package var body: some View {
        Canvas { context, size in
            context.scaleBy(x: size.width / 40, y: size.height / 40)
            context.translateBy(x: 0, y: 2)
            func face(_ points: [(CGFloat, CGFloat)], _ color: Color) {
                var shape = Path()
                shape.addLines(points.map { CGPoint(x: $0.0, y: $0.1) })
                shape.closeSubpath()
                context.fill(shape, with: .color(color))
            }
            face([(4,12),(6,9),(34,1.7),(36,3.8),(28,32),(25,34),(19,21)], Color(red: 0.25, green: 0.48, blue: 1))
            face([(4,12),(6,9),(35.3,2.1),(15.1,20),(4.9,14.5)], Color(red: 0.42, green: 0.65, blue: 1))
            face([(15.1,20),(35.3,2.1),(20,24),(14.3,33.1)], Color(red: 0.07, green: 0.23, blue: 0.7))
            face([(35.3,2.1),(19.3,22.25),(14.3,33),(25,27)], Color(red: 0.57, green: 0.78, blue: 1))
            face([(19.3,22.25),(35.3,2.1),(28.1,31.9),(26.5,33.5),(24.25,32.5)], Color(red: 0.14, green: 0.35, blue: 0.93))
        }
        .aspectRatio(1, contentMode: .fit)
        .accessibilityHidden(true)
    }
}

enum Format {
    static func bytes(_ amount: UInt64) -> String {
        if amount == 0 { return "0 B" }
        if amount < 1000 { return "\(amount) B" }
        return ByteCountFormatter.string(fromByteCount: Int64(clamping: amount), countStyle: .file)
    }

    static func rate(_ value: UInt64) -> String { bytes(value) + "/s" }

    static func short(_ date: Date) -> String {
        let calendar = Calendar.current
        if calendar.isDateInToday(date) { return date.formatted(date: .omitted, time: .shortened) }
        if calendar.isDateInYesterday(date) { return "Yesterday" }
        return date.formatted(.dateTime.month(.abbreviated).day().year(.twoDigits))
    }

    static func count(_ number: Int, singular: String = "item") -> String {
        "\(number.formatted()) \(singular)" + (number == 1 ? "" : "s")
    }

    static func shortPath(_ path: String) -> String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        return path.hasPrefix(home + "/") ? "~" + String(path.dropFirst(home.count)) : path
    }
}

struct ItemIcon: View {
    let name: String
    var kind = "file"
    var size: CGFloat = 26

    var body: some View {
        Group {
            if kind == "shared" { Image(systemName: "folder.fill.badge.person.crop").resizable().scaledToFit().foregroundStyle(.blue) }
            else if kind == "document" { Image(systemName: "doc.richtext.fill").resizable().scaledToFit().foregroundStyle(.indigo) }
            else {
                let type = kind == "folder" ? UTType.folder : UTType(filenameExtension: (name as NSString).pathExtension) ?? .data
                Image(nsImage: NSWorkspace.shared.icon(for: type)).resizable().scaledToFit()
            }
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

extension Status {
    var symbol: String {
        if !ready { return phase == "removed" ? "exclamationmark.triangle.fill" : "paperplane.fill" }
        switch state {
        case "synced": return pausedLocations > 0 ? "pause.circle.fill" : "checkmark.circle.fill"
        case "paused": return "pause.circle.fill"
        case "offline": return "wifi.slash"
        case "syncing", "checking": return "arrow.triangle.2.circlepath"
        default: return "exclamationmark.triangle.fill"
        }
    }

    var color: Color {
        guard ready else { return .accentColor }
        switch state {
        case "synced": return Color(nsColor: pausedLocations > 0 ? .secondaryLabelColor : .systemGreen)
        case "syncing", "checking": return Color(nsColor: .controlAccentColor)
        case "paused", "offline": return Color(nsColor: .secondaryLabelColor)
        default: return Color(nsColor: .systemOrange)
        }
    }
}

struct AccountBadge: View {
    let status: Status
    var body: some View {
        HStack(spacing: 10) {
            Text(String((status.name ?? "D").prefix(1)).uppercased())
                .font(.system(size: 14, weight: .semibold, design: .rounded)).foregroundStyle(.white)
                .frame(width: 32, height: 32).background(Color.accentColor.gradient, in: Circle())
            VStack(alignment: .leading, spacing: 2) {
                Text(status.name ?? "Drive").fontWeight(.medium).lineLimit(1).truncationMode(.middle)
                    .foregroundStyle(Color(nsColor: .labelColor))
                if let host = status.host {
                    Text(host).font(.caption).foregroundStyle(Color(nsColor: .secondaryLabelColor)).lineLimit(1)
                }
            }
            Spacer(minLength: 0)
        }
        .help(status.name ?? "Drive")
    }
}

struct Capacity: View {
    let status: Status
    var body: some View {
        if let used = status.used {
            VStack(alignment: .leading, spacing: 5) {
                if let quota = status.quota, quota > 0, quota < UInt64.max {
                    let amount = min(1, Double(used) / Double(quota))
                    ProgressView(value: amount).tint(amount > 0.95 ? .orange : .accentColor)
                    Text("\(Format.bytes(used)) of \(Format.bytes(quota)) used")
                } else { Text("\(Format.bytes(used)) stored in Drive") }
            }
            .font(.caption).foregroundStyle(Color(nsColor: .secondaryLabelColor)).monospacedDigit()
        }
    }
}

struct Speeds: View {
    let status: Status
    var body: some View {
        HStack(spacing: 12) {
            Label(Format.rate(status.uploadRate), systemImage: "arrow.up")
                .accessibilityLabel("Upload \(Format.rate(status.uploadRate))")
            Label(Format.rate(status.downloadRate), systemImage: "arrow.down")
                .accessibilityLabel("Download \(Format.rate(status.downloadRate))")
        }
        .labelStyle(.titleAndIcon).font(.caption).foregroundStyle(.secondary).monospacedDigit()
    }
}

struct StatusLabel: View {
    let status: Status
    var body: some View {
        HStack(spacing: 6) {
            // A sidebar inset can override the tint of a template image.
            // Use the symbol as a mask to preserve the system status color.
            status.color.frame(width: 17, height: 17)
                .mask { Image(systemName: status.symbol).symbolRenderingMode(.monochrome) }
                .accessibilityHidden(true)
            Text(status.headline).fontWeight(.medium).lineLimit(1).foregroundStyle(Color(nsColor: .labelColor))
        }
        .accessibilityElement(children: .combine)
    }
}

struct TransferRow: View {
    @EnvironmentObject private var model: DriveModel
    let progress: Transfer
    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Image(systemName: progress.uploading ? "arrow.up.circle" : "arrow.down.circle")
                    .foregroundStyle(Color.accentColor)
                Text((progress.path as NSString).lastPathComponent).lineLimit(1).truncationMode(.middle)
                Spacer()
                Text(progress.fraction, format: .percent.precision(.fractionLength(0))).monospacedDigit()
                if model.status?.saving == true {
                    Button { model.send("cancelTransfer") } label: { Image(systemName: "xmark.circle.fill") }
                        .buttonStyle(.borderless).accessibilityLabel("Cancel transfer").help("Cancel transfer")
                }
            }
            ProgressView(value: progress.fraction)
            Text("\(Format.bytes(progress.bytes)) of \(Format.bytes(progress.total))")
                .font(.caption).foregroundStyle(.secondary)
        }
        .help(progress.path)
    }
}

struct Notice: View {
    let text: String
    var icon = "exclamationmark.triangle.fill"
    var tint = Color.orange
    var close: (() -> Void)?
    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 9) {
            Image(systemName: icon).foregroundStyle(tint)
            Text(text).font(.callout).fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
            if let close {
                Button(action: close) { Image(systemName: "xmark.circle.fill") }
                    .buttonStyle(.plain).foregroundStyle(.secondary).accessibilityLabel("Dismiss")
            }
        }
        .padding(11).background(tint.opacity(0.09), in: RoundedRectangle(cornerRadius: 10))
    }
}

struct ErrorBanner: View {
    @EnvironmentObject private var model: DriveModel
    var body: some View {
        if let error = model.error { Notice(text: error) { model.error = nil } }
    }
}

struct SectionTitle: View {
    let title: String
    let detail: String
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title).font(.system(size: 24, weight: .bold)).fixedSize(horizontal: false, vertical: true)
            Text(detail).font(.body).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
    }
}
