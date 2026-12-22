import AppKit
import ApplicationServices
import ScreenCaptureKit
import Vision

typealias Dict = [String: Any]
enum Failure: Error { case unavailable, denied, changed, invalid }

func emit(_ value: Any) {
    guard var bytes = try? JSONSerialization.data(withJSONObject: value, options: [.fragmentsAllowed]) else { exit(2) }
    bytes.append(10)
    FileHandle.standardOutput.write(bytes)
}
func readRequest() -> Dict? {
    guard let line = readLine() else { return nil }
    return try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? Dict
}
extension Dictionary where Key == String, Value == Any {
    func n(_ key: String) -> Int { self[key] as? Int ?? 0 }
    func s(_ key: String) -> String { self[key] as? String ?? "" }
    func rect(_ key: String) -> CGRect {
        let d = self[key] as? Dict ?? [:]
        return CGRect(x: d.n("x"), y: d.n("y"), width: d.n("width"), height: d.n("height"))
    }
}
func box(_ r: CGRect) -> Dict {
    ["x":Int(r.minX),"y":Int(r.minY),"width":Int(r.width),"height":Int(r.height)]
}
func displays() throws -> [CGRect] {
    var count: UInt32 = 0
    guard CGGetActiveDisplayList(0,nil,&count) == .success, count > 0 else { throw Failure.unavailable }
    var list = [CGDirectDisplayID](repeating:0,count:Int(count))
    guard CGGetActiveDisplayList(count,&list,&count) == .success else { throw Failure.unavailable }
    return list.prefix(Int(count)).map { CGDisplayBounds($0) }
}
func capture(_ d: Dict) async throws -> [Any] {
    guard CGPreflightScreenCaptureAccess(), AXIsProcessTrusted() else { throw Failure.denied }
    let content = try await SCShareableContent.excludingDesktopWindows(false,onScreenWindowsOnly:true)
    let point = d["point"] as? [Int]
    let screen = content.displays.first { display in
        if let p = point, p.count == 2 { return display.frame.contains(CGPoint(x:p[0],y:p[1])) }
        return display.displayID == CGMainDisplayID()
    }
    guard let display = screen else { throw Failure.changed }
    let cfg = SCStreamConfiguration()
    cfg.width = Int(display.frame.width)
    cfg.height = Int(display.frame.height)
    cfg.showsCursor = false
    let filter = SCContentFilter(display:display,excludingWindows:[])
    let image = try await SCScreenshotManager.captureImage(contentFilter:filter,configuration:cfg)
    guard let png = NSBitmapImageRep(cgImage:image).representation(using:.png,properties:[:]) else { throw Failure.unavailable }
    return [box(display.frame),png.base64EncodedString()]
}
func recognize(_ d: Dict) throws -> [Dict] {
    guard let data = Data(base64Encoded:d.s("image")) else { throw Failure.invalid }
    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    let langs = try request.supportedRecognitionLanguages()
    let preferred = d.s("lang")
    if langs.contains(preferred) { request.recognitionLanguages = [preferred] }
    else { request.automaticallyDetectsLanguage = true }
    try VNImageRequestHandler(data:data,options:[:]).perform([request])
    let r = d.rect("rect")
    var rows = [Dict]()
    for line in request.results ?? [] {
        guard rows.count < d.n("max"), let text = line.topCandidates(1).first else { continue }
        let b = line.boundingBox
        let area = CGRect(x:r.minX+b.minX*r.width,y:r.minY+(1-b.maxY)*r.height,width:b.width*r.width,height:b.height*r.height)
        guard d.rect("roi").contains(CGPoint(x:area.midX,y:area.midY)) else { continue }
        rows.append(["id":d.n("id")+rows.count,"control_type":"OcrText","name":text.string,"rect":box(area),"is_enabled":true,"is_offscreen":false])
    }
    return rows
}
func windows() throws -> [Dict] {
    guard CGPreflightScreenCaptureAccess(),
          let all = CGWindowListCopyWindowInfo([.optionOnScreenOnly,.excludeDesktopElements],kCGNullWindowID) as? [Dict]
    else { throw Failure.denied }
    let front = NSWorkspace.shared.frontmostApplication?.processIdentifier
    var found = false
    var result = [Dict]()
    for w in all where w.n("kCGWindowLayer") == 0 {
        guard let b = w["kCGWindowBounds"] as? Dict else { continue }
        let r = CGRect(x:b.n("X"),y:b.n("Y"),width:b.n("Width"),height:b.n("Height"))
        guard !r.isEmpty else { continue }
        let pid = w.n("kCGWindowOwnerPID")
        let active = !found && Int32(pid) == front
        found = found || active
        result.append(["pid":pid,"hwnd":w.n("kCGWindowNumber"),"class_name":w.s("kCGWindowOwnerName"),
                       "title":w.s("kCGWindowName"),"rect":box(r),"is_foreground":active])
    }
    return result
}
func attr(_ e: AXUIElement, _ key: String) -> CFTypeRef? {
    var v: CFTypeRef?
    return AXUIElementCopyAttributeValue(e,key as CFString,&v) == .success ? v : nil
}
func frame(_ e: AXUIElement) -> CGRect? {
    guard let a = attr(e,"AXPosition"),let b = attr(e,"AXSize"),
          CFGetTypeID(a) == AXValueGetTypeID(), CFGetTypeID(b) == AXValueGetTypeID() else { return nil }
    var p = CGPoint.zero, size = CGSize.zero
    guard AXValueGetValue(a as! AXValue,.cgPoint,&p),AXValueGetValue(b as! AXValue,.cgSize,&size) else { return nil }
    return CGRect(origin:p,size:size)
}
func resolve(_ w: Dict) throws -> AXUIElement {
    guard AXIsProcessTrusted(), w.n("pid") > 0 else { throw Failure.denied }
    let app = AXUIElementCreateApplication(Int32(w.n("pid")))
    let list = attr(app,"AXWindows") as? [AXUIElement] ?? []
    let matches = list.filter { e in
        guard let r = frame(e),r == w.rect("rect") else { return false }
        return (attr(e,"AXTitle") as? String ?? "") == w.s("title")
    }
    guard matches.count == 1 else { throw Failure.changed }
    return matches[0]
}
func accessibility(_ op: String,_ d: Dict) throws -> Any {
    let list = try windows()
    if op == "focus" {
        guard let w = list.first(where: { $0.n("hwnd") == d.n("hwnd") && $0.n("pid") == d.n("pid") && $0.s("title") == d.s("title") }),
              let app = NSRunningApplication(processIdentifier:Int32(w.n("pid"))) else { throw Failure.changed }
        let target = try resolve(w)
        guard app.activate(options:[]), AXUIElementPerformAction(target,"AXRaise" as CFString) == .success else { throw Failure.denied }
        usleep(80000)
        return NSNull()
    }
    guard let w = list.first(where:{$0["is_foreground"] as? Bool == true}) else { throw Failure.changed }
    if op == "elements", (d["window"] as? Dict)?.n("hwnd") != w.n("hwnd") { throw Failure.changed }
    var queue = [try resolve(w)]
    var rows = [Dict]()
    var matches = [AXUIElement]()
    let t = d["target"] as? Dict ?? [:]
    var index = 0
    while index < queue.count {
        if index >= 1500 { throw Failure.unavailable }
        let e = queue[index]
        index += 1
        let role = attr(e,"AXRole") as? String ?? ""
        if attr(e,"AXSubrole") as? String == "AXSecureTextField" { continue }
        queue += attr(e,"AXChildren") as? [AXUIElement] ?? []
        guard let r = frame(e), !r.isEmpty, role != "AXWindow", role != "AXGroup" else { continue }
        var name = attr(e,"AXTitle") as? String ?? ""
        if name.isEmpty { name = attr(e,"AXDescription") as? String ?? "" }
        if name.isEmpty && role == "AXStaticText" { name = attr(e,"AXValue") as? String ?? "" }
        let id = attr(e,"AXIdentifier") as? String ?? ""
        let enabled = attr(e,"AXEnabled") as? Bool ?? true
        let kind = String(role.dropFirst(2))
        if op == "elements" {
            guard d.rect("rect").intersects(r) else { continue }
            rows.append(["id":rows.count+1,"control_type":kind,"name":name,"automation_id":id,"rect":box(r),"is_enabled":enabled,"is_offscreen":false])
            if rows.count >= d.n("max") { break }
        } else if enabled && (!id.isEmpty || !name.isEmpty) && t.s("automation_id") == id && t.s("name") == name && t.s("control_type") == kind && t.rect("rect") == r {
            matches.append(e)
        }
    }
    if op == "elements" { return rows }
    guard matches.count == 1, try windows().first(where:{$0["is_foreground"] as? Bool == true})?.n("hwnd") == w.n("hwnd") else { throw Failure.changed }
    let e = matches[0]
    if op == "press" {
        guard AXUIElementPerformAction(e,"AXPress" as CFString) == .success else { throw Failure.unavailable }
        return "AXPress"
    }
    var settable: DarwinBoolean = false
    guard AXUIElementIsAttributeSettable(e,"AXValue" as CFString,&settable) == .success && settable.boolValue else { return false }
    guard AXUIElementSetAttributeValue(e,"AXValue" as CFString,d.s("text") as CFString) == .success else { throw Failure.changed }
    return true
}
