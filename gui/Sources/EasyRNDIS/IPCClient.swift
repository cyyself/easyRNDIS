import Darwin
import Foundation

struct DeviceStatus: Codable, Identifiable, Equatable {
    let id: String
    let name: String
    let vendorId: String
    let productId: String
    let busId: String
    let deviceAddress: Int
    let serial: String?
    let usbSpeed: String?
    let interface: String?
    let connected: Bool
    let active: Bool
    let macAddress: String?
    let mtu: Int
    let ipv4Address: String?
    let ipv4Netmask: String?
    let ipv4Router: String?
    let ipv6Addresses: [String]
    let ipv6PrefixLength: Int?
    let ipv6Router: String?
    let dnsServers: [String]
    let searchDomains: [String]
    let lowDataMode: Bool?
    let rxBytes: UInt64
    let txBytes: UInt64
    let rxPackets: UInt64
    let txPackets: UInt64

    enum CodingKeys: String, CodingKey {
        case id, name, serial, interface, connected, active, mtu
        case vendorId = "vendor_id"
        case productId = "product_id"
        case busId = "bus_id"
        case deviceAddress = "device_address"
        case usbSpeed = "usb_speed"
        case macAddress = "mac_address"
        case ipv4Address = "ipv4_address"
        case ipv4Netmask = "ipv4_netmask"
        case ipv4Router = "ipv4_router"
        case ipv6Addresses = "ipv6_addresses"
        case ipv6PrefixLength = "ipv6_prefix_length"
        case ipv6Router = "ipv6_router"
        case dnsServers = "dns_servers"
        case searchDomains = "search_domains"
        case lowDataMode = "low_data_mode"
        case rxBytes = "rx_bytes"
        case txBytes = "tx_bytes"
        case rxPackets = "rx_packets"
        case txPackets = "tx_packets"
    }

    var primaryIpv6Address: String? {
        ipv6Addresses.first
    }
}

struct IPCResponse: Decodable {
    let ok: Bool
    let error: String?
    let daemonCommit: String?
    let devices: [DeviceStatus]?
    let logs: [String]?

    enum CodingKeys: String, CodingKey {
        case ok, error, devices, logs
        case daemonCommit = "daemon_commit"
    }
}

struct StatusSnapshot {
    let devices: [DeviceStatus]
    let daemonCommit: String?
}

enum IPCError: LocalizedError {
    case connectionFailed(String)
    case daemonError(String)
    case invalidResponse

    var errorDescription: String? {
        switch self {
        case .connectionFailed(let msg): return "Daemon not reachable: \(msg)"
        case .daemonError(let msg): return msg
        case .invalidResponse: return "Invalid response from easy-rndis daemon"
        }
    }
}

final class IPCClient: Sendable {
    let socketPath: String

    init(socketPath: String = "/var/run/easy-rndis.sock") {
        self.socketPath = socketPath
    }

    func fetchStatus() async throws -> StatusSnapshot {
        let resp = try await send(["cmd": "status"])
        return StatusSnapshot(devices: resp.devices ?? [], daemonCommit: resp.daemonCommit)
    }

    func setLowDataMode(deviceId: String, enabled: Bool) async throws {
        _ = try await send(["cmd": "set_low_data_mode", "id": deviceId, "enabled": enabled])
    }

    func fetchLogs() async throws -> [String] {
        let resp = try await send(["cmd": "get_logs"])
        return resp.logs ?? []
    }

    func clearLogs() async throws {
        _ = try await send(["cmd": "clear_logs"])
    }

    private func send(_ payload: [String: Any]) async throws -> IPCResponse {
        let data = try JSONSerialization.data(withJSONObject: payload, options: [])
        return try await sendRaw(data)
    }

    private func sendRaw(_ jsonData: Data) async throws -> IPCResponse {
        let path = self.socketPath
        return try await Task.detached(priority: .userInitiated) {
            try Self.exchangeSync(socketPath: path, payload: jsonData)
        }.value
    }

    private static func exchangeSync(socketPath: String, payload: Data) throws -> IPCResponse {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw IPCError.connectionFailed(String(cString: strerror(errno)))
        }
        defer { close(fd) }

        var noSigPipe: Int32 = 1
        _ = setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))

        var tv = timeval(tv_sec: 5, tv_usec: 0)
        _ = setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        _ = setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = socketPath.utf8CString
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        guard pathBytes.count <= maxLen else {
            throw IPCError.connectionFailed("Socket path too long")
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { rawBuf in
            pathBytes.withUnsafeBytes { srcBuf in
                rawBuf.copyMemory(from: srcBuf)
            }
        }

        let connectResult = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { saPtr in
                Darwin.connect(fd, saPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard connectResult == 0 else {
            throw IPCError.connectionFailed(String(cString: strerror(errno)))
        }

        var lineData = payload
        lineData.append(0x0A)
        try lineData.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            var totalSent = 0
            while totalSent < lineData.count {
                let n = Darwin.write(fd, base.advanced(by: totalSent), lineData.count - totalSent)
                if n < 0 {
                    if errno == EINTR { continue }
                    throw IPCError.connectionFailed(String(cString: strerror(errno)))
                }
                if n == 0 {
                    throw IPCError.connectionFailed("Socket closed during write")
                }
                totalSent += n
            }
        }

        var responseData = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        var sawNewline = false
        while true {
            let n = Darwin.read(fd, &buffer, buffer.count)
            if n < 0 {
                if errno == EINTR { continue }
                throw IPCError.connectionFailed(String(cString: strerror(errno)))
            }
            if n == 0 { break }
            responseData.append(contentsOf: buffer[0..<n])
            if responseData.contains(0x0A) {
                sawNewline = true
                break
            }
        }

        guard sawNewline, !responseData.isEmpty else {
            throw IPCError.invalidResponse
        }
        let lineSlice: Data
        if let nlIndex = responseData.firstIndex(of: 0x0A) {
            lineSlice = responseData[..<nlIndex]
        } else {
            lineSlice = responseData
        }

        let decoded = try JSONDecoder().decode(IPCResponse.self, from: lineSlice)
        if !decoded.ok {
            throw IPCError.daemonError(decoded.error ?? "Unknown daemon error")
        }
        return decoded
    }
}
