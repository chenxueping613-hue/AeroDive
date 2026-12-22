import AppKit
import AVFoundation

// Virtual key positions on the standard Mac keyboard. Text uses Unicode instead.
let keyCodes: [String:CGKeyCode] = [
    "a":0,"s":1,"d":2,"f":3,"h":4,"g":5,"z":6,"x":7,"c":8,"v":9,"b":11,
    "q":12,"w":13,"e":14,"r":15,"y":16,"t":17,"1":18,"2":19,"3":20,"4":21,
    "6":22,"5":23,"=":24,"9":25,"7":26,"-":27,"8":28,"0":29,"]":30,"o":31,
    "u":32,"[":33,"i":34,"p":35,"enter":36,"return":36,"l":37,"j":38,"'":39,
    "k":40,";":41,"\\":42,",":43,"/":44,"n":45,"m":46,".":47,"tab":48,
    "space":49,"backspace":51,"esc":53,"escape":53,"home":115,"pageup":116,
    "delete":117,"del":117,"end":119,"pagedown":121,"left":123,"right":124,
    "down":125,"up":126,"f1":122,"f2":120,"f3":99,"f4":118,"f5":96,"f6":97,
    "f7":98,"f8":100,"f9":101,"f10":109,"f11":103,"f12":111
]
func chord(_ keys: [String]) throws -> (CGKeyCode,CGEventFlags) {
    var flags: CGEventFlags = []
    var main: CGKeyCode?
    for k in keys.map({$0.lowercased().trimmingCharacters(in:.whitespaces)}) {
        switch k {
        case "cmd","command","meta": flags.insert(.maskCommand)
        case "ctrl","control": flags.insert(.maskControl)
        case "alt","option","opt": flags.insert(.maskAlternate)
        case "shift": flags.insert(.maskShift)
        default:
            guard main == nil, let code = keyCodes[k] else { throw Failure.invalid }
            main = code
        }
    }
    guard let code = main else { throw Failure.invalid }
    return (code,flags)
}
let ownEvent: Int64 = 0x4145524F
func post(_ event: CGEvent) {
    event.setIntegerValueField(.eventSourceUserData,value:ownEvent)
    event.post(tap:.cghidEventTap)
}
func active() throws {
    var poller = pollfd(fd:STDIN_FILENO,events:Int16(POLLIN),revents:0)
    if poll(&poller,1,0) != 0 { throw Failure.changed }
}
func key(_ code: CGKeyCode,_ flags: CGEventFlags = [],text: String? = nil) throws {
    guard let down = CGEvent(keyboardEventSource:nil,virtualKey:code,keyDown:true),
          let up = CGEvent(keyboardEventSource:nil,virtualKey:code,keyDown:false) else { throw Failure.unavailable }
    try active()
    for event in [down,up] {
        event.flags = flags
        if let s = text {
            let chars = Array(s.utf16)
            chars.withUnsafeBufferPointer { u in
                if let ptr = u.baseAddress { event.keyboardSetUnicodeString(stringLength:u.count,unicodeString:ptr) }
            }
        }
        post(event)
    }
}
func pointer(_ type: CGEventType,_ point: CGPoint,_ button: CGMouseButton = .left,_ count: Int64 = 1) throws {
    guard let event = CGEvent(mouseEventSource:nil,mouseType:type,mouseCursorPosition:point,mouseButton:button) else { throw Failure.unavailable }
    event.setIntegerValueField(.mouseEventClickState,value:count)
    post(event)
}
func input(_ d: Dict) throws {
    guard AXIsProcessTrusted(), let origin = CGEvent(source:nil)?.location else { throw Failure.denied }
    let p = CGPoint(x:d.n("x"),y:d.n("y"))
    try active()
    switch d.s("op") {
    case "move","drag":
        let drag = d.s("op") == "drag"
        if drag { try pointer(.leftMouseDown,origin) }
        var position = origin
        defer { if drag { try? pointer(.leftMouseUp,position) } }
        let ms = min(10000,max(0,d.n("ms")))
        let steps = max(1,ms/10)
        for i in 1...steps {
            try active()
            let t = CGFloat(i)/CGFloat(steps)
            position = CGPoint(x:origin.x+(p.x-origin.x)*t,y:origin.y+(p.y-origin.y)*t)
            try pointer(drag ? .leftMouseDragged : .mouseMoved,position)
            usleep(UInt32(ms*1000/steps))
        }
    case "click":
        let b: CGMouseButton = d.s("button") == "right" ? .right : (d.s("button") == "middle" ? .center : .left)
        let down: CGEventType = b == .left ? .leftMouseDown : (b == .right ? .rightMouseDown : .otherMouseDown)
        let up: CGEventType = b == .left ? .leftMouseUp : (b == .right ? .rightMouseUp : .otherMouseUp)
        for count in 1...(d["double"] as? Bool == true ? 2 : 1) {
            try active()
            try pointer(down,p,b,Int64(count))
            try pointer(up,p,b,Int64(count))
            usleep(30000)
        }
    case "scroll":
        guard let e = CGEvent(scrollWheelEvent2Source:nil,units:.line,wheelCount:1,wheel1:Int32(clamping:d.n("delta")),wheel2:0,wheel3:0) else { throw Failure.unavailable }
        post(e)
    case "keys":
        let (code,flags) = try chord(d["keys"] as? [String] ?? [])
        try key(code,flags)
    case "text":
        if d["clear"] as? Bool == true { try key(0,.maskCommand); usleep(30000); try key(51) }
        var chunk = ""
        for scalar in d.s("text").unicodeScalars {
            if chunk.utf16.count >= 18 {
                try key(0,text:chunk)
                chunk = ""
                usleep(4000)
            }
            chunk.unicodeScalars.append(scalar)
        }
        if !chunk.isEmpty { try key(0,text:chunk) }
        if d["enter"] as? Bool == true { try key(36) }
    default: throw Failure.invalid
    }
}

func microphone() async throws {
    guard await AVCaptureDevice.requestAccess(for:.audio) else { throw Failure.denied }
    let engine = AVAudioEngine()
    let mic = engine.inputNode
    let format = mic.outputFormat(forBus:0)
    guard format.sampleRate > 0, format.channelCount > 0, format.commonFormat == .pcmFormatFloat32, !format.isInterleaved else { throw Failure.unavailable }
    var rate = UInt32(format.sampleRate).littleEndian
    let pipe = FileHandle.standardOutput
    pipe.write(Data(bytes:&rate,count:4))
    mic.installTap(onBus:0,bufferSize:1024,format:format) { buffer,_ in
        if let samples = buffer.floatChannelData {
            pipe.write(Data(bytes:samples[0],count:Int(buffer.frameLength)*4))
        }
    }
    try engine.start()
    while engine.isRunning { try await Task.sleep(nanoseconds:200_000_000) }
    throw Failure.unavailable
}
