// Modified for RustDesk's versioned desktop textures.

import Cocoa
import FlutterMacOS

public class TextureRgbaRendererPlugin: NSObject, FlutterPlugin {
    
    private var renderer: Dictionary<Int64, TextRgba> = [:]
    private var texture_registry: FlutterTextureRegistry?
    private var desktopRenderer: [Int64: RdDesktopTextureV1] = [:]
    private weak var registrar: FlutterPluginRegistrar?
    private weak var desktopWindow: NSWindow?
    private var desktopWindowClosing = false
    
  public static func register(with registrar: FlutterPluginRegistrar) {
    let channel = FlutterMethodChannel(name: "texture_rgba_renderer", binaryMessenger: registrar.messenger)
    let instance = TextureRgbaRendererPlugin()
    instance.registrar = registrar
    instance.setTextureRegistry(registry: registrar.textures)
    registrar.addMethodCallDelegate(instance, channel: channel)
  }
    
    public func setTextureRegistry(registry: FlutterTextureRegistry) {
        texture_registry = registry
    }

    deinit {
        NotificationCenter.default.removeObserver(self)
        for texture in desktopRenderer.values { texture.retire() }
    }

    private func watchDesktopWindow() {
        guard let window = registrar?.view?.window, window !== desktopWindow else { return }
        NotificationCenter.default.removeObserver(self, name: NSWindow.willCloseNotification, object: nil)
        desktopWindow = window
        desktopWindowClosing = false
        NotificationCenter.default.addObserver(self, selector: #selector(desktopWillClose(_:)),
                                               name: NSWindow.willCloseNotification, object: window)
    }

    @objc private func desktopWillClose(_ notification: Notification) {
        desktopWindowClosing = true
        let textures = desktopRenderer
        desktopRenderer.removeAll()
        for texture in textures.values {
            texture.retire()
            texture_registry?.unregisterTexture(texture.textureId)
        }
    }

    private func desktopArgs(_ call: FlutterMethodCall) -> (Int64, RdView)? {
        guard let args = call.arguments as? [String: Any], let key = args["key"] as? Int64,
              let view = args["view"] as? Int64, view > 0 else { return nil }
        return (key, RdView(view))
    }

  public func handle(_ call: FlutterMethodCall, result: @escaping FlutterResult) {
    switch call.method {
    case "getPlatformVersion":
      result("macOS " + ProcessInfo.processInfo.operatingSystemVersionString)
    case "createTextureV1":
        guard Thread.isMainThread, let (key, view) = desktopArgs(call),
              renderer[key] == nil, desktopRenderer[key] == nil, let registry = texture_registry else {
            result(-1)
            return
        }
        watchDesktopWindow()
        guard !desktopWindowClosing, let texture = RdDesktopTextureV1.register(view: view, registry: registry) else {
            result(-1)
            return
        }
        desktopRenderer[key] = texture
        result(texture.textureId)
    case "closeTextureV1":
        guard Thread.isMainThread, let (key, view) = desktopArgs(call),
              let texture = desktopRenderer[key], texture.view == view else {
            result(false)
            return
        }
        desktopRenderer.removeValue(forKey: key)
        texture.retire()
        texture_registry?.unregisterTexture(texture.textureId)
        result(true)
    case "createTexture":
        let args = call.arguments as! Dictionary<String, Any?>
        let key = args["key"] as! Int64
        if (renderer[key] != nil || desktopRenderer[key] != nil) {
            result(-1)
        } else {
            let textRgba = TextRgba.new(registry: texture_registry)
            renderer[key] = textRgba
            result(textRgba.textureId)
        }
    case "closeTexture":
        let args = call.arguments as! Dictionary<String, Any?>
        let key = args["key"] as! Int64
        if (renderer[key] != nil) {
            if (-1 != renderer[key]?.textureId) {
                texture_registry?.unregisterTexture(renderer[key]?.textureId ?? -1)
            }
            result(true)
        } else {
            result(false)
        }
        
    case "onRgba":
        let args = call.arguments as! Dictionary<String, Any?>
        let key = args["key"] as! Int64
        let data = args["data"] as! FlutterStandardTypedData
        let height = args["height"] as! Int
        let width = args["width"] as! Int
        let stride_align = args["stride_align"] as! Int
        let textureRgba = renderer[key] ?? desktopRenderer[key]
        if (textureRgba == nil) {
            result(false)
        } else {
            result(textureRgba!.markFrameAvaliable(data: data.data, width: width, height: height, stride_align: stride_align))
        }
    case "getTexturePtr":
        let args = call.arguments as! Dictionary<String, Any?>
        let key = args["key"] as! Int64
        if let texture = desktopRenderer[key] {
            result(texture.legacyCookie)
            return
        }
        let textureRgba = renderer[key]
        if (textureRgba == nil) {
            result(0)
        } else {
            let unmanaged = Unmanaged.passUnretained(textureRgba!)
            let intAddr = UInt(bitPattern: unmanaged.toOpaque())
            result(intAddr)
        }
    default:
      result(FlutterMethodNotImplemented)
    }
  }
}

