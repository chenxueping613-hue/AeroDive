import AppKit

func monitorParent() {
    DispatchQueue.global().async {
        while readLine() != nil {}
        exit(0)
    }
}
func emergency(_ d: Dict) throws {
    guard AXIsProcessTrusted(), CGPreflightListenEventAccess() else { throw Failure.denied }
    var last = -1.0
    var dx = 0.0, dy = 0.0
    var previous = -1.0
    guard let token = NSEvent.addGlobalMonitorForEvents(matching:[.keyDown,.mouseMoved,.leftMouseDragged,.rightMouseDragged],handler:{ e in
        if e.cgEvent?.getIntegerValueField(.eventSourceUserData) == ownEvent { return }
        if e.type == .keyDown {
            if d["esc"] as? Bool == true && e.keyCode == 53 && !e.isARepeat {
                if e.timestamp - last < 0.5 { emit("esc"); last = -1 } else { last = e.timestamp }
            }
        } else {
            if e.timestamp - previous > 0.15 { dx = 0; dy = 0 }
            previous = e.timestamp
            dx += Double(e.deltaX)
            dy += Double(e.deltaY)
            if hypot(dx,dy) >= Double(d.n("threshold")) { emit("mouse"); dx = 0; dy = 0 }
        }
    }) else { throw Failure.denied }
    emit("ready")
    monitorParent()
    withExtendedLifetime(token) { NSApp.run() }
}

final class Panel: NSPanel {
    override var canBecomeKey: Bool { true }
}
final class CommandBar: NSObject, NSWindowDelegate {
    let panel = Panel(contentRect:NSRect(x:0,y:0,width:760,height:50),styleMask:[.borderless,.nonactivatingPanel],backing:.buffered,defer:false)
    let field = NSTextField(frame:NSRect(x:10,y:10,width:420,height:30))
    init(labels:[String]) {
        super.init()
        panel.level = .floating
        panel.collectionBehavior = [.canJoinAllSpaces,.fullScreenAuxiliary]
        panel.delegate = self
        panel.isReleasedWhenClosed = false
        panel.hidesOnDeactivate = false
        field.placeholderString = "AeroDive"
        field.target = self
        field.action = #selector(submit)
        panel.contentView?.addSubview(field)
        for (i,title) in labels.enumerated() {
            let button = NSButton(title:title,target:self,action:#selector(tap(_:)))
            button.tag = i
            button.frame = NSRect(x:435+64*i,y:9,width:64,height:32)
            panel.contentView?.addSubview(button)
        }
        panel.center()
    }
    func toggle() {
        if panel.isVisible { hide(); return }
        emit("show")
        panel.makeKeyAndOrderFront(nil)
        panel.makeFirstResponder(field)
    }
    func hide() {
        if panel.isVisible { panel.orderOut(nil); emit("hide") }
    }
    @objc func submit() {
        let text = field.stringValue.trimmingCharacters(in:.whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        field.stringValue = ""
        hide()
        emit("submit:"+text)
    }
    @objc func tap(_ sender:NSButton) {
        if sender.tag == 0 { submit(); return }
        hide()
        if sender.tag == 4 { exit(0) }
        emit(["","voice","mode","stop"][sender.tag])
    }
    func windowDidResignKey(_ notification:Notification) { hide() }
}
func commandBar(_ spec:String,once:Bool,labels:[String]) throws {
    guard AXIsProcessTrusted(), CGPreflightListenEventAccess() else { throw Failure.denied }
    let (code,flags) = try chord(spec.components(separatedBy:"+"))
    guard once || labels.count == 5 else { throw Failure.invalid }
    let bar = CommandBar(labels:labels)
    let hit: (NSEvent)->Bool = { event in
        let mods: CGEventFlags = [.maskControl,.maskShift,.maskAlternate,.maskCommand]
        guard !event.isARepeat,event.keyCode == code,
              event.cgEvent?.flags.intersection(mods) == flags else { return false }
        if once { emit(NSNull()); exit(0) }
        bar.toggle()
        return true
    }
    guard let global = NSEvent.addGlobalMonitorForEvents(matching:.keyDown,handler:{ _ = hit($0) }),
          let local = NSEvent.addLocalMonitorForEvents(matching:.keyDown,handler:{ e in
              if e.keyCode == 53 { bar.hide(); return nil }
              return hit(e) ? nil : e
          }) else { throw Failure.denied }
    if !once { monitorParent() }
    withExtendedLifetime((global,local)) { NSApp.run() }
}
func floatPanel() -> NSPanel {
    let panel = NSPanel(contentRect:.zero,styleMask:[.borderless,.nonactivatingPanel],backing:.buffered,defer:false)
    panel.isOpaque = false
    panel.backgroundColor = .clear
    panel.ignoresMouseEvents = true
    panel.level = .statusBar
    panel.hidesOnDeactivate = false
    panel.collectionBehavior = [.canJoinAllSpaces,.fullScreenAuxiliary]
    return panel
}
func overlay(_ d:Dict) {
    let status = floatPanel(), mark = floatPanel()
    let label = NSTextField(labelWithString:"")
    label.textColor = .white
    label.alignment = .center
    status.backgroundColor = .black.withAlphaComponent(0.8)
    status.contentView?.addSubview(label)
    let title = NSTextField(labelWithString:"")
    title.textColor = .black
    title.backgroundColor = .cyan
    title.drawsBackground = true
    mark.contentView?.addSubview(title)
    mark.contentView?.wantsLayer = true
    mark.contentView?.layer?.borderColor = NSColor.cyan.cgColor
    mark.contentView?.layer?.borderWidth = 3
    var timer: Timer?
    func update(_ data: Dict) {
        let screen = NSScreen.screens.first?.frame ?? .zero
        status.setFrame(NSRect(x:screen.midX-230,y:screen.maxY-78,width:460,height:32),display:true)
        label.frame = NSRect(x:5,y:6,width:450,height:20)
        label.stringValue = data.s("text")
        status.orderFrontRegardless()
        timer?.invalidate()
        mark.orderOut(nil)
        if let m = data["mark"] as? Dict, m.n("ms") > 0 {
            let r = m.rect("rect")
            mark.setFrame(NSRect(x:r.minX,y:screen.maxY-r.maxY,width:r.width,height:r.height),display:true)
            title.stringValue = m.s("label")
            title.sizeToFit()
            mark.orderFrontRegardless()
            timer = Timer.scheduledTimer(withTimeInterval:Double(m.n("ms"))/1000,repeats:false) { _ in mark.orderOut(nil) }
        }
    }
    update(d)
    DispatchQueue.global().async {
        while let data = readRequest() { DispatchQueue.main.async { update(data) } }
        exit(0)
    }
    NSApp.run()
}
