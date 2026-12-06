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

/// Interactive visual option strip rendered beneath pictogram-supported Settings rows.
struct SettingPictogramPicker: View {
    let options: [SettingPictogramOption]
    let selectedValue: String
    let onSelect: (String) -> Void
    @Environment(\.settingsTheme) private var theme

    var body: some View {
        HStack(spacing: 10) {
            ForEach(options) { option in
                let isSelected = option.value == selectedValue
                Button {
                    if option.value != selectedValue {
                        onSelect(option.value)
                    }
                } label: {
                    VStack(spacing: 5) {
                        PictogramGraphic(kind: option.kind, selected: isSelected)
                            .frame(width: 64, height: 42)
                        Text(option.label)
                            .font(.caption2.weight(isSelected ? .semibold : .regular))
                            .foregroundStyle(isSelected ? theme.accentOnSoft : theme.secondaryText)
                    }
                    .padding(6)
                    .background(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .fill(isSelected ? theme.accentSoft : theme.controlFill)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .stroke(isSelected ? theme.accent : theme.cardBorder,
                                    lineWidth: isSelected ? 1.5 : 1)
                    )
                }
                .buttonStyle(.plain)
                .accessibilityLabel(option.label)
                .accessibilityAddTraits(isSelected ? .isSelected : [])
            }
        }
    }
}

/// Lightweight vector schematic matching the chosen layout/ergonomic option.
private struct PictogramGraphic: View {
    let kind: SettingPictogramKind
    let selected: Bool
    @Environment(\.settingsTheme) private var theme

    private var accent: Color { selected ? theme.accentOnSoft : theme.secondaryText }
    private var mutedFill: Color { theme.primaryText.opacity(theme.isDark ? 0.10 : 0.08) }
    private var barFill: Color { theme.primaryText.opacity(theme.isDark ? 0.24 : 0.20) }

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: 6, style: .continuous)
                .fill(theme.windowBackground)
                .overlay(
                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                        .stroke(theme.cardBorder, lineWidth: 1)
                )
            content
                .padding(5)
        }
    }

    @ViewBuilder
    private var content: some View {
        switch kind {
        case .tabSidebar:
            HStack(spacing: 3) {
                VStack(spacing: 2) {
                    RoundedRectangle(cornerRadius: 1.5).fill(accent).frame(height: 5)
                    RoundedRectangle(cornerRadius: 1.5).fill(barFill).frame(height: 5)
                    Spacer(minLength: 0)
                }
                .frame(width: 14)
                .padding(2)
                .background(RoundedRectangle(cornerRadius: 3).fill(mutedFill))
                RoundedRectangle(cornerRadius: 3)
                    .fill(mutedFill)
            }
        case .tabStrip:
            VStack(spacing: 3) {
                HStack(spacing: 2) {
                    RoundedRectangle(cornerRadius: 2).fill(accent).frame(width: 18, height: 6)
                    RoundedRectangle(cornerRadius: 2).fill(barFill).frame(width: 16, height: 6)
                    Spacer(minLength: 0)
                }
                RoundedRectangle(cornerRadius: 3)
                    .fill(mutedFill)
            }
        case .headersAlways:
            HStack(spacing: 3) {
                paneBox(header: .solid)
                paneBox(header: .solid)
            }
        case .headersHover:
            HStack(spacing: 3) {
                paneBox(header: .hover)
                paneBox(header: .none)
            }
        case .headersHidden:
            HStack(spacing: 3) {
                paneBox(header: .none)
                paneBox(header: .none)
            }
        case .toolbarAlways:
            VStack(spacing: 3) {
                HStack(spacing: 2) {
                    Circle().fill(accent.opacity(0.85)).frame(width: 4, height: 4)
                    RoundedRectangle(cornerRadius: 1.5).fill(accent.opacity(0.75)).frame(height: 5)
                }
                RoundedRectangle(cornerRadius: 3).fill(mutedFill)
            }
        case .toolbarHover:
            VStack(spacing: 2) {
                RoundedRectangle(cornerRadius: 2)
                    .fill(accent.opacity(0.45))
                    .overlay(
                        RoundedRectangle(cornerRadius: 2)
                            .strokeBorder(style: StrokeStyle(lineWidth: 0.75, dash: [2, 1.5]))
                            .foregroundStyle(accent)
                    )
                    .frame(height: 6)
                RoundedRectangle(cornerRadius: 3).fill(mutedFill)
            }
        case .toolbarHidden:
            RoundedRectangle(cornerRadius: 3)
                .fill(mutedFill)
        case .anchorTop:
            VStack(alignment: .leading, spacing: 2.5) {
                promptLine(width: 30, color: accent)
                promptLine(width: 42, color: barFill)
                promptLine(width: 24, color: barFill.opacity(0.75))
                Spacer(minLength: 0)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(2)
        case .anchorBottom:
            VStack(alignment: .leading, spacing: 2.5) {
                Spacer(minLength: 0)
                promptLine(width: 40, color: barFill.opacity(0.75))
                promptLine(width: 28, color: barFill)
                promptLine(width: 34, color: accent)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(2)
        }
    }

    private enum HeaderKind { case solid, hover, none }

    private func paneBox(header: HeaderKind) -> some View {
        ZStack(alignment: .top) {
            RoundedRectangle(cornerRadius: 2.5)
                .fill(mutedFill)
            switch header {
            case .solid:
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(accent.opacity(0.8))
                    .frame(height: 7)
                    .padding(1.5)
            case .hover:
                RoundedRectangle(cornerRadius: 1.5)
                    .fill(accent.opacity(0.45))
                    .overlay(
                        RoundedRectangle(cornerRadius: 1.5)
                            .strokeBorder(style: StrokeStyle(lineWidth: 0.75, dash: [2, 1.5]))
                            .foregroundStyle(accent)
                    )
                    .frame(height: 7)
                    .padding(1.5)
            case .none:
                EmptyView()
            }
        }
    }

    private func promptLine(width: CGFloat, color: Color) -> some View {
        RoundedRectangle(cornerRadius: 1)
            .fill(color)
            .frame(width: width, height: 3)
    }
}
