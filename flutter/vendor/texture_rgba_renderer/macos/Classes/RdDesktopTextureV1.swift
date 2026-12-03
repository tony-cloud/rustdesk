import CoreVideo
import FlutterMacOS
import Foundation

@objc(RdDesktopTextureV1)
public final class RdDesktopTextureV1: TextRgba {
    private enum Phase {
        case registering, fresh, legacy, selected, retired
    }

    private enum Pull {
        case none, legacy, selected((RdView) -> RdImage?)
    }

    private static let lock = NSLock()
    private static var callbacks: RdDesktopCallbacksV1?
    private static var issuedViews = Set<RdView>()
    private static var liveViews: [RdView: RdDesktopTextureV1] = [:]
    private static var wakeCredits = 0
    private static let wakeLimit = 8

    let view: RdView
    private weak var desktopRegistry: FlutterTextureRegistry?
    private var phase = Phase.registering
    private var wakeQueued = false
    private var latestTicket: RdTicket = 0

    private init(view: RdView, registry: FlutterTextureRegistry) {
        self.view = view
        desktopRegistry = registry
        super.init()
    }

    private static func underLock<T>(_ operation: () -> T) -> T {
        lock.lock()
        defer { lock.unlock() }
        return operation()
    }

    static func register(view: RdView, registry: FlutterTextureRegistry) -> RdDesktopTextureV1? {
        guard Thread.isMainThread, view > 0, view <= UInt64(Int64.max),
              underLock({ callbacks != nil && issuedViews.insert(view).inserted }) else {
            return nil
        }
        let texture = RdDesktopTextureV1(view: view, registry: registry)
        texture.textureId = registry.register(texture)
        guard texture.textureId > 0 else {
            texture.retire()
            return nil
        }
        let registered = underLock {
            guard texture.phase == .registering else { return false }
            texture.phase = .fresh
            liveViews[view] = texture
            return true
        }
        return registered ? texture : nil
    }

    @objc(installCallbacks:)
    public static func installCallbacks(_ address: UnsafeRawPointer) -> Int32 {
        let incoming = address.assumingMemoryBound(to: RdDesktopCallbacksV1.self).pointee
        return underLock {
            if let current = callbacks {
                guard current.struct_size == incoming.struct_size,
                      unsafeBitCast(current.will_mark, to: UInt.self) == unsafeBitCast(incoming.will_mark, to: UInt.self),
                      unsafeBitCast(current.copy_for_engine, to: UInt.self) == unsafeBitCast(incoming.copy_for_engine, to: UInt.self),
                      unsafeBitCast(current.view_closed, to: UInt.self) == unsafeBitCast(incoming.view_closed, to: UInt.self) else {
                    return Int32(RD_DESKTOP_INVALID)
                }
            } else {
                callbacks = incoming
            }
            return Int32(RD_DESKTOP_OK)
        }
    }

    @objc(enqueueMarkForView:ticket:)
    public static func enqueueMark(view: RdView, ticket: RdTicket) -> Int32 {
        guard view > 0, ticket > 0 else { return Int32(RD_DESKTOP_INVALID) }
        let (status, schedule): (Int32, Bool) = underLock {
            guard let texture = liveViews[view] else { return (Int32(RD_DESKTOP_GONE), false) }
            guard texture.phase == .fresh || texture.phase == .selected else {
                return (Int32(RD_DESKTOP_INVALID), false)
            }
            guard ticket > texture.latestTicket else { return (Int32(RD_DESKTOP_OK), false) }
            if texture.wakeQueued {
                texture.latestTicket = ticket
                return (Int32(RD_DESKTOP_OK), false)
            }
            guard wakeCredits < wakeLimit else { return (Int32(RD_DESKTOP_LIMIT), false) }
            wakeCredits += 1
            texture.wakeQueued = true
            texture.latestTicket = ticket
            return (Int32(RD_DESKTOP_OK), true)
        }
        if schedule {
            DispatchQueue.main.async { drainMark(view: view) }
        }
        return status
    }

    private static func drainMark(view: RdView) {
        // A retired view cannot return its credit while its block still occupies the queue.
        defer { underLock { wakeCredits -= 1 } }
        let request: (RdDesktopTextureV1, RdTicket, RdDesktopCallbacksV1)? = underLock {
            guard let texture = liveViews[view], let callbacks = callbacks else { return nil }
            texture.wakeQueued = false
            return (texture, texture.latestTicket, callbacks)
        }
        guard let (texture, ticket, callbacks) = request,
              callbacks.will_mark?(view, ticket) == Int32(RD_DESKTOP_OK) else { return }

        let selected = underLock {
            guard texture.phase == .fresh || texture.phase == .selected else { return false }
            texture.phase = .selected
            return true
        }
        guard selected, let registry = texture.desktopRegistry else {
            texture.retire()
            return
        }
        registry.textureFrameAvailable(texture.textureId)
    }

    @discardableResult
    func retire() -> Bool {
        let retirement: (Bool, RdDesktopCallbacksV1?) = Self.underLock {
            guard phase != .retired else { return (false, nil) }
            phase = .retired
            Self.liveViews.removeValue(forKey: view)
            return (true, Self.callbacks)
        }
        retirement.1?.view_closed?(view)
        return retirement.0
    }

    @objc(onTextureUnregistered:)
    func engineUnregistered(_ texture: NSObject) {
        if texture === self { retire() }
    }

    public override func copyPixelBuffer() -> Unmanaged<CVPixelBuffer>? {
        let pull: Pull = Self.underLock {
            switch phase {
            case .legacy:
                return .legacy
            case .selected:
                if let copy = Self.callbacks?.copy_for_engine { return .selected(copy) }
                return .none
            case .registering, .fresh, .retired:
                return .none
            }
        }
        switch pull {
        case .none:
            return nil
        case .legacy:
            return super.copyPixelBuffer()
        case let .selected(copy):
            guard let image = copy(view) else { return nil }
            return Unmanaged.fromOpaque(image)
        }
    }

    var legacyCookie: Int64 {
        Self.underLock { phase == .retired ? 0 : Int64(bitPattern: (view << 1) | 1) }
    }

    @objc(writeLegacyForView:buffer:len:width:height:strideAlign:)
    public static func writeLegacy(view: RdView, buffer: UnsafePointer<UInt8>?, len: Int,
                                   width: Int, height: Int, strideAlign: Int) {
        guard let buffer = buffer, len > 0, width > 0, height > 0,
              let texture = underLock({ liveViews[view] }) else { return }
        _ = texture.markFrameAvaliableRaw(buffer: buffer, len: len, width: width,
                                          height: height, stride_align: strideAlign)
    }

    public override func markFrameAvaliableRaw(buffer: UnsafePointer<UInt8>, len: Int, width: Int,
                                               height: Int, stride_align: Int) -> Bool {
        let legacy = Self.underLock {
            guard phase == .fresh || phase == .legacy else { return false }
            phase = .legacy
            return true
        }
        guard legacy else { return false }
        return super.markFrameAvaliableRaw(buffer: buffer, len: len, width: width,
                                            height: height, stride_align: stride_align)
    }

    override func markLegacyFrameAvailable() {
        guard Self.underLock({ phase == .legacy }) else { return }
        desktopRegistry?.textureFrameAvailable(textureId)
    }
}
