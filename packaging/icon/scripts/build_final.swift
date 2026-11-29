import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

// Builds the ten macOS iconset slots from the full and small PNG masters.
// Usage: build_final <full-1024.png> <small-1024.png> <iconset_dir>
guard CommandLine.arguments.count == 4 else {
    fputs("Usage: build_final <full-1024.png> <small-1024.png> <iconset_dir>\n", stderr)
    exit(2)
}

let fullPath = CommandLine.arguments[1]
let smallPath = CommandLine.arguments[2]
let iconsetDir = CommandLine.arguments[3]

let cs = CGColorSpace(name: CGColorSpace.sRGB)!
let bi = CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue).rawValue

func loadCG(_ path: String) -> CGImage {
    guard let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: path) as CFURL, nil),
          let img = CGImageSourceCreateImageAtIndex(src, 0, nil) else {
        fputs("Cannot load \(path)\n", stderr)
        exit(1)
    }
    return img
}

func makeCtx(_ w: Int, _ h: Int) -> CGContext {
    let ctx = CGContext(
        data: nil, width: w, height: h,
        bitsPerComponent: 8, bytesPerRow: 0,
        space: cs, bitmapInfo: bi
    )!
    ctx.interpolationQuality = .high
    return ctx
}

func downscale(_ img: CGImage, to size: Int) -> CGImage {
    let ctx = makeCtx(size, size)
    ctx.clear(CGRect(x: 0, y: 0, width: size, height: size))
    ctx.draw(img, in: CGRect(x: 0, y: 0, width: size, height: size))
    return ctx.makeImage()!
}

func savePNG(_ img: CGImage, to path: String) {
    let url = URL(fileURLWithPath: path)
    guard let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil) else {
        fputs("Cannot create destination \(path)\n", stderr)
        exit(1)
    }
    CGImageDestinationAddImage(dest, img, nil)
    guard CGImageDestinationFinalize(dest) else {
        fputs("Failed writing \(path)\n", stderr)
        exit(1)
    }
}

func buildMips(_ src: CGImage) -> [Int: CGImage] {
    let i1024 = (src.width == 1024 && src.height == 1024) ? src : downscale(src, to: 1024)
    let i512  = downscale(i1024, to: 512)
    let i256  = downscale(i512,  to: 256)
    let i128  = downscale(i256,  to: 128)
    let i64   = downscale(i128,  to: 64)
    let i32   = downscale(i64,   to: 32)
    let i16   = downscale(i32,   to: 16)
    return [1024: i1024, 512: i512, 256: i256, 128: i128, 64: i64, 32: i32, 16: i16]
}

let full = buildMips(loadCG(fullPath))
let small = buildMips(loadCG(smallPath))

// 16 & 32 px slots from hand-tuned small master; 64..1024 px from full master.
let fm = FileManager.default
try fm.createDirectory(atPath: iconsetDir, withIntermediateDirectories: false)

let iconsetSlots: [(String, CGImage)] = [
    ("icon_16x16.png",      small[16]!),
    ("icon_16x16@2x.png",   small[32]!),
    ("icon_32x32.png",      small[32]!),
    ("icon_32x32@2x.png",   full[64]!),
    ("icon_128x128.png",    full[128]!),
    ("icon_128x128@2x.png", full[256]!),
    ("icon_256x256.png",    full[256]!),
    ("icon_256x256@2x.png", full[512]!),
    ("icon_512x512.png",    full[512]!),
    ("icon_512x512@2x.png", full[1024]!),
]

for (name, img) in iconsetSlots {
    savePNG(img, to: (iconsetDir as NSString).appendingPathComponent(name))
}
