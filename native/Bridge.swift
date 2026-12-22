import AppKit
import AVFoundation
import Vision

@main
struct Bridge {
    static func main() {
        guard CommandLine.arguments.count == 2, let d = readRequest() else { exit(2) }
        let op = CommandLine.arguments[1]
        do {
            switch op {
            case "input": try input(d)
            case "cursor":
                guard let p = CGEvent(source:nil)?.location else { throw Failure.unavailable }
                emit([Int(p.x),Int(p.y)])
            case "displays": emit(try displays().map(box))
            case "geometry":
                let screens = try displays()
                emit(["primary_rect":box(CGDisplayBounds(CGMainDisplayID())),"virtual_rect":box(screens.reduce(CGRect.null){ $0.union($1) }),"dpi_x":72,"dpi_y":72] as Dict)
            case "authorize":
                let options = ["AXTrustedCheckOptionPrompt":true] as CFDictionary
                _ = AXIsProcessTrustedWithOptions(options)
                _ = CGRequestScreenCaptureAccess()
                _ = CGRequestListenEventAccess()
                emit(NSNull())
            case "languages_ui": emit(Locale.preferredLanguages)
            case "permissions":
                emit(["accessibility":AXIsProcessTrusted(),"screen":CGPreflightScreenCaptureAccess(),
                      "input":CGPreflightListenEventAccess(),"microphone":AVCaptureDevice.authorizationStatus(for:.audio) == .authorized])
            case "windows": emit(try windows())
            case "press","value","elements","focus": emit(try accessibility(op,d))
            case "capture","mic":
                Task {
                    do {
                        if op == "capture" { emit(try await capture(d)) }
                        else { try await microphone() }
                        exit(0)
                    } catch { exit(1) }
                }
                dispatchMain()
            case "languages": emit(try VNRecognizeTextRequest().supportedRecognitionLanguages())
            case "ocr": emit(try recognize(d))
            case "copy":
                let board = NSPasteboard.general
                board.clearContents()
                guard board.setString(d.s("text"),forType:.string) else { throw Failure.unavailable }
                emit(NSNull())
            case "pasteboard": emit(NSPasteboard.general.string(forType:.string) ?? "")
            case "selftest":
                let (code,flags) = try chord(["cmd","a"])
                guard code == 0, flags == .maskCommand,
                      (try? chord(["unknown"])) == nil,
                      (try? chord(["a","b"])) == nil,
                      (["rect":box(CGRect(x:-10,y:5,width:2,height:8))] as Dict).rect("rect").minX == -10 else { throw Failure.invalid }
                emit("ok")
            default:
                _ = NSApplication.shared
                NSApp.setActivationPolicy(.accessory)
                switch op {
                case "confirm":
                    let alert = NSAlert()
                    alert.messageText = d.s("title")
                    alert.informativeText = d.s("message")
                    alert.addButton(withTitle:d.s("cancel"))
                    alert.addButton(withTitle:d.s("allow"))
                    alert.window.level = .floating
                    NSApp.activate(ignoringOtherApps:true)
                    emit(alert.runModal() == .alertSecondButtonReturn)
                case "overlay": overlay(d)
                case "guard": try emergency(d)
                case "bar","wait": try commandBar(d.s("hotkey"),once:op == "wait",labels:d["labels"] as? [String] ?? [])
                default: throw Failure.invalid
                }
            }
        } catch {
            FileHandle.standardError.write(Data("AeroDive native \(op) failed: \(error)\n".utf8))
            exit(1)
        }
    }
}
