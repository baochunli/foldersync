import CoreGraphics
import Foundation

// Renders a monochrome single-color SVG outline master into a pure-vector,
// transparent-background macOS template PDF via CoreGraphics (no GUI window).
// Usage: render_sidebar_pdf <input.svg> <output.pdf>

guard CommandLine.arguments.count == 3 else {
    fputs("Usage: render_sidebar_pdf <input.svg> <output.pdf>\n", stderr)
    exit(2)
}

let svgPath = CommandLine.arguments[1]
let pdfPath = CommandLine.arguments[2]

struct StrokeShape {
    let path: CGPath
    let lineWidth: CGFloat
    let lineCap: CGLineCap
    let lineJoin: CGLineJoin
}

func rejectSVG(_ message: String) -> Never {
    fputs("SVG error: \(message)\n", stderr)
    exit(1)
}

func parseLineCap(_ raw: String) -> CGLineCap {
    switch raw {
    case "butt": return .butt
    case "round": return .round
    case "square": return .square
    default: rejectSVG("unsupported stroke-linecap '\(raw)'")
    }
}

func parseLineJoin(_ raw: String) -> CGLineJoin {
    switch raw {
    case "miter": return .miter
    case "round": return .round
    case "bevel": return .bevel
    default: rejectSVG("unsupported stroke-linejoin '\(raw)'")
    }
}

// Convert SVG elliptical arc endpoint parameterization to center parameterization
// per SVG 1.1 F.6.5 and append cubic-approximated or circular CGPath arc segments.
func appendSVGArc(
    to path: CGMutablePath,
    from start: CGPoint,
    rx rxIn: Double,
    ry ryIn: Double,
    xAxisRotationDeg phiDeg: Double,
    largeArc: Bool,
    sweep: Bool,
    to end: CGPoint
) {
    if start == end { return }
    var rx = abs(rxIn)
    var ry = abs(ryIn)
    if rx == 0 || ry == 0 {
        path.addLine(to: end)
        return
    }
    let phi = phiDeg * .pi / 180.0
    let cosPhi = cos(phi)
    let sinPhi = sin(phi)

    let dx2 = Double(start.x - end.x) / 2.0
    let dy2 = Double(start.y - end.y) / 2.0
    let x1p = cosPhi * dx2 + sinPhi * dy2
    let y1p = -sinPhi * dx2 + cosPhi * dy2

    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry)
    if lambda > 1.0 {
        let s = sqrt(lambda)
        rx *= s
        ry *= s
    }

    let rx2 = rx * rx
    let ry2 = ry * ry
    let x1p2 = x1p * x1p
    let y1p2 = y1p * y1p
    let num = max(0.0, rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2)
    let den = rx2 * y1p2 + ry2 * x1p2
    let coef = (largeArc == sweep ? -1.0 : 1.0) * (den > 0 ? sqrt(num / den) : 0.0)
    let cxp = coef * (rx * y1p / ry)
    let cyp = coef * (-ry * x1p / rx)

    let cx = cosPhi * cxp - sinPhi * cyp + Double(start.x + end.x) / 2.0
    let cy = sinPhi * cxp + cosPhi * cyp + Double(start.y + end.y) / 2.0

    func angle(_ ux: Double, _ uy: Double, _ vx: Double, _ vy: Double) -> Double {
        let dot = ux * vx + uy * vy
        let len = sqrt(ux * ux + uy * uy) * sqrt(vx * vx + vy * vy)
        let clamped = max(-1.0, min(1.0, dot / len))
        let sign = (ux * vy - uy * vx) < 0 ? -1.0 : 1.0
        return sign * acos(clamped)
    }

    let vx1 = (x1p - cxp) / rx
    let vy1 = (y1p - cyp) / ry
    let vx2 = (-x1p - cxp) / rx
    let vy2 = (-y1p - cyp) / ry

    let theta1 = angle(1.0, 0.0, vx1, vy1)
    var dTheta = angle(vx1, vy1, vx2, vy2)
    if !sweep && dTheta > 0 { dTheta -= 2.0 * .pi }
    if sweep && dTheta < 0 { dTheta += 2.0 * .pi }

    // Approximate in segments of <= 90 degrees with exact cubic Beziers.
    let segs = max(1, Int(ceil(abs(dTheta) / (.pi / 2.0))))
    let step = dTheta / Double(segs)
    let alpha = (4.0 / 3.0) * tan(step / 4.0)

    func mapPt(_ px: Double, _ py: Double) -> CGPoint {
        let x = cosPhi * rx * px - sinPhi * ry * py + cx
        let y = sinPhi * rx * px + cosPhi * ry * py + cy
        return CGPoint(x: x, y: y)
    }

    var t = theta1
    for _ in 0..<segs {
        let t2 = t + step
        let cos1 = cos(t), sin1 = sin(t)
        let cos2 = cos(t2), sin2 = sin(t2)
        let cp1 = mapPt(cos1 - alpha * sin1, sin1 + alpha * cos1)
        let cp2 = mapPt(cos2 + alpha * sin2, sin2 - alpha * cos2)
        let dst = mapPt(cos2, sin2)
        path.addCurve(to: dst, control1: cp1, control2: cp2)
        t = t2
    }
}

// Keep every nonseparator character so unsupported commands or punctuation
// cannot disappear between valid numbers.
let svgTokenPattern = try! NSRegularExpression(pattern: #"[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?|[^ \t\r\n,]"#)

func svgTokens(_ text: String) -> [String] {
    let source = text as NSString
    return svgTokenPattern.matches(in: text, range: NSRange(location: 0, length: source.length))
        .map { source.substring(with: $0.range) }
}

func finiteNumber(_ text: String) -> Double? {
    guard let number = Double(text), number.isFinite else { return nil }
    return number
}

func svgNumbers(_ text: String) -> [Double]? {
    let tokens = svgTokens(text)
    let numbers = tokens.compactMap(finiteNumber)
    return tokens.count == numbers.count ? numbers : nil
}

func parseSVGPath(_ d: String) -> CGPath {
    let tokens = svgTokens(d)
    guard tokens.first == "M" else { rejectSVG("path data must start with an absolute M command") }

    let path = CGMutablePath()
    var i = 0
    var cmd: Character = " "
    var cur = CGPoint.zero
    var start = CGPoint.zero

    func nextDouble() -> Double {
        guard i < tokens.count, let v = finiteNumber(tokens[i]) else {
            rejectSVG("expected a finite number in path data near token \(i + 1)")
        }
        i += 1
        return v
    }

    func nextArcFlag() -> Bool {
        guard i < tokens.count, tokens[i] == "0" || tokens[i] == "1" else {
            rejectSVG("expected a separate 0 or 1 arc flag near path token \(i + 1)")
        }
        i += 1
        return tokens[i - 1] == "1"
    }

    while i < tokens.count {
        let tok = tokens[i]
        if tok.count == 1, let ch = tok.first, ch.isLetter {
            cmd = ch
            i += 1
            if cmd == "Z" || cmd == "z" {
                path.closeSubpath()
                cur = start
                continue
            }
        }
        switch cmd {
        case "M":
            let p = CGPoint(x: nextDouble(), y: nextDouble())
            path.move(to: p)
            cur = p
            start = p
            cmd = "L"
        case "L":
            let p = CGPoint(x: nextDouble(), y: nextDouble())
            path.addLine(to: p)
            cur = p
        case "C":
            let c1 = CGPoint(x: nextDouble(), y: nextDouble())
            let c2 = CGPoint(x: nextDouble(), y: nextDouble())
            let p = CGPoint(x: nextDouble(), y: nextDouble())
            path.addCurve(to: p, control1: c1, control2: c2)
            cur = p
        case "A":
            let rx = nextDouble()
            let ry = nextDouble()
            let rot = nextDouble()
            let la = nextArcFlag()
            let sw = nextArcFlag()
            let p = CGPoint(x: nextDouble(), y: nextDouble())
            appendSVGArc(to: path, from: cur, rx: rx, ry: ry, xAxisRotationDeg: rot, largeArc: la, sweep: sw, to: p)
            cur = p
        default:
            rejectSVG("unsupported path data near token \(i + 1): '\(tok)'")
        }
    }
    return path
}

func parsePolyline(_ pointsAttr: String) -> CGPath {
    guard let nums = svgNumbers(pointsAttr), nums.count >= 4, nums.count % 2 == 0 else {
        rejectSVG("polyline points must contain at least two finite coordinate pairs")
    }
    let path = CGMutablePath()
    path.move(to: CGPoint(x: nums[0], y: nums[1]))
    var idx = 2
    while idx < nums.count {
        path.addLine(to: CGPoint(x: nums[idx], y: nums[idx + 1]))
        idx += 2
    }
    return path
}

struct StrokeStyle {
    var fillIsNone = false
    var hasStroke = false
    var width: CGFloat = 1
    var cap: CGLineCap = .butt
    var join: CGLineJoin = .miter
}

final class SVGCollector: NSObject, XMLParserDelegate {
    var width: CGFloat = 0
    var height: CGFloat = 0
    var shapes: [StrokeShape] = []
    private var elements: [(name: String, style: StrokeStyle)] = []

    func parser(
        _ parser: XMLParser,
        didStartElement elementName: String,
        namespaceURI: String?,
        qualifiedName qName: String?,
        attributes: [String: String]
    ) {
        let parent = elements.last
        var allowed: Set<String> = ["fill", "stroke", "stroke-width", "stroke-linecap", "stroke-linejoin"]
        switch elementName {
        case "svg": allowed.formUnion(["xmlns", "width", "height", "viewBox"])
        case "g": break
        case "path": allowed.insert("d")
        case "polyline": allowed.insert("points")
        default: rejectSVG("unsupported element <\(elementName)>")
        }
        if let name = attributes.keys.sorted().first(where: { !allowed.contains($0) }) {
            rejectSVG("unsupported attribute '\(name)' on <\(elementName)>")
        }

        if elementName == "svg" {
            guard parent == nil, attributes["xmlns"] == "http://www.w3.org/2000/svg" else {
                rejectSVG("expected one root <svg> with the SVG namespace")
            }
            guard let box = svgNumbers(attributes["viewBox"] ?? ""), box.count == 4,
                  box[0] == 0, box[1] == 0, box[2] > 0, box[3] > 0,
                  finiteNumber(attributes["width"] ?? "") == box[2],
                  finiteNumber(attributes["height"] ?? "") == box[3] else {
                rejectSVG("<svg> requires positive numeric width and height matching a zero-origin viewBox")
            }
            width = box[2]
            height = box[3]
        } else if parent?.name != "svg" && parent?.name != "g" {
            rejectSVG("<\(elementName)> must be inside <svg> or <g>")
        }

        var style = parent?.style ?? StrokeStyle()
        if let fill = attributes["fill"] {
            guard fill == "none" else { rejectSVG("unsupported fill '\(fill)' on <\(elementName)>. Use fill='none'.") }
            style.fillIsNone = true
        }
        if let stroke = attributes["stroke"] {
            guard stroke == "currentColor" || stroke == "black" else {
                rejectSVG("unsupported stroke '\(stroke)' on <\(elementName)>. Use currentColor or black.")
            }
            style.hasStroke = true
        }
        if let rawWidth = attributes["stroke-width"] {
            guard let number = finiteNumber(rawWidth), number > 0 else {
                rejectSVG("stroke-width must be a positive number on <\(elementName)>")
            }
            style.width = number
        }
        if let cap = attributes["stroke-linecap"] { style.cap = parseLineCap(cap) }
        if let join = attributes["stroke-linejoin"] { style.join = parseLineJoin(join) }
        elements.append((elementName, style))

        guard elementName == "path" || elementName == "polyline" else { return }
        guard style.fillIsNone, style.hasStroke else {
            rejectSVG("<\(elementName)> requires fill='none' and a currentColor or black stroke, directly or inherited")
        }
        let path: CGPath
        if elementName == "path" {
            guard let data = attributes["d"] else { rejectSVG("<path> requires a d attribute") }
            path = parseSVGPath(data)
        } else {
            guard let points = attributes["points"] else { rejectSVG("<polyline> requires a points attribute") }
            path = parsePolyline(points)
        }
        shapes.append(StrokeShape(path: path, lineWidth: style.width, lineCap: style.cap, lineJoin: style.join))
    }

    func parser(
        _ parser: XMLParser,
        didEndElement elementName: String,
        namespaceURI: String?,
        qualifiedName qName: String?
    ) {
        elements.removeLast()
    }

    func parser(_ parser: XMLParser, foundCharacters string: String) {
        guard string.allSatisfy(\.isWhitespace) else { rejectSVG("unsupported text content") }
    }

    func parser(_ parser: XMLParser, foundCDATA CDATABlock: Data) {
        rejectSVG("unsupported CDATA content")
    }

    func parser(_ parser: XMLParser, foundProcessingInstructionWithTarget target: String, data: String?) {
        rejectSVG("unsupported processing instruction '\(target)'")
    }
}

guard let svgData = try? Data(contentsOf: URL(fileURLWithPath: svgPath)) else {
    fputs("Cannot read SVG at \(svgPath)\n", stderr)
    exit(1)
}

let collector = SVGCollector()
let parser = XMLParser(data: svgData)
parser.delegate = collector
guard parser.parse() else {
    rejectSVG("invalid XML at line \(parser.lineNumber): \(parser.parserError?.localizedDescription ?? svgPath)")
}
guard !collector.shapes.isEmpty else { rejectSVG("no supported shapes in \(svgPath)") }

var mediaBox = CGRect(x: 0, y: 0, width: collector.width, height: collector.height)
let outURL = URL(fileURLWithPath: pdfPath) as CFURL
guard let ctx = CGContext(outURL, mediaBox: &mediaBox, nil) else {
    fputs("Cannot create PDF context at \(pdfPath)\n", stderr)
    exit(1)
}

ctx.beginPDFPage(nil)
// Flip from PDF bottom-left origin to SVG top-left origin.
ctx.translateBy(x: 0, y: collector.height)
ctx.scaleBy(x: 1, y: -1)
ctx.setStrokeColor(CGColor(gray: 0.0, alpha: 1.0))

for shape in collector.shapes {
    ctx.setLineWidth(shape.lineWidth)
    ctx.setLineCap(shape.lineCap)
    ctx.setLineJoin(shape.lineJoin)
    if shape.lineJoin == .miter { ctx.setMiterLimit(4) }
    ctx.addPath(shape.path)
    ctx.strokePath()
}

ctx.endPDFPage()
ctx.closePDF()
