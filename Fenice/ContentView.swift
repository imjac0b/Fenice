import AppKit
import SwiftUI

struct ContentView: View {
    let installer: PhoenixInstaller

    var body: some View {
        VStack(spacing: 20) {
            header
            versions
            status
            actions
        }
        .padding(28)
        .frame(width: 420)
    }

    private var header: some View {
        VStack(spacing: 10) {
            Image(nsImage: NSApplication.shared.applicationIconImage)
                .resizable()
                .frame(width: 88, height: 88)

            Text("Fenice")
                .font(.title2.bold())
            Text("Installs and updates Phoenix in your Applications folder.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
        }
    }

    private var versions: some View {
        Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
            GridRow {
                Text("Installed").foregroundStyle(.secondary)
                Text(installedDescription)
            }
            GridRow {
                Text("Latest").foregroundStyle(.secondary)
                Text(installer.latest?.version ?? (installer.state == .checking ? "Checking…" : "—"))
            }
            GridRow {
                Text("Architecture").foregroundStyle(.secondary)
                Text(installer.architecture == .arm64 ? "Apple silicon" : "Intel")
            }
        }
        .font(.callout.monospacedDigit())
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(14)
        .background(.quaternary.opacity(0.5), in: .rect(cornerRadius: 10))
    }

    private var installedDescription: String {
        guard let installed = installer.installed else { return "Not installed" }
        if let version = installed.version { return version }
        let info = Bundle(url: installed.url)?.infoDictionary
        let bundleVersion = info?["CFBundleShortVersionString"] as? String
        return bundleVersion.map { "\($0) (not installed by Fenice)" } ?? "Unknown version"
    }

    @ViewBuilder
    private var status: some View {
        switch installer.state {
        case .working(let message, let fraction):
            VStack(alignment: .leading, spacing: 6) {
                if let fraction {
                    ProgressView(value: min(max(fraction, 0), 1))
                } else {
                    ProgressView().progressViewStyle(.linear)
                }
                Text(message)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
        case .finished(let message):
            Label(message, systemImage: "checkmark.circle.fill")
                .foregroundStyle(.green)
                .font(.callout)
        case .failed(let message):
            Label(message, systemImage: "exclamationmark.triangle.fill")
                .foregroundStyle(.red)
                .font(.callout)
                .textSelection(.enabled)
        case .idle, .checking:
            EmptyView()
        }
    }

    private var actions: some View {
        HStack {
            if installer.installed != nil {
                Button("Open") { installer.open() }
                    .disabled(installer.isBusy)
                Button("Show in Finder") { installer.revealInFinder() }
            }
            Spacer()
            if case .working = installer.state {
                Button("Cancel", role: .cancel) { installer.cancel() }
            } else {
                Button(primaryTitle) { installer.install() }
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.defaultAction)
                    .disabled(installer.isBusy)
            }
        }
        .controlSize(.large)
    }

    private var primaryTitle: String {
        guard installer.installed != nil else { return "Install" }
        return installer.updateAvailable ? "Update" : "Reinstall"
    }
}
