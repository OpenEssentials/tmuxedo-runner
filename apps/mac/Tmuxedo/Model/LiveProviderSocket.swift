import Darwin
import Foundation

/// One connection to the runner's `live.sock` (LiveProvider): lines in on a thread of
/// its own, writes on a serial queue. Reconnects every few seconds while the runner is
/// away; a write that would block for long drops the picture rather than the app.
final class LiveProviderSocket: @unchecked Sendable {
    private let path: URL
    private let queue = DispatchQueue(label: "dev.tmuxedo.mac.live-provider")
    private var fd: Int32 = -1
    private var stopped = false
    /// A command from the runner (on the socket's own thread).
    var onCommand: ((LiveProvider.Command) -> Void)?
    /// Connected (true) or gone (false), on the socket's own thread.
    var onConnection: ((Bool) -> Void)?

    init(path: URL) { self.path = path }

    func start() {
        let t = Thread { [weak self] in self?.run() }
        t.name = "live-provider"
        t.start()
    }

    func stop() {
        queue.sync {
            stopped = true
            if fd >= 0 { shutdown(fd, SHUT_RDWR) }
        }
    }

    /// Send whole messages; nothing is sent while disconnected.
    func send(_ parts: Data...) {
        queue.async { [self] in
            guard fd >= 0 else { return }
            for p in parts where !writeAll(p) {
                shutdown(fd, SHUT_RDWR)
                return
            }
        }
    }

    private let lock = NSLock()
    private var picturesQueued = 0

    /// Send a picture unless the last one is still on its way (a slow reader gets fewer
    /// pictures, never a growing queue). False: skipped.
    @discardableResult
    func sendPicture(_ header: Data, _ body: Data) -> Bool {
        lock.lock()
        guard picturesQueued == 0 else { lock.unlock(); return false }
        picturesQueued += 1
        lock.unlock()
        queue.async { [self] in
            if fd >= 0, !(writeAll(header) && writeAll(body)) { shutdown(fd, SHUT_RDWR) }
            lock.lock()
            picturesQueued -= 1
            lock.unlock()
        }
        return true
    }

    private func writeAll(_ d: Data) -> Bool {
        d.withUnsafeBytes { buf -> Bool in
            var off = 0
            while off < buf.count {
                let n = write(fd, buf.baseAddress!.advanced(by: off), buf.count - off)
                if n <= 0 { return false }
                off += n
            }
            return true
        }
    }

    private func run() {
        while !queue.sync(execute: { stopped }) {
            if let s = connect() {
                queue.sync { fd = s }
                onConnection?(true)
                readLines(s)
                queue.sync { close(s); fd = -1 }
                onConnection?(false)
            }
            Thread.sleep(forTimeInterval: 3)
        }
    }

    private func connect() -> Int32? {
        let s = socket(AF_UNIX, SOCK_STREAM, 0)
        guard s >= 0 else { return nil }
        var on: Int32 = 1
        setsockopt(s, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        var tv = timeval(tv_sec: 2, tv_usec: 0)
        setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let p = Array(path.path.utf8CString)
        guard p.count <= MemoryLayout.size(ofValue: addr.sun_path) else { close(s); return nil }
        withUnsafeMutableBytes(of: &addr.sun_path) { dst in
            p.withUnsafeBytes { src in dst.copyMemory(from: UnsafeRawBufferPointer(rebasing: src[0..<p.count])) }
        }
        let rc = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { Darwin.connect(s, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
        }
        if rc != 0 { close(s); return nil }
        return s
    }

    private func readLines(_ s: Int32) {
        var buf = Data()
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            let n = read(s, &chunk, chunk.count)
            if n <= 0 { return }
            buf.append(contentsOf: chunk[0..<n])
            while let nl = buf.firstIndex(of: 0x0A) {
                let line = buf[buf.startIndex..<nl]
                buf.removeSubrange(buf.startIndex...nl)
                if let c = LiveProvider.parse(Data(line)) { onCommand?(c) }
            }
            if buf.count > 1 << 20 { return }
        }
    }
}
