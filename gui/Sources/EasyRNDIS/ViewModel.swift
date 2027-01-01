import Foundation
import SwiftUI

@MainActor
final class RndisViewModel: ObservableObject {
    @Published var devices: [DeviceStatus] = []
    @Published var selectedDeviceId: String?
    @Published var daemonConnected: Bool = false
    @Published var runningDaemonCommit: String?
    @Published var daemonInstallState: DaemonInstallState = DaemonInstaller.inspect()
    @Published var daemonActionError: String?
    @Published var isBusy: Bool = false

    var isDaemonOutdated: Bool {
        if daemonInstallState.needsUpdate {
            return true
        }
        if daemonConnected,
           let appCommit = daemonInstallState.appCommit,
           appCommit != "unknown" {
            guard let running = runningDaemonCommit, running != "unknown" else {
                // Older daemon without commit reporting -> outdated
                return true
            }
            if running != appCommit {
                return true
            }
        }
        return false
    }

    let client: IPCClient
    private var pollTask: Task<Void, Never>?
    private var activeObservers: Int = 0
    private var refreshGeneration: UInt64 = 0

    init(socketPath: String = "/var/run/easy-rndis.sock") {
        self.client = IPCClient(socketPath: socketPath)
    }

    var selectedDevice: DeviceStatus? {
        if let id = selectedDeviceId, let found = devices.first(where: { $0.id == id }) {
            return found
        }
        return devices.first
    }

    func startPolling() {
        activeObservers += 1
        guard pollTask == nil else { return }
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                await self?.refresh()
                try? await Task.sleep(for: .milliseconds(1500))
            }
        }
    }

    func stopPolling() {
        activeObservers = max(0, activeObservers - 1)
        if activeObservers == 0 {
            pollTask?.cancel()
            pollTask = nil
        }
    }

    func refresh() async {
        daemonInstallState = DaemonInstaller.inspect()
        refreshGeneration &+= 1
        let gen = refreshGeneration
        do {
            let snapshot = try await client.fetchStatus()
            guard gen == refreshGeneration else { return }
            if !daemonConnected {
                daemonActionError = nil
            }
            daemonConnected = true
            runningDaemonCommit = snapshot.daemonCommit
            devices = snapshot.devices
            if selectedDeviceId == nil || !snapshot.devices.contains(where: { $0.id == selectedDeviceId }) {
                selectedDeviceId = snapshot.devices.first?.id
            }
        } catch {
            guard gen == refreshGeneration else { return }
            daemonConnected = false
            runningDaemonCommit = nil
            devices = []
        }
    }

    func fetchLogs() async -> [String]? {
        try? await client.fetchLogs()
    }

    func clearLogs() async {
        try? await client.clearLogs()
    }

    func setLowDataMode(for device: DeviceStatus, enabled: Bool) async throws {
        try await client.setLowDataMode(deviceId: device.id, enabled: enabled)
        await refresh()
    }

    func refreshInstallState() {
        daemonInstallState = DaemonInstaller.inspect()
    }

    func installAndStartDaemon(startAtBoot: Bool) async {
        isBusy = true
        daemonActionError = nil
        defer { isBusy = false }
        do {
            try await DaemonInstaller.installAndStart(startAtBoot: startAtBoot)
            await waitForDaemonReady()
        } catch {
            daemonActionError = error.localizedDescription
            refreshInstallState()
        }
    }

    func updateDaemonBinary(startAtBoot: Bool) async {
        isBusy = true
        daemonActionError = nil
        defer { isBusy = false }
        do {
            try await DaemonInstaller.updateBinary(startAtBoot: startAtBoot)
            await waitForDaemonReady()
        } catch {
            daemonActionError = error.localizedDescription
            refreshInstallState()
        }
    }

    func setStartAtBoot(_ enabled: Bool) async {
        isBusy = true
        daemonActionError = nil
        defer { isBusy = false }
        do {
            let wasRunning = daemonConnected
            try await DaemonInstaller.setStartAtBoot(enabled, currentlyRunning: wasRunning)
            if wasRunning {
                await waitForDaemonReady()
            } else {
                await refresh()
            }
        } catch {
            daemonActionError = error.localizedDescription
            refreshInstallState()
        }
    }

    func startInstalledDaemon() async {
        isBusy = true
        daemonActionError = nil
        defer { isBusy = false }
        do {
            try await DaemonInstaller.startDaemon()
            await waitForDaemonReady()
        } catch {
            daemonActionError = error.localizedDescription
            refreshInstallState()
        }
    }

    /// Poll briefly until the restarted daemon finishes binding its Unix socket so the UI
    /// transitions smoothly without flashing "Offline".
    private func waitForDaemonReady() async {
        for _ in 0..<15 {
            if let snapshot = try? await client.fetchStatus() {
                daemonInstallState = DaemonInstaller.inspect()
                daemonConnected = true
                runningDaemonCommit = snapshot.daemonCommit
                daemonActionError = nil
                devices = snapshot.devices
                if selectedDeviceId == nil || !snapshot.devices.contains(where: { $0.id == selectedDeviceId }) {
                    selectedDeviceId = snapshot.devices.first?.id
                }
                return
            }
            try? await Task.sleep(for: .milliseconds(200))
        }
        await refresh()
    }

    func stopInstalledDaemon() async {
        isBusy = true
        daemonActionError = nil
        defer { isBusy = false }
        do {
            try await DaemonInstaller.stopDaemon()
            try? await Task.sleep(for: .milliseconds(400))
            await refresh()
        } catch {
            daemonActionError = error.localizedDescription
            refreshInstallState()
        }
    }

    func uninstallDaemon() async {
        isBusy = true
        daemonActionError = nil
        defer { isBusy = false }
        do {
            try await DaemonInstaller.uninstallDaemon()
            try? await Task.sleep(for: .milliseconds(400))
            await refresh()
        } catch {
            daemonActionError = error.localizedDescription
            refreshInstallState()
        }
    }
}
