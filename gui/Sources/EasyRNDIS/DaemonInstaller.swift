import CryptoKit
import Foundation

struct DaemonInstallState: Equatable {
    let binaryInstalled: Bool
    let plistInstalled: Bool
    let startAtBoot: Bool
    let bundledBinaryPath: String?
    let appCommit: String?
    let needsUpdate: Bool
    let plistNeedsMigration: Bool

    var isInstalled: Bool {
        binaryInstalled && plistInstalled
    }
}

enum DaemonInstallerError: LocalizedError {
    case bundledBinaryMissing
    case userCancelled
    case commandFailed(String)

    var errorDescription: String? {
        switch self {
        case .bundledBinaryMissing:
            return "Bundled easy-rndis binary not found inside EasyRNDIS.app. Build the app with scripts/build-app.sh."
        case .userCancelled:
            return "Administrator authorization was cancelled."
        case .commandFailed(let detail):
            return detail
        }
    }
}

enum DaemonInstaller {
    static let binaryInstallPath = "/usr/local/bin/easy-rndis"
    static let plistInstallPath = "/Library/LaunchDaemons/com.easyrndis.daemon.plist"
    static let launchdLabel = "com.easyrndis.daemon"
    static let socketPath = "/var/run/easy-rndis.sock"
    static let logPath = "/var/log/easy-rndis.log"

    private static let cachedBundledHash: String? = {
        let candidate = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/easy-rndis")
            .path
        return sha256File(atPath: candidate)
    }()

    private static var cachedInstalledMeta: (size: UInt64, mtime: Date, hash: String)?
    private static let cacheLock = NSLock()

    static func inspect() -> DaemonInstallState {
        let fm = FileManager.default
        let binaryInstalled = fm.isExecutableFile(atPath: binaryInstallPath)
        let plistInstalled = fm.fileExists(atPath: plistInstallPath)

        var startAtBoot = true
        var plistNeedsMigration = false
        if plistInstalled,
           let data = fm.contents(atPath: plistInstallPath),
           let plist = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil) as? [String: Any] {
            if let runAtLoad = plist["RunAtLoad"] as? Bool {
                startAtBoot = runAtLoad
            }
            if (plist["ProcessType"] as? String) != "Interactive" {
                plistNeedsMigration = true
            }
        }

        let candidate = Bundle.main.bundleURL
            .appendingPathComponent("Contents/MacOS/easy-rndis")
            .path
        let bundled = fm.isExecutableFile(atPath: candidate) ? candidate : nil

        var needsUpdate = plistNeedsMigration
        if !needsUpdate, binaryInstalled, let bundledHash = cachedBundledHash {
            if let installedHash = installedBinaryHash() {
                needsUpdate = (installedHash != bundledHash)
            }
        }

        let appCommit = (Bundle.main.object(forInfoDictionaryKey: "EasyRNDISGitCommit") as? String)?
            .trimmingCharacters(in: .whitespacesAndNewlines)

        return DaemonInstallState(
            binaryInstalled: binaryInstalled,
            plistInstalled: plistInstalled,
            startAtBoot: startAtBoot,
            bundledBinaryPath: bundled,
            appCommit: appCommit?.isEmpty == false ? appCommit : nil,
            needsUpdate: needsUpdate,
            plistNeedsMigration: plistNeedsMigration
        )
    }

    private static func installedBinaryHash() -> String? {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: binaryInstallPath),
              let size = (attrs[.size] as? NSNumber)?.uint64Value,
              let mtime = attrs[.modificationDate] as? Date else {
            return nil
        }

        cacheLock.lock()
        if let cached = cachedInstalledMeta, cached.size == size, cached.mtime == mtime {
            let hash = cached.hash
            cacheLock.unlock()
            return hash
        }
        cacheLock.unlock()

        guard let fresh = sha256File(atPath: binaryInstallPath) else { return nil }
        cacheLock.lock()
        cachedInstalledMeta = (size: size, mtime: mtime, hash: fresh)
        cacheLock.unlock()
        return fresh
    }

    private static func sha256File(atPath path: String) -> String? {
        guard let handle = FileHandle(forReadingAtPath: path) else { return nil }
        defer { try? handle.close() }
        var hasher = SHA256()
        while true {
            let chunk = handle.readData(ofLength: 65_536)
            if chunk.isEmpty { break }
            hasher.update(data: chunk)
        }
        let digest = hasher.finalize()
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    static func manualInstallInstructions(startAtBoot: Bool) -> String {
        let flag = startAtBoot ? "" : " --no-boot"
        return """
        # Install and start the background daemon:
        sudo /Applications/EasyRNDIS.app/Contents/MacOS/easy-rndis install\(flag)

        # Uninstall later:
        sudo easy-rndis uninstall
        """
    }

    static func installAndStart(startAtBoot: Bool) async throws {
        let state = inspect()
        guard let sourceBinary = state.bundledBinaryPath ?? (state.binaryInstalled ? binaryInstallPath : nil) else {
            throw DaemonInstallerError.bundledBinaryMissing
        }

        let tmpPlist = try writeTempPlist(startAtBoot: startAtBoot)
        defer { try? FileManager.default.removeItem(at: tmpPlist) }

        let copyBinaryCmd: String
        if sourceBinary != binaryInstallPath {
            copyBinaryCmd = "/usr/bin/install -m 755 -o root -g wheel \(shellQuote(sourceBinary)) \(shellQuote(binaryInstallPath)) && "
        } else {
            copyBinaryCmd = ""
        }

        let startStep = startAtBoot
            ? "/bin/launchctl bootstrap system \(shellQuote(plistInstallPath))"
            : "/bin/launchctl bootstrap system \(shellQuote(plistInstallPath)) && /bin/launchctl kickstart system/\(launchdLabel)"

        let script = """
        /bin/mkdir -p /usr/local/bin /Library/LaunchDaemons && \
        (/bin/launchctl bootout system/\(launchdLabel) 2>/dev/null || true) && \
        \(waitForBootoutSnippet) && \
        \(copyBinaryCmd)/usr/bin/install -m 644 -o root -g wheel \(shellQuote(tmpPlist.path)) \(shellQuote(plistInstallPath)) && \
        \(startStep)
        """
        try await runPrivileged(script)
    }

    /// Fast, atomic binary update: installs the new binary and uses `launchctl kickstart -k`
    /// when already loaded, avoiding the `bootout`/`bootstrap` race.
    static func updateBinary(startAtBoot: Bool) async throws {
        let state = inspect()
        guard let sourceBinary = state.bundledBinaryPath else {
            throw DaemonInstallerError.bundledBinaryMissing
        }
        guard state.plistInstalled && !state.plistNeedsMigration else {
            try await installAndStart(startAtBoot: startAtBoot)
            return
        }

        let script = """
        /usr/bin/install -m 755 -o root -g wheel \(shellQuote(sourceBinary)) \(shellQuote(binaryInstallPath)) && \
        if /bin/launchctl print system/\(launchdLabel) >/dev/null 2>&1; then \
            /bin/launchctl kickstart -k system/\(launchdLabel); \
        else \
            /bin/launchctl bootstrap system \(shellQuote(plistInstallPath)) && \
            /bin/launchctl kickstart system/\(launchdLabel); \
        fi
        """
        try await runPrivileged(script)
    }

    static func setStartAtBoot(_ startAtBoot: Bool, currentlyRunning: Bool) async throws {
        let tmpPlist = try writeTempPlist(startAtBoot: startAtBoot)
        defer { try? FileManager.default.removeItem(at: tmpPlist) }

        let script: String
        if currentlyRunning {
            let reloadStep = startAtBoot
                ? "/bin/launchctl bootstrap system \(shellQuote(plistInstallPath))"
                : "/bin/launchctl bootstrap system \(shellQuote(plistInstallPath)) && /bin/launchctl kickstart system/\(launchdLabel)"
            script = """
            (/bin/launchctl bootout system/\(launchdLabel) 2>/dev/null || true) && \
            \(waitForBootoutSnippet) && \
            /usr/bin/install -m 644 -o root -g wheel \(shellQuote(tmpPlist.path)) \(shellQuote(plistInstallPath)) && \
            \(reloadStep)
            """
        } else {
            // Keep daemon stopped for now; update plist on disk for next boot.
            script = """
            (/bin/launchctl bootout system/\(launchdLabel) 2>/dev/null || true) && \
            \(waitForBootoutSnippet) && \
            /usr/bin/install -m 644 -o root -g wheel \(shellQuote(tmpPlist.path)) \(shellQuote(plistInstallPath))
            """
        }
        try await runPrivileged(script)
    }

    private static var waitForBootoutSnippet: String {
        """
        loaded=1; \
        for _ in $(/usr/bin/seq 1 50); do \
            /bin/launchctl print system/\(launchdLabel) >/dev/null 2>&1; \
            rc=$?; \
            if [ "$rc" -eq 113 ]; then \
                loaded=0; break; \
            elif [ "$rc" -ne 0 ]; then \
                echo "launchctl print failed with exit code $rc" >&2; exit 1; \
            fi; \
            /bin/sleep 0.2; \
        done; \
        if [ "$loaded" -ne 0 ]; then \
            echo "Timed out waiting for \(launchdLabel) to unload" >&2; exit 1; \
        fi
        """
    }

    static func startDaemon() async throws {
        let script = """
        (/bin/launchctl print system/\(launchdLabel) >/dev/null 2>&1 || /bin/launchctl bootstrap system \(shellQuote(plistInstallPath))) && \
        /bin/launchctl kickstart system/\(launchdLabel)
        """
        try await runPrivileged(script)
    }

    static func stopDaemon() async throws {
        let script = """
        (/bin/launchctl bootout system/\(launchdLabel) 2>/dev/null || true) && \
        \(waitForBootoutSnippet)
        """
        try await runPrivileged(script)
    }

    static func uninstallDaemon() async throws {
        let script = """
        (/bin/launchctl bootout system/\(launchdLabel) 2>/dev/null || true) && \
        \(waitForBootoutSnippet) && \
        /bin/rm -f \(shellQuote(plistInstallPath)) \(shellQuote(binaryInstallPath)) \(shellQuote(socketPath))
        """
        try await runPrivileged(script)
    }

    static func readLowDataMode(interface: String) -> Bool {
        let prefsPath = "/Library/Preferences/SystemConfiguration/preferences.plist"
        guard let data = FileManager.default.contents(atPath: prefsPath),
              let plist = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil) as? [String: Any],
              let currentSetPath = plist["CurrentSet"] as? String else {
            return false
        }
        let setId = (currentSetPath as NSString).lastPathComponent
        guard let sets = plist["Sets"] as? [String: Any],
              let currentSet = sets[setId] as? [String: Any],
              let network = currentSet["Network"] as? [String: Any],
              let interfaces = network["Interface"] as? [String: Any],
              let ifDict = interfaces[interface] as? [String: Any] else {
            return false
        }
        if let num = ifDict["EnableLowDataMode"] as? NSNumber {
            return num.boolValue
        }
        return false
    }

    private static func writeTempPlist(startAtBoot: Bool) throws -> URL {
        let dict: [String: Any] = [
            "Label": launchdLabel,
            "ProgramArguments": [binaryInstallPath, "run", "--socket", socketPath],
            "RunAtLoad": startAtBoot,
            "KeepAlive": startAtBoot,
            "ProcessType": "Interactive",
            "StandardOutPath": logPath,
            "StandardErrorPath": logPath,
        ]
        let data = try PropertyListSerialization.data(fromPropertyList: dict, format: .xml, options: 0)
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("com.easyrndis.daemon.\(UUID().uuidString).plist")
        try data.write(to: url, options: .atomic)
        return url
    }

    private static func shellQuote(_ value: String) -> String {
        "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private static func runPrivileged(_ shellCommand: String) async throws {
        try await Task.detached(priority: .userInitiated) {
            let process = Process()
            process.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
            process.arguments = [
                "-e", "on run argv",
                "-e", "do shell script (item 1 of argv) with administrator privileges",
                "-e", "end run",
                "--",
                shellCommand,
            ]
            let stderrPipe = Pipe()
            process.standardOutput = Pipe()
            process.standardError = stderrPipe

            try process.run()
            process.waitUntilExit()

            guard process.terminationStatus == 0 else {
                let errData = stderrPipe.fileHandleForReading.readDataToEndOfFile()
                let errText = String(data: errData, encoding: .utf8)?
                    .trimmingCharacters(in: .whitespacesAndNewlines) ?? "Command failed"
                if errText.contains("-128") || errText.localizedCaseInsensitiveContains("User canceled") {
                    throw DaemonInstallerError.userCancelled
                }
                throw DaemonInstallerError.commandFailed(errText)
            }
        }.value
    }
}
