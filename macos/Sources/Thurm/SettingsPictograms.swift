import Foundation
import SwiftUI

/// Pure metadata for visual option pictograms in Settings.
enum SettingPictogramKind: String, Equatable, Sendable {
    case tabSidebar
    case tabStrip
    case headersAlways
    case headersHover
    case headersHidden
    case toolbarAlways
    case toolbarHover
    case toolbarHidden
    case anchorTop
    case anchorBottom
}

struct SettingPictogramOption: Equatable, Identifiable, Sendable {
    let value: String
    let label: String
    let kind: SettingPictogramKind

    var id: String { value }
}

enum SettingsPictogramCatalog {
    static let supportedKeys: Set<String> = [
        "window.tab_style",
        "window.pane_headers",
        "window.toolbar_visibility",
        "terminal.terminal_anchor",
    ]

    static func options(for key: String) -> [SettingPictogramOption]? {
        switch key {
        case "window.tab_style":
            return [
                SettingPictogramOption(value: "sidebar", label: "Sidebar", kind: .tabSidebar),
                SettingPictogramOption(value: "native", label: "Top Strip", kind: .tabStrip),
            ]
        case "window.pane_headers":
            return [
                SettingPictogramOption(value: "always", label: "Always", kind: .headersAlways),
                SettingPictogramOption(value: "hover", label: "On Hover", kind: .headersHover),
                SettingPictogramOption(value: "hidden", label: "Hidden", kind: .headersHidden),
            ]
        case "window.toolbar_visibility":
            return [
                SettingPictogramOption(value: "always", label: "Always", kind: .toolbarAlways),
                SettingPictogramOption(value: "hover", label: "On Hover", kind: .toolbarHover),
                SettingPictogramOption(value: "hidden", label: "Hidden", kind: .toolbarHidden),
            ]
        case "terminal.terminal_anchor":
            return [
                SettingPictogramOption(value: "top", label: "Top", kind: .anchorTop),
                SettingPictogramOption(value: "bottom", label: "Bottom", kind: .anchorBottom),
            ]
        default:
            return nil
        }
    }
}

/// Interactive visual window-thumbnail picker rendered beneath pictogram-supported Settings rows.
struct SettingPictogramPicker: View {
    let options: [SettingPictogramOption]
    let selectedValue: String
    let onSelect: (String) -> Void
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        HStack(spacing: 12) {
            ForEach(options) { option in
                let isSelected = option.value == selectedValue
                Button {
                    if option.value != selectedValue {
                        onSelect(option.value)
                    }
                } label: {
                    VStack(spacing: 6) {
                        PictogramGraphic(kind: option.kind, selected: isSelected)
                            .frame(width: 86, height: 56)
                            .overlay(
                                RoundedRectangle(cornerRadius: 8, style: .continuous)
                                    .strokeBorder(
                                        isSelected ? theme.accent : theme.cardBorder,
                                        lineWidth: isSelected ? 2 : 0.75
                                    )
                            )
                        Text(option.label)
                            .font(.system(size: 11.5, weight: isSelected ? .semibold : .regular))
                            .foregroundStyle(isSelected ? theme.primaryText : theme.secondaryText)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(option.label)
                .accessibilityAddTraits(isSelected ? .isSelected : [])
            }
        }
        .padding(.top, 2)
    }
}

/// Native macOS-style mini window schematic matching the chosen layout/ergonomic option.
private struct PictogramGraphic: View {
    let kind: SettingPictogramKind
    let selected: Bool
    @Environment(\.settingsTheme) private var theme

    private var accent: Color { selected ? theme.accent : theme.secondaryText }
    private var mutedFill: Color { theme.primaryText.opacity(theme.isDark ? 0.10 : 0.08) }
    private var barFill: Color { theme.primaryText.opacity(theme.isDark ? 0.24 : 0.18) }

    var body: some View {
        ZStack(alignment: .topLeading) {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(theme.windowBackground)

            VStack(spacing: 4) {
                HStack(spacing: 3) {
                    Circle().fill(Color(red: 0.93, green: 0.42, blue: 0.37)).frame(width: 4, height: 4)
                    Circle().fill(Color(red: 0.96, green: 0.75, blue: 0.31)).frame(width: 4, height: 4)
                    Circle().fill(Color(red: 0.38, green: 0.78, blue: 0.39)).frame(width: 4, height: 4)
                    Spacer(minLength: 0)
                }
                .padding(.top, 5)
                .padding(.horizontal, 6)

                content
                    .padding(.horizontal, 6)
                    .padding(.bottom, 6)
            }
        }
        .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
    }

    @ViewBuilder
    private var content: some View {
        switch kind {
        case .tabSidebar:
            HStack(spacing: 4) {
                VStack(spacing: 2.5) {
                    RoundedRectangle(cornerRadius: 1.5).fill(accent).frame(height: 5.5)
                    RoundedRectangle(cornerRadius: 1.5).fill(barFill).frame(height: 5.5)
                    Spacer(minLength: 0)
                }
                .frame(width: 18)
                .padding(3)
                .background(RoundedRectangle(cornerRadius: 3.5, style: .continuous).fill(theme.sidebarBackground))
                RoundedRectangle(cornerRadius: 3.5, style: .continuous)
                    .fill(mutedFill)
            }
        case .tabStrip:
            VStack(spacing: 3.5) {
                HStack(spacing: 3) {
                    RoundedRectangle(cornerRadius: 2).fill(accent).frame(width: 22, height: 6)
                    RoundedRectangle(cornerRadius: 2).fill(barFill).frame(width: 20, height: 6)
                    Spacer(minLength: 0)
                }
                RoundedRectangle(cornerRadius: 3.5, style: .continuous)
                    .fill(mutedFill)
            }
        case .headersAlways:
            HStack(spacing: 4) {
                paneBox(header: .solid)
                paneBox(header: .solid)
            }
        case .headersHover:
            HStack(spacing: 4) {
                paneBox(header: .hover)
                paneBox(header: .none)
            }
        case .headersHidden:
            HStack(spacing: 4) {
                paneBox(header: .none)
                paneBox(header: .none)
            }
        case .toolbarAlways:
            VStack(spacing: 3.5) {
                HStack(spacing: 3) {
                    Circle().fill(accent.opacity(0.9)).frame(width: 4.5, height: 4.5)
                    RoundedRectangle(cornerRadius: 2).fill(accent.opacity(0.75)).frame(height: 5.5)
                }
                RoundedRectangle(cornerRadius: 3.5, style: .continuous).fill(mutedFill)
            }
        case .toolbarHover:
            VStack(spacing: 3) {
                RoundedRectangle(cornerRadius: 2.5)
                    .fill(accent.opacity(0.35))
                    .overlay(
                        RoundedRectangle(cornerRadius: 2.5)
                            .strokeBorder(style: StrokeStyle(lineWidth: 0.75, dash: [2.5, 1.5]))
                            .foregroundStyle(accent)
                    )
                    .frame(height: 6.5)
                RoundedRectangle(cornerRadius: 3.5, style: .continuous).fill(mutedFill)
            }
        case .toolbarHidden:
            RoundedRectangle(cornerRadius: 3.5, style: .continuous)
                .fill(mutedFill)
        case .anchorTop:
            VStack(alignment: .leading, spacing: 3) {
                promptLine(width: 40, color: accent)
                promptLine(width: 56, color: barFill)
                promptLine(width: 32, color: barFill.opacity(0.75))
                Spacer(minLength: 0)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(3)
            .background(RoundedRectangle(cornerRadius: 3.5, style: .continuous).fill(mutedFill))
        case .anchorBottom:
            VStack(alignment: .leading, spacing: 3) {
                Spacer(minLength: 0)
                promptLine(width: 52, color: barFill.opacity(0.75))
                promptLine(width: 38, color: barFill)
                promptLine(width: 46, color: accent)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(3)
            .background(RoundedRectangle(cornerRadius: 3.5, style: .continuous).fill(mutedFill))
        }
    }

    private enum HeaderKind { case solid, hover, none }

    private func paneBox(header: HeaderKind) -> some View {
        ZStack(alignment: .top) {
            RoundedRectangle(cornerRadius: 3.5, style: .continuous)
                .fill(mutedFill)
            switch header {
            case .solid:
                RoundedRectangle(cornerRadius: 2)
                    .fill(accent.opacity(0.85))
                    .frame(height: 7.5)
                    .padding(2)
            case .hover:
                RoundedRectangle(cornerRadius: 2)
                    .fill(accent.opacity(0.35))
                    .overlay(
                        RoundedRectangle(cornerRadius: 2)
                            .strokeBorder(style: StrokeStyle(lineWidth: 0.75, dash: [2.5, 1.5]))
                            .foregroundStyle(accent)
                    )
                    .frame(height: 7.5)
                    .padding(2)
            case .none:
                EmptyView()
            }
        }
    }

    private func promptLine(width: CGFloat, color: Color) -> some View {
        RoundedRectangle(cornerRadius: 1.5)
            .fill(color)
            .frame(width: width, height: 3.5)
    }
}
