import CoreGraphics
import Foundation

// Renders a monochrome single-colour SVG outline master into a pure-vector,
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

func parseLineCap(_ raw: String?) -> CGLineCap {
    switch raw {
    case "round": return .round
    case "square": return .square
    default: return .butt
    }
}

func parseLineJoin(_ raw: String?) -> CGLineJoin {
    switch raw {
    case "round": return .round
    case "bevel": return .bevel
    default: return .miter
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

func parseSVGPath(_ d: String) -> CGPath {
    let tokens = try! NSRegularExpression(pattern: "[A-Za-z]|[-+]?(?:\\d+\\.?\\d*|\\.\\d+)(?:[eE][-+]?\\d+)?")
        .matches(in: d, range: NSRange(d.startIndex..., in: d))
        .map { String(d[Range($0.range, in: d)!]) }

    let path = CGMutablePath()
    var i = 0
    var cmd: Character = " "
    var cur = CGPoint.zero
    var start = CGPoint.zero

    func nextDouble() -> Double {
        guard i < tokens.count, let v = Double(tokens[i]) else {
            fputs("Unexpected end or number in SVG path near token \(i)\n", stderr)
            exit(1)
        }
        i += 1
        return v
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
            let la = nextDouble() != 0
            let sw = nextDouble() != 0
            let p = CGPoint(x: nextDouble(), y: nextDouble())
            appendSVGArc(to: path, from: cur, rx: rx, ry: ry, xAxisRotationDeg: rot, largeArc: la, sweep: sw, to: p)
            cur = p
        default:
            fputs("Unsupported SVG path command '\(cmd)'\n", stderr)
            exit(1)
        }
    }
    return path
}

func parsePolyline(_ pointsAttr: String) -> CGPath {
    let nums = try! NSRegularExpression(pattern: "[-+]?(?:\\d+\\.?\\d*|\\.\\d+)")
        .matches(in: pointsAttr, range: NSRange(pointsAttr.startIndex..., in: pointsAttr))
        .compactMap { Double(pointsAttr[Range($0.range, in: pointsAttr)!]) }
    guard nums.count >= 4, nums.count % 2 == 0 else {
        fputs("Invalid SVG polyline points: \(pointsAttr)\n", stderr)
        exit(1)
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

final class SVGCollector: NSObject, XMLParserDelegate {
    var width: CGFloat = 18
    var height: CGFloat = 18
    var shapes: [StrokeShape] = []
    private var styleStack: [(width: CGFloat, cap: CGLineCap, join: CGLineJoin)] = [(1.0, .butt, .miter)]

    func parser(
        _ parser: XMLParser,
        didStartElement elementName: String,
        namespaceURI: String?,
        qualifiedName qName: String?,
        attributes: [String: String]
    ) {
        let cur = styleStack.last!
        let lw = attributes["stroke-width"].flatMap { Double($0) }.map { CGFloat($0) } ?? cur.width
        let cap = attributes["stroke-linecap"].map { parseLineCap($0) } ?? cur.cap
        let join = attributes["stroke-linejoin"].map { parseLineJoin($0) } ?? cur.join
        styleStack.append((lw, cap, join))

        if elementName == "svg", let vb = attributes["viewBox"] {
            let parts = vb.split { $0 == " " || $0 == "," }.compactMap { Double($0) }
            if parts.count == 4 {
                width = CGFloat(parts[2])
                height = CGFloat(parts[3])
            }
        } else if elementName == "path", let d = attributes["d"] {
            shapes.append(StrokeShape(path: parseSVGPath(d), lineWidth: lw, lineCap: cap, lineJoin: join))
        } else if elementName == "polyline", let pts = attributes["points"] {
            shapes.append(StrokeShape(path: parsePolyline(pts), lineWidth: lw, lineCap: cap, lineJoin: join))
        }
    }

    func parser(
        _ parser: XMLParser,
        didEndElement elementName: String,
        namespaceURI: String?,
        qualifiedName qName: String?
    ) {
        if styleStack.count > 1 { styleStack.removeLast() }
    }
}

guard let svgData = try? Data(contentsOf: URL(fileURLWithPath: svgPath)) else {
    fputs("Cannot read SVG at \(svgPath)\n", stderr)
    exit(1)
}

let collector = SVGCollector()
let parser = XMLParser(data: svgData)
parser.delegate = collector
guard parser.parse(), !collector.shapes.isEmpty else {
    fputs("Failed to parse shapes from \(svgPath)\n", stderr)
    exit(1)
}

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
    ctx.addPath(shape.path)
    ctx.strokePath()
}

ctx.endPDFPage()
ctx.closePDF()
