#!/usr/bin/env swift
// Draws the DMG window's background: a 640 × 400 pt canvas of soft paper
// (the app icon's light ground, faded further), "Senate" in ink navy at the
// top, a quiet arrow from Senate.app (centred at 170, 210) to Applications
// (470, 210), and "Drag Senate to Applications" at the foot. Positions are
// Finder's: points from the window content's top-left corner, as
// release.sh lays out the icons.
//
// It writes one TIFF holding two pages, 640 × 400 at 72 dpi and
// 1280 × 800 at 144 dpi, the form Finder reads for a Retina background.
// Plain Core Graphics and Core Text on the system font: nothing in git but
// this script, the same output on any Mac.
//
// Usage: scripts/make-dmg-background.swift <out.tiff>
import AppKit
import Foundation
import ImageIO
import UniformTypeIdentifiers

guard CommandLine.arguments.count == 2 else {
    FileHandle.standardError.write("usage: make-dmg-background.swift <out.tiff>\n".data(using: .utf8)!)
    exit(2)
}
let out = URL(fileURLWithPath: CommandLine.arguments[1])

let W: CGFloat = 640, H: CGFloat = 400
let space = CGColorSpace(name: CGColorSpace.sRGB)!
func rgb(_ hex: UInt32, _ a: CGFloat = 1) -> CGColor {
    CGColor(red: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255, alpha: a)
}
let ink: UInt32 = 0x1C2A55

/// Finder's y (down from the top) to Core Graphics' (up from the bottom).
func y(_ down: CGFloat) -> CGFloat { H - down }

/// `text` centred on x = W / 2 with its baseline at Finder y `baseline`.
func centred(_ ctx: CGContext, _ text: String, _ font: NSFont, _ color: CGColor, kern: CGFloat,
             baseline: CGFloat) {
    let attributed = NSAttributedString(string: text, attributes: [
        .font: font, .foregroundColor: NSColor(cgColor: color)!, .kern: kern,
    ])
    let line = CTLineCreateWithAttributedString(attributed)
    let width = CTLineGetTypographicBounds(line, nil, nil, nil) - Double(kern)
    ctx.textPosition = CGPoint(x: (W - CGFloat(width)) / 2, y: y(baseline))
    CTLineDraw(line, ctx)
}

func render(scale: CGFloat) -> CGImage {
    let ctx = CGContext(data: nil, width: Int(W * scale), height: Int(H * scale), bitsPerComponent: 8,
                        bytesPerRow: 0, space: space, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
    ctx.scaleBy(x: scale, y: scale)
    ctx.setShouldSmoothFonts(false)

    // Ground: paper, a touch lighter at the top.
    let ground = CGGradient(colorsSpace: space, colors: [rgb(0xFCFBF8), rgb(0xEFEDE8)] as CFArray,
                            locations: [0, 1])!
    ctx.drawLinearGradient(ground, start: CGPoint(x: 0, y: H), end: CGPoint(x: 0, y: 0), options: [])

    // The wordmark.
    centred(ctx, "Senate", .systemFont(ofSize: 26, weight: .semibold), rgb(ink, 0.92), kern: 0.2,
            baseline: 74)

    // The arrow, between the icons' edges (128 pt icons at x 170 and 470).
    let arrowY = y(210), from: CGFloat = 278, to: CGFloat = 362, head: CGFloat = 9
    let arrow = CGMutablePath()
    arrow.move(to: CGPoint(x: from, y: arrowY))
    arrow.addLine(to: CGPoint(x: to, y: arrowY))
    arrow.move(to: CGPoint(x: to - head, y: arrowY + head))
    arrow.addLine(to: CGPoint(x: to, y: arrowY))
    arrow.addLine(to: CGPoint(x: to - head, y: arrowY - head))
    ctx.addPath(arrow)
    ctx.setStrokeColor(rgb(ink, 0.34))
    ctx.setLineWidth(2.5)
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)
    ctx.strokePath()

    // The caption, below the icons' labels.
    centred(ctx, "Drag Senate to Applications", .systemFont(ofSize: 13, weight: .regular),
            rgb(ink, 0.55), kern: 0.1, baseline: 350)
    return ctx.makeImage()!
}

try? FileManager.default.removeItem(at: out)
guard let dest = CGImageDestinationCreateWithURL(out as CFURL, UTType.tiff.identifier as CFString, 2, nil) else {
    FileHandle.standardError.write("make-dmg-background: cannot write \(out.path)\n".data(using: .utf8)!)
    exit(1)
}
for scale in [1, 2] as [CGFloat] {
    let dpi = 72 * scale
    CGImageDestinationAddImage(dest, render(scale: scale), [
        kCGImagePropertyDPIWidth: dpi, kCGImagePropertyDPIHeight: dpi,
        kCGImagePropertyTIFFDictionary: [kCGImagePropertyTIFFCompression: 5], // LZW
    ] as CFDictionary)
}
guard CGImageDestinationFinalize(dest) else {
    FileHandle.standardError.write("make-dmg-background: cannot write \(out.path)\n".data(using: .utf8)!)
    exit(1)
}
print("make-dmg-background: wrote \(out.path)")
