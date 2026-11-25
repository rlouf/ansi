import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

// Renders a Modern BeOS R5 brutalist AppIcon.icns directly using pure headless
// CoreGraphics + ImageIO (no iconutil / WindowServer dependency).
guard CommandLine.arguments.count == 2 else {
    fputs("usage: make_icon.swift <output.icns>\n", stderr)
    exit(2)
}

let outputURL = URL(fileURLWithPath: CommandLine.arguments[1])
try FileManager.default.createDirectory(
    at: outputURL.deletingLastPathComponent(),
    withIntermediateDirectories: true
)

func renderPNG(px: Int) -> Data? {
    let size = CGFloat(px)
    let colorSpace = CGColorSpaceCreateDeviceRGB()
    guard let ctx = CGContext(
        data: nil,
        width: px,
        height: px,
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: colorSpace,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else { return nil }

    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    ctx.clear(CGRect(x: 0, y: 0, width: size, height: size))

    let s = size / 1024.0
    let ink = CGColor(colorSpace: colorSpace, components: [0.086, 0.086, 0.078, 1.0])!       // #161614
    let paper = CGColor(colorSpace: colorSpace, components: [0.980, 0.976, 0.965, 1.0])!     // #FAF9F6
    let yellow = CGColor(colorSpace: colorSpace, components: [0.957, 0.769, 0.078, 1.0])!    // #F4C414
    let subtle = CGColor(colorSpace: colorSpace, components: [0.945, 0.937, 0.914, 1.0])!    // #F1EFE9
    let ruleSoft = CGColor(colorSpace: colorSpace, components: [0.850, 0.835, 0.790, 1.0])!
    let shadow = CGColor(colorSpace: colorSpace, components: [0.086, 0.086, 0.078, 0.24])!
    let green = CGColor(colorSpace: colorSpace, components: [0.098, 0.478, 0.243, 1.0])!
    let strokeW = max(1.0, 26.0 * s)

    // macOS safe padding (~10% inset)
    let winX = 112.0 * s
    let winY = 120.0 * s
    let winW = 800.0 * s
    let winH = 650.0 * s

    // Protruding BeOS yellow folder tab on top-left
    let tabX = winX
    let tabY = winY + winH - strokeW * 0.5
    let tabW = 390.0 * s
    let tabH = 148.0 * s

    // Brutalist offset drop shadow
    ctx.setFillColor(shadow)
    ctx.fill(CGRect(x: winX + 34 * s, y: winY - 34 * s, width: winW, height: winH))

    // Main paper window rectangle
    let winRect = CGRect(x: winX, y: winY, width: winW, height: winH)
    ctx.setFillColor(paper)
    ctx.fill(winRect)

    // Lower status strip inside window
    ctx.setFillColor(subtle)
    ctx.fill(CGRect(x: winX, y: winY, width: winW, height: 112 * s))
    ctx.setFillColor(ruleSoft)
    ctx.fill(CGRect(x: winX, y: winY + 112 * s, width: winW, height: max(1.0, 12 * s)))

    // Outer window border
    ctx.setStrokeColor(ink)
    ctx.setLineWidth(strokeW)
    ctx.stroke(winRect)

    // Yellow folder tab fill + top/left/right border
    let tabRect = CGRect(x: tabX, y: tabY, width: tabW, height: tabH)
    ctx.setFillColor(yellow)
    ctx.fill(tabRect)

    ctx.beginPath()
    ctx.move(to: CGPoint(x: tabX, y: tabY))
    ctx.addLine(to: CGPoint(x: tabX, y: tabY + tabH))
    ctx.addLine(to: CGPoint(x: tabX + tabW, y: tabY + tabH))
    ctx.addLine(to: CGPoint(x: tabX + tabW, y: tabY))
    ctx.setStrokeColor(ink)
    ctx.setLineWidth(strokeW)
    ctx.setLineJoin(.miter)
    ctx.strokePath()

    // Tiny close square inside the BeOS tab
    let sqSize = 54.0 * s
    let sqRect = CGRect(x: tabX + 48 * s, y: tabY + (tabH - sqSize) * 0.52, width: sqSize, height: sqSize)
    ctx.setLineWidth(max(1.0, 18.0 * s))
    ctx.stroke(sqRect)

    // Geometric brutalist prompt glyph `>_`
    let bodyTop = winY + winH - 72 * s
    let bodyBottom = winY + 150 * s
    let midY = (bodyTop + bodyBottom) * 0.5

    ctx.setStrokeColor(ink)
    ctx.setLineWidth(max(2.0, 56.0 * s))
    ctx.setLineCap(.square)
    ctx.setLineJoin(.miter)

    ctx.beginPath()
    ctx.move(to: CGPoint(x: winX + 145 * s, y: midY + 125 * s))
    ctx.addLine(to: CGPoint(x: winX + 315 * s, y: midY))
    ctx.addLine(to: CGPoint(x: winX + 145 * s, y: midY - 125 * s))
    ctx.strokePath()

    let curRect = CGRect(x: winX + 385 * s, y: midY - 132 * s, width: 255 * s, height: 76 * s)
    ctx.setFillColor(yellow)
    ctx.fill(curRect)
    ctx.setStrokeColor(ink)
    ctx.setLineWidth(max(1.0, 22.0 * s))
    ctx.stroke(curRect)

    // Three tiny status dots in the bottom strip
    let dotD = 34.0 * s
    let dotY = winY + (112 * s - dotD) * 0.5
    for (idx, c) in [green, yellow, ink].enumerated() {
        ctx.setFillColor(c)
        ctx.fillEllipse(in: CGRect(x: winX + (64 + CGFloat(idx) * 58) * s, y: dotY, width: dotD, height: dotD))
    }

    guard let image = ctx.makeImage() else { return nil }
    let mutable = NSMutableData()
    guard let dest = CGImageDestinationCreateWithData(mutable, UTType.png.identifier as CFString, 1, nil) else {
        return nil
    }
    CGImageDestinationAddImage(dest, image, nil)
    guard CGImageDestinationFinalize(dest) else { return nil }
    return mutable as Data
}

func appendBE32(_ value: UInt32, to data: inout Data) {
    var be = value.bigEndian
    withUnsafeBytes(of: &be) { data.append(contentsOf: $0) }
}

// Standard macOS PNG-backed ICNS chunk types (1x and Retina @2x)
let icnsEntries: [(String, Int)] = [
    ("icp4", 16),
    ("icp5", 32),
    ("ic11", 32),   // 16x16@2x
    ("icp6", 64),
    ("ic12", 64),   // 32x32@2x
    ("ic07", 128),
    ("ic08", 256),
    ("ic13", 256),  // 128x128@2x
    ("ic09", 512),
    ("ic14", 512),  // 256x256@2x
    ("ic10", 1024), // 512x512@2x
]

var cache: [Int: Data] = [:]
var body = Data()

for (fourCC, px) in icnsEntries {
    let png: Data
    if let existing = cache[px] {
        png = existing
    } else {
        guard let rendered = renderPNG(px: px) else {
            fputs("failed to render \(px)px icon\n", stderr)
            exit(1)
        }
        cache[px] = rendered
        png = rendered
    }
    body.append(contentsOf: fourCC.utf8)
    appendBE32(UInt32(8 + png.count), to: &body)
    body.append(png)
}

var icns = Data()
icns.append(contentsOf: "icns".utf8)
appendBE32(UInt32(8 + body.count), to: &icns)
icns.append(body)
try icns.write(to: outputURL)
