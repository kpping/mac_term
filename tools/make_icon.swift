// Generates AppIcon.icns: swift tools/make_icon.swift
import AppKit

func render(_ px: Int) -> Data {
    let s = CGFloat(px)
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
        samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    let ctx = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.current = ctx
    let g = ctx.cgContext
    let k = s / 1024
    func col(_ hex: UInt32, _ a: CGFloat = 1) -> CGColor {
        CGColor(red: CGFloat(hex >> 16 & 255) / 255, green: CGFloat(hex >> 8 & 255) / 255, blue: CGFloat(hex & 255) / 255, alpha: a)
    }
    // macOS icon grid: 824pt rounded square centered in 1024.
    let body = CGRect(x: 100 * k, y: 100 * k, width: 824 * k, height: 824 * k)
    let path = CGPath(roundedRect: body, cornerWidth: 185 * k, cornerHeight: 185 * k, transform: nil)
    g.saveGState()
    g.setShadow(offset: CGSize(width: 0, height: -12 * k), blur: 24 * k, color: col(0x000000, 0.45))
    g.addPath(path); g.setFillColor(col(0x15191f)); g.fillPath()
    g.restoreGState()
    g.saveGState()
    g.addPath(path); g.clip()
    let grad = CGGradient(colorsSpace: CGColorSpaceCreateDeviceRGB(),
        colors: [col(0x2a313b), col(0x15191f)] as CFArray, locations: [0, 1])!
    g.drawLinearGradient(grad, start: CGPoint(x: 0, y: 924 * k), end: CGPoint(x: 0, y: 100 * k), options: [])
    // Title-bar dots
    for (i, c) in [0xff5f57, 0xfebc2e, 0x28c840].enumerated() {
        g.setFillColor(col(UInt32(c)))
        let d = 44 * k
        g.fillEllipse(in: CGRect(x: (188 + CGFloat(i) * 78) * k, y: 800 * k, width: d, height: d))
    }
    // Centered tilde: two cubics, point-symmetric about its own center, set slightly below the icon's middle.
    let tilde: CGFloat = 0.40 // size relative to the first version
    let tildeY: CGFloat = 440 // vertical center (512 = middle of the icon, lower values sit lower)
    func tp(_ dx: CGFloat, _ dy: CGFloat) -> CGPoint { CGPoint(x: (512 + dx * tilde) * k, y: (tildeY + dy * tilde) * k) }
    g.setStrokeColor(col(0x58e790)); g.setLineWidth(36 * k); g.setLineCap(.round); g.setLineJoin(.round)
    g.move(to: tp(-220, -34))
    g.addCurve(to: tp(0, 0), control1: tp(-176, 86), control2: tp(-62, 86))
    g.addCurve(to: tp(220, 34), control1: tp(62, -86), control2: tp(176, -86))
    g.strokePath()
    g.restoreGState()
    return rep.representation(using: .png, properties: [:])!
}

let set = "AppIcon.iconset"
try? FileManager.default.removeItem(atPath: set)
try! FileManager.default.createDirectory(atPath: set, withIntermediateDirectories: true)
for base in [16, 32, 128, 256, 512] {
    try! render(base).write(to: URL(fileURLWithPath: "\(set)/icon_\(base)x\(base).png"))
    try! render(base * 2).write(to: URL(fileURLWithPath: "\(set)/icon_\(base)x\(base)@2x.png"))
}
