import SwiftUI

/// Modern BeOS R5 palette: warm Daylight Paper & Midnight Graphite,
/// paired with signature cadmium yellow (`#F4C414`) folder tabs and crisp 1px rules.
struct BeOSPalette {
    let windowBackground: Color
    let subtleBackground: Color
    let hoverBackground: Color
    let ink: Color
    let inkSecondary: Color
    let inkTertiary: Color
    let rule: Color
    let ruleSoft: Color
    let yellow: Color
    let yellowInk: Color
    let ok: Color
    let warn: Color
    let error: Color
    let terminalBackground: Color
    let terminalInk: Color

    static let daylight = BeOSPalette(
        windowBackground: Color(hex: 0xFAF9F6),
        subtleBackground: Color(hex: 0xF2F0EA),
        hoverBackground: Color(hex: 0xECE9E1),
        ink: Color(hex: 0x161614),
        inkSecondary: Color(hex: 0x68665E),
        inkTertiary: Color(hex: 0x9A978E),
        rule: Color(hex: 0x1A1A18),
        ruleSoft: Color(hex: 0xE2DFD6),
        yellow: Color(hex: 0xF4C414),
        yellowInk: Color(hex: 0x161614),
        ok: Color(hex: 0x197A3E),
        warn: Color(hex: 0xB45309),
        error: Color(hex: 0xC81E1E),
        terminalBackground: Color(hex: 0x151615),
        terminalInk: Color(hex: 0xECEEE9)
    )

    static let graphite = BeOSPalette(
        windowBackground: Color(hex: 0x1A1A18),
        subtleBackground: Color(hex: 0x21211F),
        hoverBackground: Color(hex: 0x282825),
        ink: Color(hex: 0xF2F0E8),
        inkSecondary: Color(hex: 0x9B988E),
        inkTertiary: Color(hex: 0x64625B),
        rule: Color(hex: 0x3D3C38),
        ruleSoft: Color(hex: 0x2B2A27),
        yellow: Color(hex: 0xF4C414),
        yellowInk: Color(hex: 0x141413),
        ok: Color(hex: 0x4ADE80),
        warn: Color(hex: 0xFBBF24),
        error: Color(hex: 0xF87171),
        terminalBackground: Color(hex: 0x101110),
        terminalInk: Color(hex: 0xECEEE9)
    )
}

extension Color {
    init(hex: UInt32, alpha: Double = 1.0) {
        let r = Double((hex >> 16) & 0xFF) / 255.0
        let g = Double((hex >> 8) & 0xFF) / 255.0
        let b = Double(hex & 0xFF) / 255.0
        self.init(.sRGB, red: r, green: g, blue: b, opacity: alpha)
    }
}

struct BeOSPrimaryButtonStyle: ButtonStyle {
    let palette: BeOSPalette

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 12, weight: .bold))
            .foregroundStyle(palette.yellowInk)
            .padding(.horizontal, 14)
            .padding(.vertical, 6)
            .background(configuration.isPressed ? palette.yellow.opacity(0.85) : palette.yellow)
            .overlay(Rectangle().stroke(palette.rule, lineWidth: 1))
    }
}

struct BeOSQuietButtonStyle: ButtonStyle {
    let palette: BeOSPalette

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(palette.ink)
            .padding(.horizontal, 11)
            .padding(.vertical, 6)
            .background(configuration.isPressed ? palette.hoverBackground : Color.clear)
            .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))
    }
}
