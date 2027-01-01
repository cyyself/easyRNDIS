import AppKit
import SwiftUI

struct ContentView: View {
    @ObservedObject var viewModel: RndisViewModel
    @State private var showingLogs = false
    @State private var showingDaemonSettings = false

    var body: some View {
        NavigationSplitView {
            sidebar
        } detail: {
            detailArea
                .background(Color(nsColor: .controlBackgroundColor).ignoresSafeArea())
                .toolbarBackground(.hidden, for: .windowToolbar)
        }
        .navigationSplitViewStyle(.automatic)
        .frame(minWidth: 660, minHeight: 460)
        .onAppear {
            viewModel.startPolling()
        }
        .onDisappear {
            viewModel.stopPolling()
        }
        .sheet(isPresented: $showingLogs) {
            DaemonLogsSheet(viewModel: viewModel)
        }
        .sheet(isPresented: $showingDaemonSettings) {
            DaemonSettingsSheet(viewModel: viewModel)
        }
    }

    private var sidebar: some View {
        List(selection: $viewModel.selectedDeviceId) {
            Section("RNDIS Devices") {
                if viewModel.devices.isEmpty {
                    Text(viewModel.daemonConnected ? "No RNDIS devices" : "Daemon offline")
                        .foregroundStyle(.secondary)
                        .font(.callout)
                } else {
                    ForEach(viewModel.devices) { device in
                        HStack(spacing: 10) {
                            Image(systemName: "network")
                                .font(.system(size: 14, weight: .medium))
                                .foregroundStyle(.white)
                                .frame(width: 26, height: 26)
                                .background(
                                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                                        .fill(device.active ? Color.accentColor : Color.secondary)
                                )
                            VStack(alignment: .leading, spacing: 2) {
                                Text(device.name)
                                    .font(.body)
                                    .lineLimit(1)
                                HStack(spacing: 5) {
                                    Circle()
                                        .fill(device.active ? Color.green : Color.red)
                                        .frame(width: 7, height: 7)
                                    Text(sidebarSubtitle(for: device))
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                            }
                            Spacer(minLength: 0)
                        }
                        .padding(.vertical, 2)
                        .tag(device.id)
                    }
                }
            }
        }
        .listStyle(.sidebar)
        .navigationSplitViewColumnWidth(min: 190, ideal: 205, max: 240)
        .safeAreaInset(edge: .bottom) {
            HStack(spacing: 7) {
                Circle()
                    .fill(viewModel.daemonConnected ? Color.green : Color.red)
                    .frame(width: 7, height: 7)
                Text(viewModel.daemonConnected ? "Connected" : "Offline")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                Spacer(minLength: 4)
                Button {
                    showingLogs = true
                } label: {
                    Image(systemName: "doc.text")
                        .font(.caption)
                }
                .buttonStyle(.borderless)
                .disabled(!viewModel.daemonConnected)
                .help("View Daemon Logs…")

                Button {
                    showingDaemonSettings = true
                } label: {
                    ZStack(alignment: .topTrailing) {
                        Image(systemName: "gearshape")
                            .font(.caption)
                        if viewModel.isDaemonOutdated {
                            Circle()
                                .fill(Color.orange)
                                .frame(width: 6, height: 6)
                                .offset(x: 2, y: -2)
                        }
                    }
                }
                .buttonStyle(.borderless)
                .help(viewModel.isDaemonOutdated ? "Daemon Update Available…" : "Daemon Settings…")

                Button {
                    Task { await viewModel.refresh() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .font(.caption)
                }
                .buttonStyle(.borderless)
                .help("Refresh")
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .background(.bar)
        }
    }

    @ViewBuilder
    private var detailArea: some View {
        if !viewModel.daemonConnected {
            DaemonSetupView(viewModel: viewModel)
                .navigationTitle("EasyRNDIS")
        } else if let device = viewModel.selectedDevice {
            DeviceDetailView(device: device, viewModel: viewModel)
                .id(device.id)
                .navigationTitle(device.name)
        } else {
            VStack(spacing: 14) {
                if viewModel.isDaemonOutdated {
                    DaemonUpdateBanner(viewModel: viewModel)
                        .padding(.horizontal, 20)
                        .padding(.top, 16)
                }
                Spacer()
                Image(systemName: "cable.connector")
                    .font(.system(size: 42))
                    .foregroundStyle(.secondary)
                Text("No RNDIS Device Connected")
                    .font(.title3.weight(.semibold))
                Text("Plug in an Android phone or RNDIS adapter and enable USB tethering.")
                    .foregroundStyle(.secondary)
                Spacer()
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .navigationTitle("EasyRNDIS")
        }
    }

    private func sidebarSubtitle(for device: DeviceStatus) -> String {
        if !device.connected {
            return "Not connected"
        }
        return device.interface ?? "Connected"
    }
}

// MARK: - Main Detail View (Read-only status + Open Network Settings redirect)

private struct DeviceDetailView: View {
    let device: DeviceStatus
    @ObservedObject var viewModel: RndisViewModel
    @State private var lowDataMode: Bool = false
    @State private var isUpdatingLowDataMode: Bool = false
    @State private var lowDataModeError: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if viewModel.isDaemonOutdated {
                    DaemonUpdateBanner(viewModel: viewModel)
                }

                // Header card
                SettingsCard {
                    HStack(spacing: 12) {
                        EthernetBadge(size: 34)

                        VStack(alignment: .leading, spacing: 2) {
                            Text(device.name)
                                .font(.system(size: 13.5, weight: .semibold))
                            HStack(spacing: 6) {
                                Circle()
                                    .fill(device.active ? Color.green : Color.red)
                                    .frame(width: 8, height: 8)
                                Text(statusSubtitle)
                                    .font(.system(size: 12))
                                    .foregroundStyle(.secondary)
                            }
                        }

                        Spacer()

                        Button("Open Network Settings…") {
                            openSystemNetworkSettings()
                        }
                        .buttonStyle(SettingsSecondaryButtonStyle())
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                }

                // Live read-only network summary (when connected)
                if device.connected {
                    SettingsCard {
                        VStack(spacing: 0) {
                            SettingsInfoRow(
                                title: "IP address",
                                value: device.ipv4Address,
                                placeholder: "IP address"
                            )
                            CardDivider()
                            SettingsInfoRow(
                                title: "Subnet mask",
                                value: device.ipv4Netmask,
                                placeholder: "Subnet mask"
                            )
                            CardDivider()
                            SettingsInfoRow(
                                title: "Router",
                                value: device.ipv4Router,
                                placeholder: "Router"
                            )
                            CardDivider()
                            SettingsInfoRow(
                                title: "DNS Servers",
                                value: device.dnsServers.isEmpty ? nil : device.dnsServers.joined(separator: ", "),
                                placeholder: "DNS Servers"
                            )
                            CardDivider()
                            SettingsInfoRow(
                                title: "Search Domains",
                                value: device.searchDomains.isEmpty ? nil : device.searchDomains.joined(separator: ", "),
                                placeholder: "Search Domains"
                            )
                            CardDivider()
                            SettingsInfoRow(
                                title: "IPv6 address",
                                value: device.primaryIpv6Address,
                                placeholder: "IPv6 address"
                            )
                        }
                    }
                }

                // Low Data Mode toggle (persisted natively in macOS SystemConfiguration)
                if device.interface != nil {
                    SettingsCard {
                        HStack(spacing: 12) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Low Data Mode")
                                    .font(.system(size: 13))
                                Text("Helps reduce data usage by pausing automatic updates and background tasks.")
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(.secondary)
                            }
                            Spacer()
                            if isUpdatingLowDataMode {
                                ProgressView()
                                    .controlSize(.small)
                            }
                            Toggle("", isOn: Binding(
                                get: { lowDataMode },
                                set: { newValue in
                                    guard !isUpdatingLowDataMode else { return }
                                    let targetId = device.id
                                    lowDataMode = newValue
                                    Task {
                                        isUpdatingLowDataMode = true
                                        lowDataModeError = nil
                                        defer { isUpdatingLowDataMode = false }
                                        do {
                                            try await viewModel.setLowDataMode(for: device, enabled: newValue)
                                        } catch {
                                            if viewModel.selectedDevice?.id == targetId {
                                                lowDataModeError = error.localizedDescription
                                            }
                                        }
                                        if let latest = viewModel.devices.first(where: { $0.id == targetId }),
                                           viewModel.selectedDevice?.id == targetId {
                                            if latest.active, let live = latest.lowDataMode {
                                                lowDataMode = live
                                            } else if let iface = latest.interface {
                                                lowDataMode = DaemonInstaller.readLowDataMode(interface: iface)
                                            }
                                        }
                                    }
                                }
                            ))
                                .labelsHidden()
                                .toggleStyle(.switch)
                                .controlSize(.small)
                                .disabled(isUpdatingLowDataMode)
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 10)
                    }

                    if let err = lowDataModeError {
                        Text(err)
                            .font(.callout)
                            .foregroundStyle(.red)
                    }
                }

                // Hardware, USB, and live traffic card
                SettingsCard {
                    VStack(spacing: 0) {
                        SettingsInfoRow(
                            title: "Interface",
                            value: device.interface,
                            placeholder: "Not assigned"
                        )
                        CardDivider()
                        SettingsInfoRow(
                            title: "MAC Address",
                            value: device.macAddress,
                            placeholder: "MAC Address"
                        )
                        CardDivider()
                        SettingsInfoRow(
                            title: "USB Speed",
                            value: device.usbSpeed,
                            placeholder: device.connected ? "Unknown" : "Not connected"
                        )
                        CardDivider()
                        SettingsInfoRow(
                            title: "USB ID",
                            value: "\(device.vendorId):\(device.productId)"
                        )
                        CardDivider()
                        SettingsInfoRow(
                            title: "MTU",
                            value: "\(device.mtu)"
                        )
                        if device.connected {
                            CardDivider()
                            SettingsInfoRow(
                                title: "Received",
                                value: "\(formatBytes(device.rxBytes)) (\(device.rxPackets) packets)"
                            )
                            CardDivider()
                            SettingsInfoRow(
                                title: "Sent",
                                value: "\(formatBytes(device.txBytes)) (\(device.txPackets) packets)"
                            )
                        }
                    }
                }

                Text("Configure IPv4, IPv6, DNS, Proxies, Service Order, and Limit IP Address Tracking natively in macOS System Settings → Network.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 4)
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 16)
        }
        .onAppear {
            syncLowDataMode()
        }
        .onChange(of: device.id) { _, _ in
            lowDataModeError = nil
            syncLowDataMode()
        }
        .onChange(of: device.lowDataMode) { _, _ in
            if !isUpdatingLowDataMode {
                syncLowDataMode()
            }
        }
    }

    private func syncLowDataMode() {
        if device.active, let live = device.lowDataMode {
            lowDataMode = live
        } else if let iface = device.interface {
            lowDataMode = DaemonInstaller.readLowDataMode(interface: iface)
        } else {
            lowDataMode = false
        }
    }

    private var statusSubtitle: String {
        if !device.connected {
            return "Not connected"
        }
        if let iface = device.interface {
            return "Connected (\(iface))"
        }
        return "Connected"
    }

    private func openSystemNetworkSettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.Network-Settings.extension") {
            NSWorkspace.shared.open(url)
        }
    }

    private func formatBytes(_ bytes: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(clamping: bytes), countStyle: .binary)
    }
}

private struct DaemonUpdateBanner: View {
    @ObservedObject var viewModel: RndisViewModel

    private var subtitle: String {
        let appCommit = viewModel.daemonInstallState.appCommit ?? "unknown"
        let daemonCommit = viewModel.runningDaemonCommit ?? "older"
        if appCommit != "unknown" && daemonCommit != appCommit {
            return "Running daemon (\(daemonCommit)) does not match app build (\(appCommit))."
        }
        return "The installed daemon differs from the version bundled in EasyRNDIS.app."
    }

    var body: some View {
        SettingsCard {
            HStack(spacing: 10) {
                Image(systemName: "arrow.triangle.2.circlepath.circle.fill")
                    .font(.system(size: 20))
                    .foregroundStyle(Color.orange)
                VStack(alignment: .leading, spacing: 1) {
                    Text("Daemon Update Available")
                        .font(.system(size: 12.5, weight: .semibold))
                    Text(subtitle)
                        .font(.system(size: 11.5))
                        .foregroundStyle(.secondary)
                }
                Spacer()
                if viewModel.isBusy {
                    ProgressView()
                        .controlSize(.small)
                }
                Button("Update Now") {
                    Task {
                        await viewModel.updateDaemonBinary(startAtBoot: viewModel.daemonInstallState.startAtBoot)
                    }
                }
                .buttonStyle(SettingsPrimaryButtonStyle())
                .disabled(viewModel.isBusy)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
        }
    }
}

// MARK: - Apple System Settings Reusable Components

private struct SettingsCard<Content: View>: View {
    @ViewBuilder let content: () -> Content

    var body: some View {
        content()
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Color.primary.opacity(0.035))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(Color.primary.opacity(0.06), lineWidth: 0.5)
            )
    }
}

private struct CardDivider: View {
    var body: some View {
        Divider()
            .padding(.leading, 14)
            .opacity(0.6)
    }
}

private struct EthernetBadge: View {
    let size: CGFloat

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: size * 0.24, style: .continuous)
                .fill(Color.secondary.opacity(0.72))
            Image(systemName: "ellipsis.rectangle")
                .font(.system(size: size * 0.44, weight: .semibold))
                .foregroundStyle(.white)
        }
        .frame(width: size, height: size)
    }
}

private struct SettingsInfoRow: View {
    let title: String
    let value: String?
    var placeholder: String = ""

    var body: some View {
        let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let isEmpty = trimmed.isEmpty
        HStack(alignment: .firstTextBaseline, spacing: 12) {
            Text(title)
                .font(.system(size: 13))
            Spacer(minLength: 12)
            Text(isEmpty ? placeholder : trimmed)
                .font(.system(size: 13))
                .foregroundStyle(isEmpty ? .tertiary : .secondary)
                .multilineTextAlignment(.trailing)
                .textSelection(.enabled)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 9)
    }
}

private struct SettingsSecondaryButtonStyle: ButtonStyle {
    var minWidth: CGFloat? = nil

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 13))
            .foregroundStyle(.primary)
            .padding(.horizontal, 12)
            .padding(.vertical, 5)
            .frame(minWidth: minWidth)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(Color.primary.opacity(configuration.isPressed ? 0.14 : 0.08))
            )
    }
}

private struct SettingsPrimaryButtonStyle: ButtonStyle {
    var minWidth: CGFloat? = nil

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 13, weight: .medium))
            .foregroundStyle(.white)
            .padding(.horizontal, 14)
            .padding(.vertical, 5)
            .frame(minWidth: minWidth)
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(Color.accentColor.opacity(configuration.isPressed ? 0.8 : 1.0))
            )
    }
}

// MARK: - Daemon Logs Sheet

private struct DaemonLogsSheet: View {
    @ObservedObject var viewModel: RndisViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var logs: [String] = []
    @State private var autoRefresh: Bool = true
    @State private var logGeneration: UInt64 = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Daemon Logs")
                    .font(.headline)
                Spacer()
                Toggle("Auto-refresh", isOn: $autoRefresh)
                    .toggleStyle(.checkbox)
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)

                Button("Copy") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(logs.joined(separator: "\n"), forType: .string)
                }
                .buttonStyle(SettingsSecondaryButtonStyle())

                Button("Clear") {
                    logGeneration &+= 1
                    logs = []
                    Task {
                        await viewModel.clearLogs()
                    }
                }
                .buttonStyle(SettingsSecondaryButtonStyle())

                Button("Refresh") {
                    Task { await refreshLogsOnce() }
                }
                .buttonStyle(SettingsSecondaryButtonStyle())
            }

            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 3) {
                        if logs.isEmpty {
                            Text("No log entries yet.")
                                .foregroundStyle(.secondary)
                                .font(.system(size: 12, design: .monospaced))
                                .padding(8)
                        } else {
                            ForEach(Array(logs.enumerated()), id: \.offset) { idx, line in
                                Text(styledLogLine(line))
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .id(idx)
                            }
                        }
                    }
                    .padding(10)
                }
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color.primary.opacity(0.035))
                )
                .onChange(of: logs.last) { _, _ in
                    if !logs.isEmpty {
                        proxy.scrollTo(logs.count - 1, anchor: .bottom)
                    }
                }
            }

            HStack {
                Spacer()
                Button("Done") {
                    dismiss()
                }
                .keyboardShortcut(.defaultAction)
                .buttonStyle(SettingsPrimaryButtonStyle(minWidth: 64))
            }
        }
        .padding(18)
        .frame(width: 640, height: 420)
        .task(id: autoRefresh) {
            await refreshLogsOnce()
            guard autoRefresh else { return }
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(1500))
                if Task.isCancelled { break }
                await refreshLogsOnce()
            }
        }
    }

    private func refreshLogsOnce() async {
        logGeneration &+= 1
        let gen = logGeneration
        guard let latest = await viewModel.fetchLogs() else { return }
        guard !Task.isCancelled, gen == logGeneration else { return }
        if latest != logs {
            logs = latest
        }
    }

    private func styledLogLine(_ line: String) -> AttributedString {
        var result = AttributedString()

        // 1. Parse leading `[LEVEL]` badge
        var rest = line[...]
        var levelColor: Color = .secondary
        var messageColor: Color = .primary

        if rest.hasPrefix("["), let closeBracket = rest.firstIndex(of: "]") {
            let afterBracket = rest.index(after: closeBracket)
            let badgeText = String(rest[..<afterBracket])
            switch badgeText {
            case "[ERROR]":
                levelColor = Color(nsColor: .systemRed)
                messageColor = Color(nsColor: .systemRed)
            case "[WARN]":
                levelColor = Color(nsColor: .systemOrange)
                messageColor = Color(nsColor: .systemOrange)
            case "[INFO]":
                levelColor = Color(nsColor: .systemGreen)
            case "[DEBUG]":
                levelColor = Color(nsColor: .systemBlue)
            case "[TRACE]":
                levelColor = Color(nsColor: .systemPurple)
            default:
                levelColor = .secondary
            }
            var badge = AttributedString(badgeText)
            badge.foregroundColor = levelColor
            badge.inlinePresentationIntent = .stronglyEmphasized
            result.append(badge)
            rest = rest[afterBracket...]
        }

        // 2. Parse optional ` target::path:` prefix
        if let colonRange = rest.range(of: ": ") {
            let targetPart = String(rest[..<colonRange.upperBound])
            var targetAttr = AttributedString(targetPart)
            targetAttr.foregroundColor = Color(nsColor: .systemTeal)
            result.append(targetAttr)
            rest = rest[colonRange.upperBound...]
        }

        // 3. Highlight `key=value` tokens in the remainder while keeping prose in `messageColor`
        let body = String(rest)
        let tokens = body.split(separator: " ", omittingEmptySubsequences: false)
        for (idx, token) in tokens.enumerated() {
            if idx > 0 {
                result.append(AttributedString(" "))
            }
            if let eqIdx = token.firstIndex(of: "="), eqIdx != token.startIndex {
                let key = String(token[...eqIdx])
                let val = String(token[token.index(after: eqIdx)...])
                var keyAttr = AttributedString(key)
                keyAttr.foregroundColor = Color(nsColor: .systemIndigo)
                var valAttr = AttributedString(val)
                valAttr.foregroundColor = .secondary
                result.append(keyAttr)
                result.append(valAttr)
            } else {
                var textAttr = AttributedString(String(token))
                textAttr.foregroundColor = messageColor
                result.append(textAttr)
            }
        }

        return result
    }
}

// MARK: - Daemon Setup View (shown when daemon is not installed or stopped)

private struct DaemonSetupView: View {
    @ObservedObject var viewModel: RndisViewModel
    @State private var startAtBoot: Bool = true
    @State private var showManualInstructions: Bool = false
    @State private var copiedManual: Bool = false

    private var installState: DaemonInstallState {
        viewModel.daemonInstallState
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                SettingsCard {
                    HStack(spacing: 12) {
                        Image(systemName: installState.isInstalled ? "bolt.slash.circle.fill" : "shippingbox.fill")
                            .font(.system(size: 26))
                            .foregroundStyle(installState.isInstalled ? Color.orange : Color.accentColor)
                            .frame(width: 34, height: 34)

                        VStack(alignment: .leading, spacing: 2) {
                            Text(installState.isInstalled ? "EasyRNDIS Daemon Is Stopped" : "EasyRNDIS Daemon Not Installed")
                                .font(.system(size: 13.5, weight: .semibold))
                            Text(
                                installState.isInstalled
                                    ? "Start the background daemon to bridge USB RNDIS devices to macOS."
                                    : "Install the background daemon once to enable USB RNDIS networking without kexts or disabling SIP."
                            )
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                        }
                        Spacer()
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 12)
                }

                SettingsCard {
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Start daemon automatically at boot")
                                .font(.system(size: 13))
                            Text("When off, the daemon only runs when started manually.")
                                .font(.system(size: 11.5))
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Toggle("", isOn: $startAtBoot)
                            .labelsHidden()
                            .toggleStyle(.switch)
                            .controlSize(.small)
                            .disabled(viewModel.isBusy)
                            .onChange(of: startAtBoot) { _, newValue in
                                if installState.isInstalled && newValue != installState.startAtBoot {
                                    Task {
                                        await viewModel.setStartAtBoot(newValue)
                                        startAtBoot = viewModel.daemonInstallState.startAtBoot
                                    }
                                }
                            }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                }

                HStack(spacing: 10) {
                    if installState.isInstalled {
                        Button("Start Daemon…") {
                            Task { await viewModel.startInstalledDaemon() }
                        }
                        .buttonStyle(SettingsPrimaryButtonStyle(minWidth: 110))
                        .disabled(viewModel.isBusy)

                        if installState.bundledBinaryPath != nil {
                            Button("Reinstall / Update…") {
                                Task { await viewModel.installAndStartDaemon(startAtBoot: startAtBoot) }
                            }
                            .buttonStyle(SettingsSecondaryButtonStyle())
                            .disabled(viewModel.isBusy)
                        }

                        Button("Uninstall…") {
                            Task { await viewModel.uninstallDaemon() }
                        }
                        .buttonStyle(SettingsSecondaryButtonStyle())
                        .disabled(viewModel.isBusy)
                    } else {
                        Button("Install & Start Daemon…") {
                            Task { await viewModel.installAndStartDaemon(startAtBoot: startAtBoot) }
                        }
                        .buttonStyle(SettingsPrimaryButtonStyle(minWidth: 150))
                        .disabled(viewModel.isBusy || installState.bundledBinaryPath == nil)
                    }

                    if viewModel.isBusy {
                        ProgressView()
                            .controlSize(.small)
                    }
                    Spacer()
                }

                if let err = viewModel.daemonActionError {
                    Text(err)
                        .font(.callout)
                        .foregroundStyle(.red)
                }

                SettingsCard {
                    VStack(alignment: .leading, spacing: 8) {
                        Button {
                            withAnimation(.easeInOut(duration: 0.15)) {
                                showManualInstructions.toggle()
                            }
                        } label: {
                            HStack {
                                Image(systemName: showManualInstructions ? "chevron.down" : "chevron.right")
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(.secondary)
                                Text("Manual Terminal Instructions")
                                    .font(.system(size: 12.5, weight: .medium))
                                Spacer()
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)

                        if showManualInstructions {
                            let instructions = DaemonInstaller.manualInstallInstructions(startAtBoot: startAtBoot)
                            Text(instructions)
                                .font(.system(size: 11, design: .monospaced))
                                .textSelection(.enabled)
                                .padding(10)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(
                                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                                        .fill(Color.primary.opacity(0.04))
                                )

                            HStack {
                                Button(copiedManual ? "Copied" : "Copy Commands") {
                                    NSPasteboard.general.clearContents()
                                    NSPasteboard.general.setString(instructions, forType: .string)
                                    copiedManual = true
                                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                                        copiedManual = false
                                    }
                                }
                                .buttonStyle(SettingsSecondaryButtonStyle())

                                Spacer()

                                Text("Or run once: sudo easy-rndis")
                                    .font(.system(size: 11, design: .monospaced))
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 10)
                }
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 16)
        }
        .onAppear {
            viewModel.refreshInstallState()
            startAtBoot = viewModel.daemonInstallState.startAtBoot
        }
        .onChange(of: viewModel.daemonInstallState) { _, newState in
            startAtBoot = newState.startAtBoot
        }
    }
}

// MARK: - Daemon Settings Sheet

private struct DaemonSettingsSheet: View {
    @ObservedObject var viewModel: RndisViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var startAtBoot: Bool = true
    @State private var confirmingUninstall = false

    private var installState: DaemonInstallState {
        viewModel.daemonInstallState
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("Daemon Settings")
                .font(.headline)

            SettingsCard {
                VStack(spacing: 0) {
                    HStack {
                        Text("Status")
                            .font(.system(size: 13))
                        Spacer()
                        HStack(spacing: 6) {
                            Circle()
                                .fill(viewModel.daemonConnected ? Color.green : Color.red)
                                .frame(width: 8, height: 8)
                            Text(viewModel.daemonConnected ? "Running" : "Stopped")
                                .font(.system(size: 13))
                                .foregroundStyle(.secondary)
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 9)

                    CardDivider()

                    SettingsInfoRow(
                        title: "LaunchDaemon",
                        value: installState.isInstalled ? "Installed" : "Not Installed"
                    )

                    CardDivider()

                    SettingsInfoRow(
                        title: "Binary",
                        value: installState.binaryInstalled ? DaemonInstaller.binaryInstallPath : "Not installed"
                    )

                    if installState.isInstalled && installState.bundledBinaryPath != nil {
                        CardDivider()

                        HStack {
                            Text("Build Commit")
                                .font(.system(size: 13))
                            Spacer()
                            HStack(spacing: 6) {
                                Circle()
                                    .fill(viewModel.isDaemonOutdated ? Color.orange : Color.green)
                                    .frame(width: 8, height: 8)
                                Text(commitSummary)
                                    .font(.system(size: 12.5, design: .monospaced))
                                    .foregroundStyle(.secondary)
                            }
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 9)
                    }
                }
            }

            SettingsCard {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Start daemon automatically at boot")
                            .font(.system(size: 13))
                        Text("Runs easy-rndis via launchd when macOS starts.")
                            .font(.system(size: 11.5))
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Toggle("", isOn: $startAtBoot)
                        .labelsHidden()
                        .toggleStyle(.switch)
                        .controlSize(.small)
                        .disabled(viewModel.isBusy || !installState.isInstalled)
                        .onChange(of: startAtBoot) { _, newValue in
                            guard installState.isInstalled, newValue != installState.startAtBoot else { return }
                            Task {
                                await viewModel.setStartAtBoot(newValue)
                                startAtBoot = viewModel.daemonInstallState.startAtBoot
                            }
                        }
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
            }

            HStack(spacing: 8) {
                if !installState.isInstalled {
                    Button("Install & Start Daemon…") {
                        Task { await viewModel.installAndStartDaemon(startAtBoot: startAtBoot) }
                    }
                    .buttonStyle(SettingsPrimaryButtonStyle(minWidth: 140))
                    .disabled(viewModel.isBusy || installState.bundledBinaryPath == nil)
                } else {
                    if viewModel.daemonConnected {
                        Button("Stop Daemon") {
                            Task { await viewModel.stopInstalledDaemon() }
                        }
                        .buttonStyle(SettingsSecondaryButtonStyle())
                        .disabled(viewModel.isBusy)
                    } else {
                        Button("Start Daemon") {
                            Task { await viewModel.startInstalledDaemon() }
                        }
                        .buttonStyle(SettingsPrimaryButtonStyle(minWidth: 100))
                        .disabled(viewModel.isBusy)
                    }

                    if installState.bundledBinaryPath != nil {
                        if viewModel.isDaemonOutdated {
                            Button("Update Binary") {
                                Task { await viewModel.updateDaemonBinary(startAtBoot: startAtBoot) }
                            }
                            .buttonStyle(SettingsPrimaryButtonStyle())
                            .disabled(viewModel.isBusy)
                        } else {
                            Button("Update Binary") {
                                Task { await viewModel.updateDaemonBinary(startAtBoot: startAtBoot) }
                            }
                            .buttonStyle(SettingsSecondaryButtonStyle())
                            .disabled(viewModel.isBusy)
                        }
                    }

                    Button("Uninstall…") {
                        confirmingUninstall = true
                    }
                    .buttonStyle(SettingsSecondaryButtonStyle())
                    .disabled(viewModel.isBusy)
                }

                if viewModel.isBusy {
                    ProgressView()
                        .controlSize(.small)
                }

                Spacer()

                Button("Done") {
                    dismiss()
                }
                .keyboardShortcut(.defaultAction)
                .buttonStyle(SettingsPrimaryButtonStyle(minWidth: 64))
            }

            if let err = viewModel.daemonActionError {
                Text(err)
                    .font(.callout)
                    .foregroundStyle(.red)
            }
        }
        .padding(18)
        .frame(width: 480)
        .onAppear {
            viewModel.daemonActionError = nil
            viewModel.refreshInstallState()
            startAtBoot = viewModel.daemonInstallState.startAtBoot
        }
        .onChange(of: viewModel.daemonInstallState) { _, newState in
            startAtBoot = newState.startAtBoot
        }
        .alert("Uninstall EasyRNDIS Daemon?", isPresented: $confirmingUninstall) {
            Button("Cancel", role: .cancel) {}
            Button("Uninstall", role: .destructive) {
                Task { await viewModel.uninstallDaemon() }
            }
        } message: {
            Text("This will stop the daemon and remove /usr/local/bin/easy-rndis and /Library/LaunchDaemons/com.easyrndis.daemon.plist.")
        }
    }

    private var commitSummary: String {
        let appCommit = installState.appCommit ?? "unknown"
        if viewModel.isDaemonOutdated {
            let daemonCommit = viewModel.runningDaemonCommit ?? "older"
            return "daemon \(daemonCommit) → app \(appCommit)"
        }
        return "\(appCommit) (up to date)"
    }
}
