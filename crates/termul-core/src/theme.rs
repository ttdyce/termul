use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// 24-bit truecolor palette for termul chrome, borders, SSH pills, and overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub name: &'static str,
    pub bar_bg: Rgb,
    pub bar_fg: Rgb,
    pub tab_active_bg: Rgb,
    pub tab_active_fg: Rgb,
    pub tab_inactive_bg: Rgb,
    pub tab_inactive_fg: Rgb,
    pub tab_pinned_bg: Rgb,
    pub tab_pinned_fg: Rgb,
    pub border_active: Rgb,
    pub border_inactive: Rgb,
    pub accent: Rgb,
    pub danger: Rgb,
    pub warning: Rgb,
    pub info: Rgb,
    pub success: Rgb,
    pub muted: Rgb,
    pub overlay_bg: Rgb,
    pub overlay_border: Rgb,
    pub surface_alt: Rgb,
    pub shadow: Rgb,
    pub selection_bg: Rgb,
    pub selection_fg: Rgb,
    pub search_match_bg: Rgb,
    pub search_match_fg: Rgb,
}

impl Theme {
    pub fn by_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "catppuccin-mocha" => Self::catppuccin_mocha(),
            "rose-pine" => Self::rose_pine(),
            "minimal" => Self::minimal(),
            _ => Self::tokyo_night(),
        }
    }

    pub fn tokyo_night() -> Self {
        Self {
            name: "tokyo-night",
            bar_bg: Rgb(22, 22, 30),
            bar_fg: Rgb(169, 177, 214),
            tab_active_bg: Rgb(59, 66, 97),
            tab_active_fg: Rgb(192, 202, 245),
            tab_inactive_bg: Rgb(22, 22, 30),
            tab_inactive_fg: Rgb(115, 122, 162),
            tab_pinned_bg: Rgb(31, 35, 53),
            tab_pinned_fg: Rgb(125, 207, 255),
            border_active: Rgb(122, 162, 247),
            border_inactive: Rgb(41, 46, 66),
            accent: Rgb(187, 154, 247),
            danger: Rgb(247, 118, 142),
            warning: Rgb(224, 175, 104),
            info: Rgb(125, 207, 255),
            success: Rgb(158, 206, 106),
            muted: Rgb(86, 95, 137),
            overlay_bg: Rgb(31, 35, 53),
            overlay_border: Rgb(122, 162, 247),
            surface_alt: Rgb(41, 46, 66),
            shadow: Rgb(12, 12, 18),
            selection_bg: Rgb(45, 63, 118),
            selection_fg: Rgb(192, 202, 245),
            search_match_bg: Rgb(224, 175, 104),
            search_match_fg: Rgb(22, 22, 30),
        }
    }

    pub fn catppuccin_mocha() -> Self {
        Self {
            name: "catppuccin-mocha",
            bar_bg: Rgb(24, 24, 37),
            bar_fg: Rgb(205, 214, 244),
            tab_active_bg: Rgb(49, 50, 68),
            tab_active_fg: Rgb(205, 214, 244),
            tab_inactive_bg: Rgb(24, 24, 37),
            tab_inactive_fg: Rgb(127, 132, 156),
            tab_pinned_bg: Rgb(30, 30, 46),
            tab_pinned_fg: Rgb(137, 220, 235),
            border_active: Rgb(180, 190, 254),
            border_inactive: Rgb(49, 50, 68),
            accent: Rgb(203, 166, 247),
            danger: Rgb(243, 139, 168),
            warning: Rgb(250, 179, 135),
            info: Rgb(137, 220, 235),
            success: Rgb(166, 227, 161),
            muted: Rgb(108, 112, 134),
            overlay_bg: Rgb(24, 24, 37),
            overlay_border: Rgb(180, 190, 254),
            surface_alt: Rgb(49, 50, 68),
            shadow: Rgb(17, 17, 27),
            selection_bg: Rgb(69, 71, 90),
            selection_fg: Rgb(205, 214, 244),
            search_match_bg: Rgb(249, 226, 175),
            search_match_fg: Rgb(17, 17, 27),
        }
    }

    pub fn rose_pine() -> Self {
        Self {
            name: "rose-pine",
            bar_bg: Rgb(31, 29, 46),
            bar_fg: Rgb(224, 222, 244),
            tab_active_bg: Rgb(64, 61, 82),
            tab_active_fg: Rgb(224, 222, 244),
            tab_inactive_bg: Rgb(31, 29, 46),
            tab_inactive_fg: Rgb(144, 140, 170),
            tab_pinned_bg: Rgb(38, 35, 58),
            tab_pinned_fg: Rgb(156, 207, 216),
            border_active: Rgb(235, 188, 186),
            border_inactive: Rgb(38, 35, 58),
            accent: Rgb(196, 167, 231),
            danger: Rgb(235, 111, 146),
            warning: Rgb(246, 193, 119),
            info: Rgb(156, 207, 216),
            success: Rgb(62, 143, 176),
            muted: Rgb(110, 106, 134),
            overlay_bg: Rgb(31, 29, 46),
            overlay_border: Rgb(196, 167, 231),
            surface_alt: Rgb(38, 35, 58),
            shadow: Rgb(14, 13, 20),
            selection_bg: Rgb(64, 61, 82),
            selection_fg: Rgb(224, 222, 244),
            search_match_bg: Rgb(246, 193, 119),
            search_match_fg: Rgb(25, 23, 36),
        }
    }

    pub fn minimal() -> Self {
        Self {
            name: "minimal",
            bar_bg: Rgb(18, 18, 18),
            bar_fg: Rgb(200, 200, 200),
            tab_active_bg: Rgb(48, 48, 48),
            tab_active_fg: Rgb(240, 240, 240),
            tab_inactive_bg: Rgb(18, 18, 18),
            tab_inactive_fg: Rgb(128, 128, 128),
            tab_pinned_bg: Rgb(28, 28, 28),
            tab_pinned_fg: Rgb(220, 220, 220),
            border_active: Rgb(200, 200, 200),
            border_inactive: Rgb(52, 52, 52),
            accent: Rgb(230, 230, 230),
            danger: Rgb(229, 85, 97),
            warning: Rgb(229, 192, 123),
            info: Rgb(130, 170, 255),
            success: Rgb(152, 195, 121),
            muted: Rgb(100, 100, 100),
            overlay_bg: Rgb(24, 24, 24),
            overlay_border: Rgb(90, 90, 90),
            surface_alt: Rgb(40, 40, 40),
            shadow: Rgb(8, 8, 8),
            selection_bg: Rgb(60, 60, 60),
            selection_fg: Rgb(245, 245, 245),
            search_match_bg: Rgb(229, 192, 123),
            search_match_fg: Rgb(18, 18, 18),
        }
    }
}
