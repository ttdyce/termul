use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// Terminal color token supporting adaptive host colors (`Reset`/`Indexed`) and truecolor (`Rgb`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeColor {
    Reset,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl ThemeColor {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self::Rgb(r, g, b)
    }
}

impl From<Rgb> for ThemeColor {
    fn from(c: Rgb) -> Self {
        Self::Rgb(c.0, c.1, c.2)
    }
}

/// Color palette and surface tokens for termul chrome, borders, SSH tags, and overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub name: &'static str,
    pub is_light: bool,
    pub borderless_modals: bool,
    pub scrim_base: Option<Rgb>,

    // Surface ramp
    pub frame_bg: ThemeColor,
    pub bar_bg: ThemeColor,
    pub tab_active_bg: ThemeColor,
    pub tab_active_fg: ThemeColor,
    pub tab_pinned_bg: ThemeColor,
    pub overlay_bg: ThemeColor,
    pub surface_alt: ThemeColor,
    pub selection_bg: ThemeColor,

    // Typography & borders
    pub fg: ThemeColor,
    pub fg_muted: ThemeColor,
    pub fg_subtle: ThemeColor,
    pub border_active: ThemeColor,
    pub border_inactive: ThemeColor,
    pub overlay_border: ThemeColor,

    // Unified accent & semantic tones (+ soft tinted pill backgrounds)
    pub accent: ThemeColor,
    pub accent_fg: ThemeColor,
    pub danger: ThemeColor,
    pub danger_bg: ThemeColor,
    pub warning: ThemeColor,
    pub warning_bg: ThemeColor,
    pub info: ThemeColor,
    pub info_bg: ThemeColor,
    pub success: ThemeColor,
    pub success_bg: ThemeColor,

    // Selection & search
    pub selection_fg: ThemeColor,
    pub search_match_bg: ThemeColor,
    pub search_match_fg: ThemeColor,
}

impl Theme {
    pub const AVAILABLE_NAMES: &'static [&'static str] = &[
        "obsidian",
        "terminal",
        "paper",
        "tokyo-night",
        "catppuccin-mocha",
        "rose-pine",
        "minimal",
    ];

    pub fn by_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "terminal" => Self::terminal(),
            "paper" => Self::paper(),
            "tokyo-night" => Self::tokyo_night(),
            "catppuccin-mocha" => Self::catppuccin_mocha(),
            "rose-pine" => Self::rose_pine(),
            "minimal" => Self::minimal(),
            _ => Self::obsidian(),
        }
    }

    pub fn swatches(&self) -> [ThemeColor; 5] {
        [self.accent, self.info, self.success, self.warning, self.danger]
    }

    pub fn obsidian() -> Self {
        Self {
            name: "obsidian",
            is_light: false,
            borderless_modals: true,
            scrim_base: Some(Rgb(7, 8, 11)),
            frame_bg: ThemeColor::rgb(8, 9, 12),
            bar_bg: ThemeColor::rgb(15, 16, 20),
            tab_active_bg: ThemeColor::rgb(116, 168, 255),
            tab_active_fg: ThemeColor::rgb(12, 14, 18),
            tab_pinned_bg: ThemeColor::rgb(21, 27, 38),
            overlay_bg: ThemeColor::rgb(22, 24, 30),
            surface_alt: ThemeColor::rgb(33, 36, 45),
            selection_bg: ThemeColor::rgb(38, 43, 56),
            fg: ThemeColor::rgb(228, 231, 238),
            fg_muted: ThemeColor::rgb(136, 144, 162),
            fg_subtle: ThemeColor::rgb(78, 84, 99),
            border_active: ThemeColor::rgb(116, 168, 255),
            border_inactive: ThemeColor::rgb(40, 44, 54),
            overlay_border: ThemeColor::rgb(52, 57, 70),
            accent: ThemeColor::rgb(116, 168, 255),
            accent_fg: ThemeColor::rgb(12, 14, 18),
            danger: ThemeColor::rgb(248, 113, 133),
            danger_bg: ThemeColor::rgb(54, 24, 31),
            warning: ThemeColor::rgb(240, 185, 102),
            warning_bg: ThemeColor::rgb(48, 37, 22),
            info: ThemeColor::rgb(110, 203, 246),
            info_bg: ThemeColor::rgb(22, 41, 52),
            success: ThemeColor::rgb(110, 214, 152),
            success_bg: ThemeColor::rgb(22, 46, 33),
            selection_fg: ThemeColor::rgb(238, 241, 248),
            search_match_bg: ThemeColor::rgb(72, 58, 28),
            search_match_fg: ThemeColor::rgb(248, 214, 134),
        }
    }

    pub fn terminal() -> Self {
        Self {
            name: "terminal",
            is_light: false,
            borderless_modals: false,
            scrim_base: None,
            frame_bg: ThemeColor::Reset,
            bar_bg: ThemeColor::Reset,
            tab_active_bg: ThemeColor::Reset,
            tab_active_fg: ThemeColor::Reset,
            tab_pinned_bg: ThemeColor::Reset,
            overlay_bg: ThemeColor::Reset,
            surface_alt: ThemeColor::Reset,
            selection_bg: ThemeColor::Reset,
            fg: ThemeColor::Reset,
            fg_muted: ThemeColor::Indexed(8),
            fg_subtle: ThemeColor::Indexed(8),
            border_active: ThemeColor::Indexed(4),
            border_inactive: ThemeColor::Indexed(8),
            overlay_border: ThemeColor::Indexed(8),
            accent: ThemeColor::Indexed(4),
            accent_fg: ThemeColor::Reset,
            danger: ThemeColor::Indexed(1),
            danger_bg: ThemeColor::Reset,
            warning: ThemeColor::Indexed(3),
            warning_bg: ThemeColor::Reset,
            info: ThemeColor::Indexed(6),
            info_bg: ThemeColor::Reset,
            success: ThemeColor::Indexed(2),
            success_bg: ThemeColor::Reset,
            selection_fg: ThemeColor::Reset,
            search_match_bg: ThemeColor::Indexed(3),
            search_match_fg: ThemeColor::Indexed(0),
        }
    }

    pub fn paper() -> Self {
        Self {
            name: "paper",
            is_light: true,
            borderless_modals: true,
            scrim_base: Some(Rgb(215, 212, 204)),
            frame_bg: ThemeColor::rgb(230, 227, 220),
            bar_bg: ThemeColor::rgb(242, 240, 235),
            tab_active_bg: ThemeColor::rgb(37, 99, 235),
            tab_active_fg: ThemeColor::rgb(255, 255, 255),
            tab_pinned_bg: ThemeColor::rgb(228, 234, 244),
            overlay_bg: ThemeColor::rgb(250, 249, 246),
            surface_alt: ThemeColor::rgb(233, 230, 223),
            selection_bg: ThemeColor::rgb(223, 232, 247),
            fg: ThemeColor::rgb(28, 30, 36),
            fg_muted: ThemeColor::rgb(104, 110, 122),
            fg_subtle: ThemeColor::rgb(158, 162, 172),
            border_active: ThemeColor::rgb(37, 99, 235),
            border_inactive: ThemeColor::rgb(212, 209, 201),
            overlay_border: ThemeColor::rgb(196, 192, 184),
            accent: ThemeColor::rgb(37, 99, 235),
            accent_fg: ThemeColor::rgb(255, 255, 255),
            danger: ThemeColor::rgb(196, 39, 64),
            danger_bg: ThemeColor::rgb(252, 228, 232),
            warning: ThemeColor::rgb(166, 102, 14),
            warning_bg: ThemeColor::rgb(252, 240, 214),
            info: ThemeColor::rgb(20, 116, 168),
            info_bg: ThemeColor::rgb(224, 241, 250),
            success: ThemeColor::rgb(26, 130, 74),
            success_bg: ThemeColor::rgb(224, 245, 232),
            selection_fg: ThemeColor::rgb(20, 24, 32),
            search_match_bg: ThemeColor::rgb(252, 232, 178),
            search_match_fg: ThemeColor::rgb(28, 30, 36),
        }
    }

    pub fn tokyo_night() -> Self {
        Self {
            name: "tokyo-night",
            is_light: false,
            borderless_modals: true,
            scrim_base: Some(Rgb(12, 13, 19)),
            frame_bg: ThemeColor::rgb(13, 14, 20),
            bar_bg: ThemeColor::rgb(22, 22, 30),
            tab_active_bg: ThemeColor::rgb(122, 162, 247),
            tab_active_fg: ThemeColor::rgb(22, 22, 30),
            tab_pinned_bg: ThemeColor::rgb(29, 35, 50),
            overlay_bg: ThemeColor::rgb(28, 31, 46),
            surface_alt: ThemeColor::rgb(41, 46, 66),
            selection_bg: ThemeColor::rgb(45, 63, 118),
            fg: ThemeColor::rgb(192, 202, 245),
            fg_muted: ThemeColor::rgb(132, 142, 184),
            fg_subtle: ThemeColor::rgb(86, 95, 137),
            border_active: ThemeColor::rgb(122, 162, 247),
            border_inactive: ThemeColor::rgb(41, 46, 66),
            overlay_border: ThemeColor::rgb(62, 70, 102),
            accent: ThemeColor::rgb(122, 162, 247),
            accent_fg: ThemeColor::rgb(22, 22, 30),
            danger: ThemeColor::rgb(247, 118, 142),
            danger_bg: ThemeColor::rgb(59, 31, 45),
            warning: ThemeColor::rgb(224, 175, 104),
            warning_bg: ThemeColor::rgb(54, 44, 32),
            info: ThemeColor::rgb(125, 207, 255),
            info_bg: ThemeColor::rgb(30, 49, 66),
            success: ThemeColor::rgb(158, 206, 106),
            success_bg: ThemeColor::rgb(37, 49, 36),
            selection_fg: ThemeColor::rgb(214, 222, 250),
            search_match_bg: ThemeColor::rgb(72, 57, 34),
            search_match_fg: ThemeColor::rgb(224, 175, 104),
        }
    }

    pub fn catppuccin_mocha() -> Self {
        Self {
            name: "catppuccin-mocha",
            is_light: false,
            borderless_modals: true,
            scrim_base: Some(Rgb(14, 14, 22)),
            frame_bg: ThemeColor::rgb(17, 17, 27),
            bar_bg: ThemeColor::rgb(24, 24, 37),
            tab_active_bg: ThemeColor::rgb(180, 190, 254),
            tab_active_fg: ThemeColor::rgb(17, 17, 27),
            tab_pinned_bg: ThemeColor::rgb(32, 36, 54),
            overlay_bg: ThemeColor::rgb(30, 30, 46),
            surface_alt: ThemeColor::rgb(49, 50, 68),
            selection_bg: ThemeColor::rgb(65, 68, 92),
            fg: ThemeColor::rgb(205, 214, 244),
            fg_muted: ThemeColor::rgb(147, 153, 178),
            fg_subtle: ThemeColor::rgb(108, 112, 134),
            border_active: ThemeColor::rgb(180, 190, 254),
            border_inactive: ThemeColor::rgb(49, 50, 68),
            overlay_border: ThemeColor::rgb(69, 71, 90),
            accent: ThemeColor::rgb(180, 190, 254),
            accent_fg: ThemeColor::rgb(17, 17, 27),
            danger: ThemeColor::rgb(243, 139, 168),
            danger_bg: ThemeColor::rgb(62, 34, 48),
            warning: ThemeColor::rgb(250, 179, 135),
            warning_bg: ThemeColor::rgb(62, 44, 38),
            info: ThemeColor::rgb(137, 220, 235),
            info_bg: ThemeColor::rgb(32, 53, 62),
            success: ThemeColor::rgb(166, 227, 161),
            success_bg: ThemeColor::rgb(38, 54, 43),
            selection_fg: ThemeColor::rgb(220, 226, 248),
            search_match_bg: ThemeColor::rgb(74, 62, 42),
            search_match_fg: ThemeColor::rgb(249, 226, 175),
        }
    }

    pub fn rose_pine() -> Self {
        Self {
            name: "rose-pine",
            is_light: false,
            borderless_modals: true,
            scrim_base: Some(Rgb(16, 14, 23)),
            frame_bg: ThemeColor::rgb(17, 15, 25),
            bar_bg: ThemeColor::rgb(25, 23, 36),
            tab_active_bg: ThemeColor::rgb(235, 188, 186),
            tab_active_fg: ThemeColor::rgb(25, 23, 36),
            tab_pinned_bg: ThemeColor::rgb(35, 33, 52),
            overlay_bg: ThemeColor::rgb(31, 29, 46),
            surface_alt: ThemeColor::rgb(46, 43, 66),
            selection_bg: ThemeColor::rgb(64, 61, 82),
            fg: ThemeColor::rgb(224, 222, 244),
            fg_muted: ThemeColor::rgb(144, 140, 170),
            fg_subtle: ThemeColor::rgb(110, 106, 134),
            border_active: ThemeColor::rgb(235, 188, 186),
            border_inactive: ThemeColor::rgb(46, 43, 66),
            overlay_border: ThemeColor::rgb(68, 65, 90),
            accent: ThemeColor::rgb(235, 188, 186),
            accent_fg: ThemeColor::rgb(25, 23, 36),
            danger: ThemeColor::rgb(235, 111, 146),
            danger_bg: ThemeColor::rgb(61, 30, 48),
            warning: ThemeColor::rgb(246, 193, 119),
            warning_bg: ThemeColor::rgb(62, 47, 36),
            info: ThemeColor::rgb(156, 207, 216),
            info_bg: ThemeColor::rgb(36, 51, 61),
            success: ThemeColor::rgb(62, 143, 176),
            success_bg: ThemeColor::rgb(29, 45, 58),
            selection_fg: ThemeColor::rgb(236, 234, 248),
            search_match_bg: ThemeColor::rgb(72, 54, 34),
            search_match_fg: ThemeColor::rgb(246, 193, 119),
        }
    }

    pub fn minimal() -> Self {
        Self {
            name: "minimal",
            is_light: false,
            borderless_modals: true,
            scrim_base: Some(Rgb(8, 8, 8)),
            frame_bg: ThemeColor::rgb(9, 9, 9),
            bar_bg: ThemeColor::rgb(16, 16, 16),
            tab_active_bg: ThemeColor::rgb(232, 232, 232),
            tab_active_fg: ThemeColor::rgb(16, 16, 16),
            tab_pinned_bg: ThemeColor::rgb(26, 26, 26),
            overlay_bg: ThemeColor::rgb(24, 24, 24),
            surface_alt: ThemeColor::rgb(38, 38, 38),
            selection_bg: ThemeColor::rgb(52, 52, 52),
            fg: ThemeColor::rgb(228, 228, 228),
            fg_muted: ThemeColor::rgb(142, 142, 142),
            fg_subtle: ThemeColor::rgb(90, 90, 90),
            border_active: ThemeColor::rgb(212, 212, 212),
            border_inactive: ThemeColor::rgb(46, 46, 46),
            overlay_border: ThemeColor::rgb(72, 72, 72),
            accent: ThemeColor::rgb(232, 232, 232),
            accent_fg: ThemeColor::rgb(16, 16, 16),
            danger: ThemeColor::rgb(229, 85, 97),
            danger_bg: ThemeColor::rgb(54, 24, 28),
            warning: ThemeColor::rgb(229, 192, 123),
            warning_bg: ThemeColor::rgb(52, 43, 26),
            info: ThemeColor::rgb(130, 170, 255),
            info_bg: ThemeColor::rgb(26, 37, 56),
            success: ThemeColor::rgb(152, 195, 121),
            success_bg: ThemeColor::rgb(32, 46, 29),
            selection_fg: ThemeColor::rgb(245, 245, 245),
            search_match_bg: ThemeColor::rgb(64, 52, 28),
            search_match_fg: ThemeColor::rgb(229, 192, 123),
        }
    }
}
