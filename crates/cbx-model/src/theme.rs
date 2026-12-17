//! Borderless tonal-layering color tokens, custom palette derivation, and layout constants.

use serde::{Deserialize, Serialize};

/// Built-in high-contrast desktop theme identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeId {
    #[default]
    ZedOneDark,
    CatppuccinMocha,
    MinimalLight,
    CatppuccinLatte,
}

impl ThemeId {
    pub const ALL: &'static [Self] = &[
        Self::MinimalLight,
        Self::CatppuccinLatte,
        Self::ZedOneDark,
        Self::CatppuccinMocha,
    ];

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ZedOneDark => "One Dark",
            Self::CatppuccinMocha => "Mocha",
            Self::MinimalLight => "Main V2 Light",
            Self::CatppuccinLatte => "Latte",
        }
    }

    pub const fn is_dark(self) -> bool {
        matches!(self, Self::ZedOneDark | Self::CatppuccinMocha)
    }

    pub const fn tokens(self) -> ThemeTokens {
        match self {
            Self::ZedOneDark => ONE_DARK_TOKENS,
            Self::MinimalLight => MINIMAL_LIGHT_TOKENS,
            Self::CatppuccinMocha => CATPPUCCIN_MOCHA_TOKENS,
            Self::CatppuccinLatte => CATPPUCCIN_LATTE_TOKENS,
        }
    }
}

/// System/manual theme selection mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    AlwaysDark,
    AlwaysLight,
}

/// Cache key identifying an active resolved theme configuration for zero-recompute token caching.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ThemeSignature {
    pub base_theme: ThemeId,
    pub custom_surface_hex: Option<String>,
    pub custom_accent_hex: Option<String>,
    pub window_vibrancy: bool,
}

/// 24-bit sRGB color constant with zero heap allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbHex(pub u32);

impl RgbHex {
    /// Parses `#RRGGBB`, `RRGGBB`, or shorthand `#RGB` / `RGB` strings into a 24-bit `RgbHex`.
    pub fn parse_hex(raw: &str) -> Option<Self> {
        let cleaned = raw.trim().trim_start_matches('#');
        match cleaned.len() {
            6 => u32::from_str_radix(cleaned, 16).ok().map(Self),
            3 => {
                let mut expanded = String::with_capacity(6);
                for ch in cleaned.chars() {
                    if !ch.is_ascii_hexdigit() {
                        return None;
                    }
                    expanded.push(ch);
                    expanded.push(ch);
                }
                u32::from_str_radix(&expanded, 16).ok().map(Self)
            }
            _ => None,
        }
    }

    /// Formats the color as an uppercase `#RRGGBB` string.
    pub fn to_hex_string(self) -> String {
        format!("#{:06X}", self.0 & 0x00FF_FFFF)
    }

    pub const fn r_u8(self) -> u8 {
        ((self.0 >> 16) & 0xFF) as u8
    }

    pub const fn g_u8(self) -> u8 {
        ((self.0 >> 8) & 0xFF) as u8
    }

    pub const fn b_u8(self) -> u8 {
        (self.0 & 0xFF) as u8
    }

    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self(((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
    }

    /// Computes standard WCAG 2.1 sRGB relative luminance in `[0.0, 1.0]`.
    pub fn relative_luminance(self) -> f64 {
        let lin = |u: u8| {
            let v = f64::from(u) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(self.r_u8()) + 0.7152 * lin(self.g_u8()) + 0.0722 * lin(self.b_u8())
    }

    /// Computes WCAG contrast ratio against `other` in `[1.0, 21.0]`.
    pub fn contrast_ratio(self, other: Self) -> f64 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
    }

    /// Returns `true` when this color is visually dark and pairs best with light foreground text.
    pub fn is_dark(self) -> bool {
        self.relative_luminance() < 0.28
    }

    /// Blends `self` toward `other` by `t` in `[0.0, 1.0]` in sRGB space.
    pub fn mix(self, other: Self, t: f32) -> Self {
        let p = t.clamp(0.0, 1.0);
        let blend = |a: u8, b: u8| -> u8 {
            ((f32::from(a) + (f32::from(b) - f32::from(a)) * p)
                .round()
                .clamp(0.0, 255.0)) as u8
        };
        Self::from_rgb(
            blend(self.r_u8(), other.r_u8()),
            blend(self.g_u8(), other.g_u8()),
            blend(self.b_u8(), other.b_u8()),
        )
    }

    pub const fn as_rgba_f32(self, alpha: f32) -> [f32; 4] {
        [
            self.r_u8() as f32 / 255.0,
            self.g_u8() as f32 / 255.0,
            self.b_u8() as f32 / 255.0,
            alpha,
        ]
    }
}

/// Borderless four-tier tonal-layering color tokens for each desktop theme:
/// - `L0` (`bg_window`): pure seamless outer shell, left list plane, popovers, and sticker frames
/// - `L1` (`bg_surface`): right content island, segmented tracks, and sticker slots
/// - `L2` (`bg_subcard` / `bg_recessed`): white Bento subcards inside `L1`, or recessed inputs / row hover
/// - `L3` (`bg_selected`): borderless soft-blue selection highlight without vertical bars
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeTokens {
    pub bg_window: RgbHex,
    pub bg_surface: RgbHex,
    pub bg_subcard: RgbHex,
    pub bg_recessed: RgbHex,
    pub bg_control_secondary: RgbHex,
    pub bg_elevated: RgbHex,
    pub bg_hover: RgbHex,
    pub bg_selected: RgbHex,
    pub bg_selected_keycap: RgbHex,
    pub bg_keycap: RgbHex,
    pub bg_keycap_muted: RgbHex,
    pub bg_input: RgbHex,
    pub bg_code: RgbHex,
    pub divider_subtle: RgbHex,
    pub toggle_off: RgbHex,
    pub scrollbar_track: RgbHex,
    pub scrollbar_thumb: RgbHex,
    pub text_primary: RgbHex,
    pub text_secondary: RgbHex,
    pub text_tertiary: RgbHex,
    pub text_muted: RgbHex,
    pub text_placeholder: RgbHex,
    pub accent_blue: RgbHex,
    pub accent_blue_soft: RgbHex,
    pub accent_blue_ink: RgbHex,
    pub accent_green: RgbHex,
    pub accent_green_soft: RgbHex,
    pub accent_green_ink: RgbHex,
    pub accent_amber: RgbHex,
    pub accent_amber_soft: RgbHex,
    pub accent_amber_ink: RgbHex,
    pub accent_purple: RgbHex,
    pub accent_purple_soft: RgbHex,
    pub accent_purple_ink: RgbHex,
    pub accent_red: RgbHex,
    pub accent_red_soft: RgbHex,
    pub accent_red_ink: RgbHex,
    pub accent_on_primary: RgbHex,
    pub shadow_primary_alpha: u8,
    pub shadow_tight_alpha: u8,
}

impl ThemeTokens {
    /// Derives a cohesive borderless 4-level tonal palette when the user supplies a custom
    /// panel surface color and/or custom accent color (`#RRGGBB`). Returns `(tokens, is_dark)`.
    pub fn with_custom_colors(
        mut self,
        base_is_dark: bool,
        custom_surface_hex: Option<&str>,
        custom_accent_hex: Option<&str>,
    ) -> (Self, bool) {
        let surface_opt = custom_surface_hex.and_then(RgbHex::parse_hex);
        let accent_opt = custom_accent_hex.and_then(RgbHex::parse_hex);
        let is_dark = surface_opt.map_or(base_is_dark, RgbHex::is_dark);

        if let Some(surface) = surface_opt {
            if is_dark {
                self.bg_window = surface;
                self.bg_surface = surface.mix(RgbHex(0xFFFFFF), 0.055);
                self.bg_subcard = surface.mix(RgbHex(0xFFFFFF), 0.105);
                self.bg_recessed = surface.mix(RgbHex(0xFFFFFF), 0.075);
                self.bg_hover = surface.mix(RgbHex(0xFFFFFF), 0.12);
                self.bg_input = self.bg_recessed;
                self.bg_control_secondary = surface.mix(RgbHex(0xFFFFFF), 0.145);
                self.bg_elevated = self.bg_control_secondary;
                self.bg_code = self.bg_subcard;
                self.bg_keycap = surface.mix(RgbHex(0xFFFFFF), 0.13);
                self.bg_keycap_muted = surface.mix(RgbHex(0xFFFFFF), 0.13);
                self.divider_subtle = surface.mix(RgbHex(0xFFFFFF), 0.15);
                self.toggle_off = surface.mix(RgbHex(0xFFFFFF), 0.22);
                self.scrollbar_track = self.bg_recessed;
                self.scrollbar_thumb = self.toggle_off;
                self.text_primary = RgbHex(0xF1F4F9);
                self.text_secondary = RgbHex(0xCBD5E1);
                self.text_tertiary = RgbHex(0x94A3B8);
                self.text_muted = RgbHex(0x94A3B8);
                self.text_placeholder = RgbHex(0x64748B);
                self.accent_green = RgbHex(0x22C55E);
                self.accent_green_soft = surface.mix(self.accent_green, 0.20);
                self.accent_green_ink = RgbHex(0x86EFAC);
                self.accent_amber = RgbHex(0xF59E0B);
                self.accent_amber_soft = surface.mix(self.accent_amber, 0.20);
                self.accent_amber_ink = RgbHex(0xFCD34D);
                self.accent_purple = RgbHex(0xA78BFA);
                self.accent_purple_soft = surface.mix(self.accent_purple, 0.22);
                self.accent_purple_ink = RgbHex(0xDDD6FE);
                self.accent_red = RgbHex(0xEF4444);
                self.accent_red_soft = surface.mix(self.accent_red, 0.20);
                self.accent_red_ink = RgbHex(0xFCA5A5);
                self.shadow_primary_alpha = 102;
                self.shadow_tight_alpha = 41;
            } else {
                let win = surface;
                let island = win.mix(RgbHex(0x0F172A), 0.036);
                let subcard = if win.relative_luminance() > 0.96 {
                    RgbHex(0xFFFFFF)
                } else {
                    win.mix(RgbHex(0xFFFFFF), 0.72)
                };
                let recessed = win.mix(RgbHex(0x0F172A), 0.045);
                let hover = recessed;
                let secondary = win.mix(RgbHex(0x0F172A), 0.068);
                self.bg_window = win;
                self.bg_surface = island;
                self.bg_subcard = subcard;
                self.bg_recessed = recessed;
                self.bg_hover = hover;
                self.bg_input = recessed;
                self.bg_control_secondary = secondary;
                self.bg_elevated = secondary;
                self.bg_code = subcard;
                self.bg_keycap = win.mix(RgbHex(0x0F172A), 0.055);
                self.bg_keycap_muted = self.bg_keycap;
                self.divider_subtle = RgbHex(0xCBD5E1);
                self.toggle_off = RgbHex(0xCBD5E1);
                self.scrollbar_track = self.bg_keycap;
                self.scrollbar_thumb = self.toggle_off;
                self.text_primary = RgbHex(0x0F172A);
                self.text_secondary = RgbHex(0x475569);
                self.text_tertiary = RgbHex(0x475569);
                self.text_muted = RgbHex(0x64748B);
                self.text_placeholder = RgbHex(0x94A3B8);
                self.accent_green = RgbHex(0x16A34A);
                self.accent_green_soft = win.mix(self.accent_green, 0.13);
                self.accent_green_ink = RgbHex(0x15803D);
                self.accent_amber = RgbHex(0xD97706);
                self.accent_amber_soft = win.mix(self.accent_amber, 0.15);
                self.accent_amber_ink = RgbHex(0xB45309);
                self.accent_purple = RgbHex(0x7C3AED);
                self.accent_purple_soft = win.mix(self.accent_purple, 0.12);
                self.accent_purple_ink = RgbHex(0x6D28D9);
                self.accent_red = RgbHex(0xDC2626);
                self.accent_red_soft = win.mix(self.accent_red, 0.12);
                self.accent_red_ink = RgbHex(0xB91C1C);
                self.shadow_primary_alpha = 61;
                self.shadow_tight_alpha = 26;
            }
        }

        if surface_opt.is_some() || accent_opt.is_some() {
            let accent = accent_opt.unwrap_or(self.accent_blue);
            self.accent_blue = accent;
            self.accent_blue_soft = if is_dark {
                self.bg_window.mix(accent, 0.22)
            } else {
                self.bg_window.mix(accent, 0.11)
            };
            self.accent_blue_ink = if is_dark {
                accent.mix(RgbHex(0xFFFFFF), 0.45)
            } else {
                accent
            };
            self.bg_selected = if is_dark {
                self.bg_surface.mix(accent, 0.22)
            } else {
                self.bg_window.mix(accent, 0.10)
            };
            self.bg_selected_keycap = if is_dark {
                self.bg_surface.mix(accent, 0.34)
            } else {
                self.bg_window.mix(accent, 0.18)
            };
            let white = RgbHex(0xFFFFFF);
            let dark_ink = RgbHex(0x0F172A);
            self.accent_on_primary =
                if accent.contrast_ratio(white) >= accent.contrast_ratio(dark_ink) {
                    white
                } else {
                    dark_ink
                };
        }

        (self, is_dark)
    }
}

/// Color tokens for the default dark theme (`One Dark`), homologously mapped across L0..L3.
pub const ONE_DARK_TOKENS: ThemeTokens = ThemeTokens {
    bg_window: RgbHex(0x161920),
    bg_surface: RgbHex(0x1D212B),
    bg_subcard: RgbHex(0x222733),
    bg_recessed: RgbHex(0x242936),
    bg_control_secondary: RgbHex(0x2B313E),
    bg_elevated: RgbHex(0x2B313E),
    bg_hover: RgbHex(0x2A3140),
    bg_selected: RgbHex(0x1E3356),
    bg_selected_keycap: RgbHex(0x2B436B),
    bg_keycap: RgbHex(0x2E3545),
    bg_keycap_muted: RgbHex(0x2E3545),
    bg_input: RgbHex(0x242936),
    bg_code: RgbHex(0x222733),
    divider_subtle: RgbHex(0x334155),
    toggle_off: RgbHex(0x394150),
    scrollbar_track: RgbHex(0x242936),
    scrollbar_thumb: RgbHex(0x394150),
    text_primary: RgbHex(0xF1F4F9),
    text_secondary: RgbHex(0xCBD5E1),
    text_tertiary: RgbHex(0x94A3B8),
    text_muted: RgbHex(0x94A3B8),
    text_placeholder: RgbHex(0x64748B),
    accent_blue: RgbHex(0x3B82F6),
    accent_blue_soft: RgbHex(0x1E3356),
    accent_blue_ink: RgbHex(0x93C5FD),
    accent_green: RgbHex(0x22C55E),
    accent_green_soft: RgbHex(0x143322),
    accent_green_ink: RgbHex(0x86EFAC),
    accent_amber: RgbHex(0xF59E0B),
    accent_amber_soft: RgbHex(0x3B2A12),
    accent_amber_ink: RgbHex(0xFCD34D),
    accent_purple: RgbHex(0xA78BFA),
    accent_purple_soft: RgbHex(0x2B204A),
    accent_purple_ink: RgbHex(0xDDD6FE),
    accent_red: RgbHex(0xEF4444),
    accent_red_soft: RgbHex(0x3D191B),
    accent_red_ink: RgbHex(0xFCA5A5),
    accent_on_primary: RgbHex(0xFFFFFF),
    shadow_primary_alpha: 102,
    shadow_tight_alpha: 41,
};

/// Color tokens for the primary light theme (`Minimal Light`):
/// `L0=#FFFFFF` outer shell + `L1=#F5F7FB` cool-gray island + `L2=#FFFFFF` Bento subcards / `#F3F6FA` recessed & hover + `L3=#E8F1FF` selection.
pub const MINIMAL_LIGHT_TOKENS: ThemeTokens = ThemeTokens {
    bg_window: RgbHex(0xFFFFFF),
    bg_surface: RgbHex(0xF5F7FB),
    bg_subcard: RgbHex(0xFFFFFF),
    bg_recessed: RgbHex(0xF3F6FA),
    bg_control_secondary: RgbHex(0xEFF2F7),
    bg_elevated: RgbHex(0xEFF2F7),
    bg_hover: RgbHex(0xF3F6FA),
    bg_selected: RgbHex(0xE8F1FF),
    bg_selected_keycap: RgbHex(0xD6E6FF),
    bg_keycap: RgbHex(0xF1F5F9),
    bg_keycap_muted: RgbHex(0xF1F5F9),
    bg_input: RgbHex(0xF3F6FA),
    bg_code: RgbHex(0xFFFFFF),
    divider_subtle: RgbHex(0xCBD5E1),
    toggle_off: RgbHex(0xCBD5E1),
    scrollbar_track: RgbHex(0xE5EAF2),
    scrollbar_thumb: RgbHex(0xCBD5E1),
    text_primary: RgbHex(0x0F172A),
    text_secondary: RgbHex(0x475569),
    text_tertiary: RgbHex(0x475569),
    text_muted: RgbHex(0x64748B),
    text_placeholder: RgbHex(0x94A3B8),
    accent_blue: RgbHex(0x2563EB),
    accent_blue_soft: RgbHex(0xE8F1FF),
    accent_blue_ink: RgbHex(0x2563EB),
    accent_green: RgbHex(0x16A34A),
    accent_green_soft: RgbHex(0xE6F7ED),
    accent_green_ink: RgbHex(0x15803D),
    accent_amber: RgbHex(0xD97706),
    accent_amber_soft: RgbHex(0xFEF3DC),
    accent_amber_ink: RgbHex(0xB45309),
    accent_purple: RgbHex(0x7C3AED),
    accent_purple_soft: RgbHex(0xF1EAFF),
    accent_purple_ink: RgbHex(0x6D28D9),
    accent_red: RgbHex(0xDC2626),
    accent_red_soft: RgbHex(0xFEECEB),
    accent_red_ink: RgbHex(0xB91C1C),
    accent_on_primary: RgbHex(0xFFFFFF),
    shadow_primary_alpha: 61,
    shadow_tight_alpha: 26,
};

/// Soft dark theme: `Catppuccin Mocha`, homologously mapped across L0..L3.
pub const CATPPUCCIN_MOCHA_TOKENS: ThemeTokens = ThemeTokens {
    bg_window: RgbHex(0x1E1E2E),
    bg_surface: RgbHex(0x24273A),
    bg_subcard: RgbHex(0x313244),
    bg_recessed: RgbHex(0x282B3E),
    bg_control_secondary: RgbHex(0x3B3E54),
    bg_elevated: RgbHex(0x3B3E54),
    bg_hover: RgbHex(0x30344B),
    bg_selected: RgbHex(0x363A59),
    bg_selected_keycap: RgbHex(0x454A70),
    bg_keycap: RgbHex(0x36394E),
    bg_keycap_muted: RgbHex(0x36394E),
    bg_input: RgbHex(0x282B3E),
    bg_code: RgbHex(0x313244),
    divider_subtle: RgbHex(0x45475A),
    toggle_off: RgbHex(0x45475A),
    scrollbar_track: RgbHex(0x282B3E),
    scrollbar_thumb: RgbHex(0x45475A),
    text_primary: RgbHex(0xCDD6F4),
    text_secondary: RgbHex(0xBAC2DE),
    text_tertiary: RgbHex(0xA6ADC8),
    text_muted: RgbHex(0x9399B2),
    text_placeholder: RgbHex(0x6C7086),
    accent_blue: RgbHex(0x89B4FA),
    accent_blue_soft: RgbHex(0x2A324B),
    accent_blue_ink: RgbHex(0xB4D0FB),
    accent_green: RgbHex(0xA6E3A1),
    accent_green_soft: RgbHex(0x23382C),
    accent_green_ink: RgbHex(0xA6E3A1),
    accent_amber: RgbHex(0xF9E2AF),
    accent_amber_soft: RgbHex(0x3A3222),
    accent_amber_ink: RgbHex(0xF9E2AF),
    accent_purple: RgbHex(0xCBA6F7),
    accent_purple_soft: RgbHex(0x352B49),
    accent_purple_ink: RgbHex(0xDFC7FA),
    accent_red: RgbHex(0xF38BA8),
    accent_red_soft: RgbHex(0x3E2635),
    accent_red_ink: RgbHex(0xF7B0C4),
    accent_on_primary: RgbHex(0x11111B),
    shadow_primary_alpha: 102,
    shadow_tight_alpha: 41,
};

/// Warm light theme: `Catppuccin Latte`, homologously mapped across L0..L3.
pub const CATPPUCCIN_LATTE_TOKENS: ThemeTokens = ThemeTokens {
    bg_window: RgbHex(0xFCFCFE),
    bg_surface: RgbHex(0xF1F3F8),
    bg_subcard: RgbHex(0xFFFFFF),
    bg_recessed: RgbHex(0xEFF1F6),
    bg_control_secondary: RgbHex(0xE6E9F0),
    bg_elevated: RgbHex(0xE6E9F0),
    bg_hover: RgbHex(0xEFF1F6),
    bg_selected: RgbHex(0xE4ECFE),
    bg_selected_keycap: RgbHex(0xD2E0FD),
    bg_keycap: RgbHex(0xECEEF4),
    bg_keycap_muted: RgbHex(0xECEEF4),
    bg_input: RgbHex(0xEFF1F6),
    bg_code: RgbHex(0xFFFFFF),
    divider_subtle: RgbHex(0xCCD0DA),
    toggle_off: RgbHex(0xBCC0CC),
    scrollbar_track: RgbHex(0xE2E5EE),
    scrollbar_thumb: RgbHex(0xBCC0CC),
    text_primary: RgbHex(0x4C4F69),
    text_secondary: RgbHex(0x5C5F77),
    text_tertiary: RgbHex(0x6C6F85),
    text_muted: RgbHex(0x7E8296),
    text_placeholder: RgbHex(0x9CA0B0),
    accent_blue: RgbHex(0x1E66F5),
    accent_blue_soft: RgbHex(0xDCE6FD),
    accent_blue_ink: RgbHex(0x1E66F5),
    accent_green: RgbHex(0x40A02B),
    accent_green_soft: RgbHex(0xDDF4D9),
    accent_green_ink: RgbHex(0x2D7A1E),
    accent_amber: RgbHex(0xDF8E1D),
    accent_amber_soft: RgbHex(0xFCECD4),
    accent_amber_ink: RgbHex(0xAD6B0E),
    accent_purple: RgbHex(0x8839EF),
    accent_purple_soft: RgbHex(0xEDE0FD),
    accent_purple_ink: RgbHex(0x7226D8),
    accent_red: RgbHex(0xD20F39),
    accent_red_soft: RgbHex(0xFADCE3),
    accent_red_ink: RgbHex(0xB10C30),
    accent_on_primary: RgbHex(0xFFFFFF),
    shadow_primary_alpha: 71,
    shadow_tight_alpha: 34,
};

/// Integer typography ladder shared across every panel, card, list row, and popover.
pub struct DsType;

impl DsType {
    pub const DISPLAY_PX: f32 = 18.0;
    pub const DISPLAY_LH: f32 = 24.0;
    pub const TITLE_PX: f32 = 14.0;
    pub const TITLE_LH: f32 = 20.0;
    pub const BODY_PX: f32 = 12.0;
    pub const BODY_LH: f32 = 16.0;
    pub const MONO_BODY_PX: f32 = 11.0;
    pub const MONO_BODY_LH: f32 = 16.0;
    pub const SUB_PX: f32 = 11.0;
    pub const SUB_LH: f32 = 16.0;
    pub const CAPTION_PX: f32 = 10.0;
    pub const CAPTION_LH: f32 = 13.0;
    pub const MONO_CAPTION_PX: f32 = 10.0;
    pub const MONO_CAPTION_LH: f32 = 14.0;
    pub const MICRO_PX: f32 = 9.0;
    pub const MICRO_LH: f32 = 12.0;
}

/// Integer corner-radius ladder for zero-border tonal containers and controls.
pub struct DsRadius;

impl DsRadius {
    pub const KEYCAP: f32 = 4.0;
    pub const MICRO_BTN: f32 = 5.0;
    pub const PILL: f32 = 6.0;
    pub const CONTROL: f32 = 7.0;
    pub const ROW: f32 = 8.0;
    pub const CARD: f32 = 10.0;
    pub const PANEL: f32 = 12.0;
    pub const WINDOW: f32 = 16.0;
}

/// Shared pixel dimensions and timing constants for the desktop UI.
pub struct LayoutSpec;

impl LayoutSpec {
    pub const WINDOW_DUAL_WIDTH: f32 = 732.0;
    pub const WINDOW_DUAL_MIN_WIDTH: f32 = 640.0;
    pub const WINDOW_SLIM_WIDTH: f32 = 300.0;
    pub const WINDOW_SLIM_MIN_WIDTH: f32 = 288.0;
    pub const WINDOW_HEIGHT: f32 = 440.0;
    pub const WINDOW_RADIUS: f32 = DsRadius::WINDOW;

    pub const POPOVER_RADIUS: f32 = DsRadius::PANEL;
    pub const MODAL_RADIUS: f32 = 14.0;
    pub const STICKER_RADIUS: f32 = 13.0;
    pub const STICKER_SLOT_RADIUS: f32 = 9.0;

    pub const TOPBAR_DUAL_HEIGHT: f32 = 26.0;
    pub const TOPBAR_SLIM_HEIGHT: f32 = 26.0;
    pub const FILTER_STRIP_HEIGHT: f32 = 26.0;
    pub const FILTER_STRIP_SLIM_HEIGHT: f32 = 26.0;
    pub const FOOTER_HEIGHT: f32 = 18.0;
    pub const FOOTER_SLIM_HEIGHT: f32 = 18.0;

    pub const LEFT_LIST_WIDTH: f32 = 280.0;
    pub const VAULT_LEFT_LIST_WIDTH: f32 = 280.0;
    pub const DUAL_COLUMN_GAP: f32 = 10.0;
    pub const RIGHT_PREVIEW_WIDTH: f32 = 422.0;
    pub const VAULT_RIGHT_DETAIL_WIDTH: f32 = 422.0;
    pub const RIGHT_SURFACE_RADIUS: f32 = DsRadius::PANEL;
    pub const SUBCARD_RADIUS: f32 = DsRadius::CARD;

    pub const LIST_ROW_HEIGHT: f32 = 46.0;
    pub const LIST_ROW_VAULT_HEIGHT: f32 = 46.0;
    pub const LIST_ROW_SLIM_HEIGHT: f32 = 46.0;
    pub const LIST_ROW_SLIM_ACCOUNT_HEIGHT: f32 = 46.0;
    pub const LIST_ROW_COMPACT_SINGLE_HEIGHT: f32 = 31.0;
    pub const LIST_ROW_GAP: f32 = 2.0;
    pub const LIST_ROW_VAULT_GAP: f32 = 2.0;
    pub const LIST_ROW_COMPACT_GAP: f32 = 2.5;
    pub const IMAGE_ROW_HEIGHT: f32 = 46.0;
    pub const IMAGE_THUMB_HEIGHT: f32 = 26.0;
    pub const LIST_ROW_RADIUS: f32 = DsRadius::ROW;
    pub const LIST_ROW_COMPACT_RADIUS: f32 = DsRadius::CONTROL;
    pub const TYPE_BADGE_SIZE: f32 = 26.0;
    pub const TYPE_BADGE_RADIUS: f32 = DsRadius::CONTROL;

    pub const SETTINGS_NAV_WIDTH: f32 = 168.0;
    pub const SETTINGS_CARD_RADIUS: f32 = DsRadius::CARD;
    pub const SETTINGS_CLOSE_BTN_SIZE: f32 = 26.0;
    pub const SETTINGS_CLOSE_BTN_RADIUS: f32 = DsRadius::CONTROL;

    pub const TOGGLE_WIDTH: f32 = 30.0;
    pub const TOGGLE_HEIGHT: f32 = 17.0;
    pub const TOGGLE_KNOB_SIZE: f32 = 13.0;

    pub const ACTION_DOCK_HEIGHT: f32 = 26.0;
    pub const ACTION_DOCK_RADIUS: f32 = DsRadius::CONTROL;
    pub const ACTION_DOCK_TIER_COMPACT_MAX: f32 = 372.0;
    pub const ACTION_DOCK_TIER_WIDE_MIN: f32 = 500.0;

    pub const COLLAPSE_DURATION_MS: u64 = 180;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_themes_have_distinct_four_level_tonal_hierarchy() {
        for id in ThemeId::ALL {
            let t = id.tokens();
            assert_ne!(t.bg_window, t.bg_surface, "L0 vs L1 collision in {id:?}");
            assert_ne!(
                t.bg_surface, t.bg_subcard,
                "L1 vs L2 subcard collision in {id:?}"
            );
            assert_ne!(
                t.bg_window, t.bg_recessed,
                "L0 vs L2 recessed collision in {id:?}"
            );
            assert_ne!(
                t.bg_surface, t.bg_control_secondary,
                "L1 vs secondary control collision in {id:?}"
            );
            assert_ne!(
                t.bg_window, t.bg_selected,
                "L0 vs L3 selected collision in {id:?}"
            );
            assert_ne!(t.text_primary, t.bg_surface);
            assert_ne!(t.text_primary, t.bg_subcard);
            let ratio = t.accent_blue.contrast_ratio(t.accent_on_primary);
            assert!(
                ratio >= 3.6,
                "primary CTA contrast too low for {id:?}: {ratio:.2}"
            );
        }
        assert_eq!(MINIMAL_LIGHT_TOKENS.bg_window, RgbHex(0xFFFFFF));
        assert_eq!(MINIMAL_LIGHT_TOKENS.bg_surface, RgbHex(0xF5F7FB));
        assert_eq!(MINIMAL_LIGHT_TOKENS.bg_subcard, RgbHex(0xFFFFFF));
        assert_eq!(MINIMAL_LIGHT_TOKENS.bg_recessed, RgbHex(0xF3F6FA));
        assert_eq!(MINIMAL_LIGHT_TOKENS.bg_control_secondary, RgbHex(0xEFF2F7));
        assert_eq!(MINIMAL_LIGHT_TOKENS.bg_selected, RgbHex(0xE8F1FF));
        assert_eq!(MINIMAL_LIGHT_TOKENS.accent_green, RgbHex(0x16A34A));
        assert_eq!(MINIMAL_LIGHT_TOKENS.toggle_off, RgbHex(0xCBD5E1));
    }

    #[test]
    fn custom_surface_and_accent_derive_accessible_tonal_hierarchy() {
        assert_eq!(RgbHex::parse_hex("#f3f1ec"), Some(RgbHex(0xF3F1EC)));
        assert_eq!(RgbHex::parse_hex("abc"), Some(RgbHex(0xAABBCC)));
        assert!(RgbHex::parse_hex("not-hex").is_none());

        let (light_tokens, light_dark) =
            MINIMAL_LIGHT_TOKENS.with_custom_colors(false, Some("#F3F1EC"), Some("#475569"));
        assert!(!light_dark);
        assert_eq!(light_tokens.bg_window, RgbHex(0xF3F1EC));
        assert_ne!(light_tokens.bg_window, light_tokens.bg_surface);
        assert_ne!(light_tokens.bg_surface, light_tokens.bg_subcard);
        assert_eq!(light_tokens.accent_blue, RgbHex(0x475569));
        assert_eq!(light_tokens.accent_on_primary, RgbHex(0xFFFFFF));

        let (dark_tokens, is_dark) =
            ONE_DARK_TOKENS.with_custom_colors(true, Some("#1C1E24"), Some("#FACC15"));
        assert!(is_dark);
        assert_eq!(dark_tokens.bg_window, RgbHex(0x1C1E24));
        assert_ne!(dark_tokens.bg_window, dark_tokens.bg_surface);
        assert_ne!(dark_tokens.bg_surface, dark_tokens.bg_subcard);
        assert_eq!(dark_tokens.accent_on_primary, RgbHex(0x0F172A));
    }
}
