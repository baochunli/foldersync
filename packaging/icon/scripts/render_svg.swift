import AppKit
import WebKit

// Headless macOS WebKit SVG -> transparent PNG renderer (no GUI window).
// Usage: render_svg <input.svg> <output.png> <size>
guard CommandLine.arguments.count == 4,
      let size = Int(CommandLine.arguments[3]), size > 0 else {
    fputs("Usage: render_svg <input.svg> <output.png> <size>\n", stderr)
    exit(2)
}

let svgPath = CommandLine.arguments[1]
let outPath = CommandLine.arguments[2]

let app = NSApplication.shared
app.setActivationPolicy(.prohibited)

final class SVGRenderer: NSObject, WKNavigationDelegate {
    let webView: WKWebView
    let outPath: String
    let size: Int

    init(html: String, outPath: String, size: Int) {
        self.outPath = outPath
        self.size = size
        let cfg = WKWebViewConfiguration()
        webView = WKWebView(frame: NSRect(x: 0, y: 0, width: size, height: size), configuration: cfg)
        webView.setValue(false, forKey: "drawsBackground")
        super.init()
        webView.navigationDelegate = self
        webView.loadHTMLString(html, baseURL: nil)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
            let snapCfg = WKSnapshotConfiguration()
            snapCfg.rect = CGRect(x: 0, y: 0, width: self.size, height: self.size)
            snapCfg.snapshotWidth = NSNumber(value: self.size)
            webView.takeSnapshot(with: snapCfg) { img, err in
                guard let img = img, err == nil else {
                    fputs("Snapshot error: \(String(describing: err))\n", stderr)
                    exit(1)
                }
                guard let finalRep = NSBitmapImageRep(
                    bitmapDataPlanes: nil,
                    pixelsWide: self.size,
                    pixelsHigh: self.size,
                    bitsPerSample: 8,
                    samplesPerPixel: 4,
                    hasAlpha: true,
                    isPlanar: false,
                    colorSpaceName: .deviceRGB,
                    bytesPerRow: 0,
                    bitsPerPixel: 0
                ) else {
                    fputs("Failed to allocate bitmap\n", stderr)
                    exit(1)
                }
                finalRep.size = NSSize(width: self.size, height: self.size)
                NSGraphicsContext.saveGraphicsState()
                let ctx = NSGraphicsContext(bitmapImageRep: finalRep)
                NSGraphicsContext.current = ctx
                ctx?.imageInterpolation = .high
                img.draw(
                    in: NSRect(x: 0, y: 0, width: self.size, height: self.size),
                    from: .zero,
                    operation: .copy,
                    fraction: 1.0
                )
                NSGraphicsContext.restoreGraphicsState()

                guard let png = finalRep.representation(using: .png, properties: [:]) else {
                    fputs("Failed to encode PNG\n", stderr)
                    exit(1)
                }
                do {
                    try png.write(to: URL(fileURLWithPath: self.outPath))
                    exit(0)
                } catch {
                    fputs("Write error: \(error)\n", stderr)
                    exit(1)
                }
            }
        }
    }

    func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        fputs("Navigation error: \(error)\n", stderr)
        exit(1)
    }
}

guard let svg = try? String(contentsOfFile: svgPath, encoding: .utf8) else {
    fputs("Cannot read SVG at \(svgPath)\n", stderr)
    exit(1)
}

let html = """
<!doctype html><html><head><meta charset="utf-8"><style>
html, body { margin: 0; padding: 0; width: \(size)px; height: \(size)px; background: transparent; overflow: hidden; }
svg { display: block; width: \(size)px; height: \(size)px; }
</style></head><body>\(svg)</body></html>
"""

let renderer = SVGRenderer(html: html, outPath: outPath, size: size)
withExtendedLifetime(renderer) {
    app.run()
}
