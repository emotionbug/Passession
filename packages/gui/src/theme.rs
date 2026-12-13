//! Port of `lib/ui/theme.dart`: the built-in PSESS palettes, typography axes and control
//! geometry, resolved at runtime from `preferences.theme` and the OS appearance.
//!
//! Makepad DSL colours are fixed at load time, so every PSESS primitive copies the current
//! [`Palette`] into its instance fields on each draw. [`epoch`] changes whenever the palette or
//! typography changes; widgets that push values into stock DSL widgets with `apply_over` use
//! [`apply_if_changed`] to do that only once per change.

use std::cell::RefCell;

use makepad_widgets::*;
use serde_json::Value;

use crate::common::UiContext;

live_design! {
    use link::shaders::*;
    use link::theme::*;

    // Latin IBM Plex (bundled by makepad-widgets), Hangul Noto Sans KR (packages/gui/resources),
    // CJK LXGW and colour emoji (bundled by makepad-widgets). Order is the fallback order.
    pub PSESS_FONT_REGULAR = <THEME_FONT_REGULAR> {}
    pub PSESS_FONT_MEDIUM = <THEME_FONT_BOLD> {}
    pub PSESS_FONT_SEMIBOLD = <THEME_FONT_BOLD> {}
    pub PSESS_FONT_BOLD = <THEME_FONT_BOLD> {}
    pub PSESS_FONT_MONO = <THEME_FONT_CODE> {}
    // Lucide 300 weight, the glyph set of the original lucide_icons_flutter `*300` icons.
    pub PSESS_FONT_ICON = {
        font_family: {
            lucide = font("crate://self/resources/fonts/Lucide-w300.ttf", 0.0, 0.0)
        },
        line_spacing: 1.0
    }

    // First-paint defaults (dark palette); runtime colours come from `Palette`.
    pub PSESS_DARK_SURFACE0 = #x181b1a
    pub PSESS_DARK_SURFACE1 = #x1e2120
    pub PSESS_DARK_SURFACE2 = #x272a29
    pub PSESS_DARK_SIDEBAR = #x141716
    pub PSESS_DARK_FOREGROUND = #fafafa
    pub PSESS_DARK_MUTED = #a1a5a4

    // Rounded rectangle with optional inside border; all colours are per-instance so one draw
    // call serves every surface regardless of palette. Uses an exact signed distance:
    // `Sdf2d::box` doubles the radius and is not a true distance inside the shape, so square
    // boxes come out nearly transparent and pill radii turn into chamfered ends.
    pub DrawBox = {{DrawBox}} {
        fn pixel(self) -> vec4 {
            let size = self.rect_size;
            let p = self.pos * size - size * 0.5;
            let r = min(self.radius, min(size.x, size.y) * 0.5);
            let q = abs(p) - size * 0.5 + vec2(r, r);
            let d = length(max(q, vec2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
            let outer = clamp(0.5 - d, 0.0, 1.0);
            let fill = vec4(self.color.rgb * self.color.a, self.color.a);
            let bw = self.border_width;
            if bw > 0.0 {
                let border = vec4(self.border_color.rgb * self.border_color.a, self.border_color.a);
                let inner = clamp(0.5 - (d + bw), 0.0, 1.0);
                return mix(border, fill, inner) * outer * self.opacity;
            }
            return fill * outer * self.opacity;
        }
    }

    // Ring/arc used by status marks and spinners: `progress` 0..1 of the ring is drawn
    // starting at `rotation` (turns).
    pub DrawRing = {{DrawRing}} {
        fn pixel(self) -> vec4 {
            let sdf = Sdf2d::viewport(self.pos * self.rect_size);
            let c = self.rect_size * 0.5;
            let r = min(c.x, c.y) - self.stroke * 0.5 - 0.5;
            if self.progress >= 1.0 {
                sdf.circle(c.x, c.y, r);
                sdf.stroke(self.color, self.stroke);
                return sdf.result;
            }
            let start = self.rotation * 6.283185;
            let end = start + self.progress * 6.283185;
            sdf.arc_round_caps(c.x, c.y, r, start, end, self.stroke);
            sdf.fill(self.color);
            return sdf.result;
        }
    }
}

#[derive(Live, LiveHook, LiveRegister)]
#[repr(C)]
pub struct DrawBox {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub color: Vec4,
    #[live]
    pub border_color: Vec4,
    #[live(0.0_f32)]
    pub border_width: f32,
    #[live(0.0_f32)]
    pub radius: f32,
    #[live(1.0_f32)]
    pub opacity: f32,
}

impl DrawBox {
    /// Draws one box in absolute coordinates at the current `opacity`.
    pub fn paint(&mut self, cx: &mut Cx2d, rect: Rect, fill: Vec4, radius: f64) {
        self.color = fill;
        self.border_width = 0.0;
        self.radius = radius as f32;
        self.draw_abs(cx, rect);
    }

    pub fn paint_bordered(
        &mut self,
        cx: &mut Cx2d,
        rect: Rect,
        fill: Vec4,
        border: Vec4,
        border_width: f64,
        radius: f64,
    ) {
        self.color = fill;
        self.border_color = border;
        self.border_width = border_width as f32;
        self.radius = radius as f32;
        self.draw_abs(cx, rect);
    }
}

#[derive(Live, LiveHook, LiveRegister)]
#[repr(C)]
pub struct DrawRing {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub color: Vec4,
    #[live(1.5_f32)]
    pub stroke: f32,
    #[live(1.0_f32)]
    pub progress: f32,
    #[live(0.0_f32)]
    pub rotation: f32,
}

/// Flutter `PsessColors` plus the `ColorScheme` entries widgets read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub is_dark: bool,
    pub surface0: Vec4,
    pub surface1: Vec4,
    pub surface2: Vec4,
    pub surface3: Vec4,
    pub surface4: Vec4,
    pub sidebar: Vec4,
    /// Original `psessSidebarHover`: the row hover fill in the sidebar.
    pub sidebar_hover: Vec4,
    pub selected: Vec4,
    pub muted: Vec4,
    pub extra_muted: Vec4,
    pub accent: Vec4,
    pub accent_bright: Vec4,
    pub added: Vec4,
    pub removed: Vec4,
    pub success: Vec4,
    pub danger: Vec4,
    pub warning: Vec4,
    pub running: Vec4,
    pub border: Vec4,
    pub border_accent: Vec4,
    pub foreground: Vec4,
    pub primary: Vec4,
    pub on_primary: Vec4,
    /// `ColorScheme.onTertiary`: text on the accent (original `accentForeground`).
    pub on_tertiary: Vec4,
    /// `ColorScheme.error`.
    pub destructive: Vec4,
    /// Original `interactionHighlight`: icon-button hover/press fill.
    pub interaction_highlight: Vec4,
    /// Original palette red-300 field error line.
    pub field_error: Vec4,
    /// Modal scrim behind dialogs and sheets.
    pub scrim: Vec4,
    /// Merged pull request purple.
    pub merged: Vec4,
    /// Window/scaffold background (`scaffoldBackgroundColor`).
    pub background: Vec4,
    /// Dialog surface (`dialogTheme.backgroundColor`).
    pub dialog: Vec4,
}

/// Flutter `PsessTypography`: independent UI/content/code size axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Typography {
    pub ui_base_font_size: f64,
    pub content_font_size: f64,
    pub code_font_size: f64,
    pub content_max_width: f64,
    pub mobile: bool,
    authored_ui_base_font_size: f64,
    system_text_scale: psess_gui_platform::appearance::TextScale,
}

impl Typography {
    /// Scale a text-only metric (for example an authored fixed line height),
    /// without changing spacing, display density, or app font preferences.
    pub fn system_size(&self, authored_px: f64) -> f64 {
        self.system_text_scale.logical_size(authored_px)
    }

    /// `uiSize`: an authored size at the 14px base, scaled by `uiBaseFontSize`.
    pub fn ui_size(&self, authored_px: f64) -> f64 {
        self.system_text_scale
            .logical_size((authored_px * self.authored_ui_base_font_size / 14.0).round())
    }

    /// Logical pixels to a Makepad `font_size` (points at 96 dpi).
    pub fn pt(px: f64) -> f32 {
        (px * 0.75) as f32
    }

    /// Authored UI size straight to Makepad points.
    pub fn ui_pt(&self, authored_px: f64) -> f32 {
        Self::pt(self.ui_size(authored_px))
    }
}

/// Original `control-geometry.ts` sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Live, LiveHook)]
#[live_ignore]
pub enum ControlSize {
    Xs,
    Sm,
    #[pick]
    Md,
    Lg,
}

pub fn control_height(size: ControlSize) -> f64 {
    let (height, font) = match size {
        ControlSize::Xs => (28.0, 12.0),
        ControlSize::Sm => (32.0, 14.0),
        ControlSize::Md | ControlSize::Lg => (44.0, 14.0),
    };
    let typography = current_typography();
    // Grow only for the extra text height, not the display-density scale.
    let authored = (font * typography.authored_ui_base_font_size / 14.0).round();
    height + (typography.ui_size(font) - authored).max(0.0) * 1.5
}

pub fn control_icon_size(size: ControlSize) -> f64 {
    match size {
        ControlSize::Xs => 12.0,
        ControlSize::Sm => 14.0,
        ControlSize::Md => 16.0,
        ControlSize::Lg => 20.0,
    }
}

/// Flutter colour literal `0xAARRGGBB`.
pub const fn argb(value: u32) -> Vec4 {
    Vec4 {
        x: ((value >> 16) & 0xff) as f32 / 255.0,
        y: ((value >> 8) & 0xff) as f32 / 255.0,
        z: (value & 0xff) as f32 / 255.0,
        w: ((value >> 24) & 0xff) as f32 / 255.0,
    }
}

/// `color.withValues(alpha: a)`.
pub fn with_alpha(color: Vec4, alpha: f32) -> Vec4 {
    Vec4 { w: alpha, ..color }
}

/// Multiplies the existing alpha (Flutter `Opacity`).
pub fn fade(color: Vec4, opacity: f32) -> Vec4 {
    Vec4 {
        w: color.w * opacity,
        ..color
    }
}

/// The selection style of a Makepad `TextInput`, for `apply_over`. Its shader reads a
/// different colour per state (focused, hovered, pressed, empty, disabled), and Makepad's
/// defaults for those are faint white tints for its own dark theme: a field that set only
/// `color` showed no selection while focused on a light surface. Every state gets `color`.
pub fn text_selection(color: Vec4) -> Vec<LiveNode> {
    live! {
        draw_selection: {
            color: (color), color_hover: (color), color_focus: (color),
            color_down: (color), color_empty: (color), color_disabled: (color)
        }
    }
    .to_vec()
}

// Slate/indigo for the system pair, sage/teal and sand/terracotta for warmer
// surfaces. Accent is used for both text and fills, including in the composer.
pub(crate) const THEMES: &[&str] = &[
    "auto",
    "light",
    "light-sand",
    "dark",
    "sage",
    "zinc",
    "midnight",
    "claude",
    "ghostty",
    "pureBlack",
];

struct Raw {
    surfaces: [u32; 5],
    sidebar: u32,
    selected: u32,
    foreground: u32,
    muted: u32,
    extra_muted: u32,
    border: u32,
    border_accent: u32,
    accent: u32,
    accent_bright: u32,
}

const DARK: Raw = Raw {
    surfaces: [0xff141518, 0xff18191b, 0xff212225, 0xff2e3135, 0xff393d44],
    sidebar: 0xff111113,
    selected: 0xff293253,
    foreground: 0xffedeef0,
    muted: 0xffb5bac4,
    extra_muted: 0xffa0a6b1,
    border: 0xff303339,
    border_accent: 0xff43484e,
    accent: 0xffa3b4ff,
    accent_bright: 0xffbfccff,
};

const LIGHT: Raw = Raw {
    surfaces: [0xffffffff, 0xfff9f9fb, 0xfff0f0f3, 0xffe8e8ec, 0xffe0e1e6],
    sidebar: 0xfff5f6f9,
    selected: 0xffe2e8ff,
    foreground: 0xff1c2024,
    muted: 0xff505662,
    extra_muted: 0xff60646c,
    border: 0xffd9d9e0,
    border_accent: 0xffc6c9d3,
    accent: 0xff3a51bc,
    accent_bright: 0xff2d429f,
};

fn raw_palette(theme: &str, dark: bool) -> Raw {
    if !dark {
        return if theme == "light-sand" {
            Raw {
                surfaces: [0xfffdfcf9, 0xfff9f8f5, 0xfff1f0ed, 0xffebe9e4, 0xffe2e1de],
                sidebar: 0xfff5f3ed,
                selected: 0xfff8e4d7,
                foreground: 0xff28241e,
                muted: 0xff59544b,
                extra_muted: 0xff656057,
                border: 0xffddd9d1,
                border_accent: 0xffccc6bd,
                accent: 0xff9d4126,
                accent_bright: 0xff88351f,
            }
        } else {
            LIGHT
        };
    }
    match theme {
        "sage" => Raw {
            surfaces: [0xff131817, 0xff181d1b, 0xff212725, 0xff2a3330, 0xff363f3b],
            sidebar: 0xff101413,
            selected: 0xff203e39,
            foreground: 0xffe8efeb,
            muted: 0xffb1beb8,
            extra_muted: 0xff9caba4,
            border: 0xff303b37,
            border_accent: 0xff444f4b,
            accent: 0xff71dac6,
            accent_bright: 0xff9debd9,
        },
        "zinc" => Raw {
            surfaces: [0xff18181b, 0xff1f1f22, 0xff27272a, 0xff303034, 0xff3f3f46],
            sidebar: 0xff131316,
            selected: 0xff37373e,
            foreground: 0xfff4f4f5,
            muted: 0xffbabac3,
            extra_muted: 0xffa1a1aa,
            border: 0xff323237,
            border_accent: 0xff45454d,
            accent: 0xffe4e4e7,
            accent_bright: 0xfffafafa,
        },
        "midnight" => Raw {
            surfaces: [0xff101421, 0xff171c2b, 0xff1f2538, 0xff292f45, 0xff363e55],
            sidebar: 0xff0b101c,
            selected: 0xff2e355b,
            muted: 0xffb8bfd8,
            extra_muted: 0xffa3abc5,
            border: 0xff303850,
            border_accent: 0xff434c67,
            accent: 0xffb8a6ff,
            accent_bright: 0xffd0c5ff,
            ..DARK
        },
        "claude" => Raw {
            surfaces: [0xff1b1917, 0xff211f1d, 0xff282624, 0xff34312e, 0xff423d39],
            sidebar: 0xff151412,
            selected: 0xff493229,
            foreground: 0xfff1ede7,
            muted: 0xffc0b8ae,
            extra_muted: 0xffada49a,
            border: 0xff3a3632,
            border_accent: 0xff504942,
            accent: 0xfff39b79,
            accent_bright: 0xffffbda3,
        },
        "ghostty" => Raw {
            surfaces: [0xff21252d, 0xff282c34, 0xff2c303a, 0xff343946, 0xff414756],
            sidebar: 0xff1a1e26,
            selected: 0xff2d3b53,
            muted: 0xffc4cad7,
            extra_muted: 0xffaab3c6,
            border: 0xff3b414e,
            border_accent: 0xff505869,
            accent: 0xff8ccafa,
            accent_bright: 0xffb4d9ff,
            ..DARK
        },
        "pureBlack" => Raw {
            surfaces: [0xff000000, 0xff090a0b, 0xff151617, 0xff202124, 0xff303237],
            sidebar: 0xff000000,
            selected: 0xff17352e,
            foreground: 0xfff4f5f5,
            border: 0xff282b2c,
            border_accent: 0xff353939,
            accent: 0xff88deb4,
            accent_bright: 0xffa5efcd,
            ..DARK
        },
        _ => DARK,
    }
}

/// Original THEME_OPTIONS literals: stored names to the built-in palette key.
pub(crate) fn palette_name(theme: &str) -> &str {
    match theme {
        "dark-zinc" => "zinc",
        "dark-midnight" => "midnight",
        "dark-claude" => "claude",
        "dark-ghostty" => "ghostty",
        "dark-pure-black" => "pureBlack",
        other => other,
    }
}

/// Flutter `AppPreferences.themeMode`: `Some(true)` dark, `Some(false)` light, `None` system.
pub fn theme_mode(preferences: &Value) -> Option<bool> {
    let value = preferences
        .get("theme")
        .or_else(|| preferences.get("themeMode"))
        .and_then(Value::as_str)?;
    if value == "dark"
        || value.starts_with("dark-")
        || matches!(
            value,
            "sage" | "zinc" | "midnight" | "claude" | "ghostty" | "pureBlack"
        )
    {
        return Some(true);
    }
    if value == "light" || value.starts_with("light-") {
        return Some(false);
    }
    None
}

/// WCAG 2.x relative luminance of an opaque colour.
pub fn luminance(color: Vec4) -> f32 {
    fn channel(c: f32) -> f32 {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(color.x) + 0.7152 * channel(color.y) + 0.0722 * channel(color.z)
}

/// WCAG 2.x contrast ratio between two opaque colours (1.0..=21.0).
pub fn contrast(a: Vec4, b: Vec4) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// `psessTheme(brightness:, preferences:)` colours.
pub fn palette_for(preferences: &Value, dark: bool) -> Palette {
    let name = preferences
        .get("theme")
        .or_else(|| preferences.get("themeMode"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    named_palette(palette_name(name), dark)
}

pub(crate) fn named_palette(name: &str, dark: bool) -> Palette {
    let raw = raw_palette(name, dark);
    let foreground = argb(raw.foreground);
    let accent = argb(raw.accent);
    let surface0 = argb(raw.surfaces[0]);
    let surface1 = argb(raw.surfaces[1]);
    let surface2 = argb(raw.surfaces[2]);
    let surface3 = argb(raw.surfaces[3]);
    let surface4 = argb(raw.surfaces[4]);
    Palette {
        is_dark: dark,
        surface0,
        surface1,
        surface2,
        surface3,
        surface4,
        sidebar: argb(raw.sidebar),
        sidebar_hover: if dark {
            argb(0x0fffffff)
        } else {
            argb(0x0a000000)
        },
        selected: argb(raw.selected),
        muted: argb(raw.muted),
        extra_muted: argb(raw.extra_muted),
        accent,
        accent_bright: argb(raw.accent_bright),
        added: argb(if dark { 0xff7cdbab } else { 0xff116343 }),
        removed: argb(if dark { 0xffff9395 } else { 0xffaf2436 }),
        success: argb(if dark { 0xff73d9ab } else { 0xff106447 }),
        danger: argb(if dark { 0xffff979d } else { 0xffac283a }),
        warning: argb(if dark { 0xfff3bd69 } else { 0xff845209 }),
        running: argb(if dark { 0xff7bc6ff } else { 0xff135f9c }),
        border: argb(raw.border),
        border_accent: argb(raw.border_accent),
        foreground,
        primary: foreground,
        on_primary: surface0,
        on_tertiary: if dark { surface0 } else { argb(0xffffffff) },
        destructive: argb(if dark { 0xffb53243 } else { 0xffaa2437 }),
        interaction_highlight: if dark {
            argb(0x14ffffff)
        } else {
            argb(0x0f000000)
        },
        field_error: argb(if dark { 0xffffa5ab } else { 0xffa32033 }),
        scrim: argb(0x73000000),
        merged: argb(if dark { 0xffc4a7ff } else { 0xff713ab5 }),
        background: if dark { surface1 } else { surface0 },
        dialog: if dark { surface2 } else { surface0 },
    }
}

fn clamp_pref(preferences: &Value, key: &str, fallback: f64, min: f64, max: f64) -> f64 {
    match preferences.get(key).and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v.clamp(min, max),
        _ => fallback,
    }
}

/// `psessTheme` typography (mobile defaults 15/16).
pub fn typography_for(preferences: &Value, mobile: bool) -> Typography {
    typography_with_text_scale(
        preferences,
        mobile,
        psess_gui_platform::appearance::TextScale::default(),
    )
}

fn typography_with_text_scale(
    preferences: &Value,
    mobile: bool,
    system_text_scale: psess_gui_platform::appearance::TextScale,
) -> Typography {
    let ui_base = clamp_pref(
        preferences,
        "uiBaseFontSize",
        if mobile { 15.0 } else { 14.0 },
        10.0,
        21.0,
    );
    Typography {
        ui_base_font_size: system_text_scale.logical_size(ui_base),
        content_font_size: system_text_scale.logical_size(clamp_pref(
            preferences,
            "contentFontSize",
            if mobile { 16.0 } else { 15.0 },
            10.0,
            21.0,
        )),
        code_font_size: system_text_scale.logical_size(clamp_pref(
            preferences,
            "codeFontSize",
            12.0,
            9.0,
            22.0,
        )),
        content_max_width: clamp_pref(preferences, "contentMaxWidth", 820.0, 600.0, 4000.0),
        mobile,
        authored_ui_base_font_size: ui_base,
        system_text_scale,
    }
}

/// Android and iOS builds use the compact control geometry everywhere.
pub const MOBILE: bool = cfg!(any(target_os = "android", target_os = "ios"));

struct Current {
    palette: Palette,
    typography: Typography,
    epoch: u64,
}

thread_local! {
    static CURRENT: RefCell<Current> = RefCell::new(Current {
        palette: palette_for(&Value::Null, true),
        typography: typography_for(&Value::Null, MOBILE),
        epoch: 1,
    });
}

/// Shell entry point: recomputes the palette and typography; returns whether anything changed.
pub fn update(preferences: &Value, system_dark: bool) -> bool {
    update_with_text_scale(
        preferences,
        system_dark,
        psess_gui_platform::appearance::system_text_scale(),
    )
}

fn update_with_text_scale(
    preferences: &Value,
    system_dark: bool,
    text_scale: psess_gui_platform::appearance::TextScale,
) -> bool {
    let dark = theme_mode(preferences).unwrap_or(system_dark);
    let palette = palette_for(preferences, dark);
    let typography = typography_with_text_scale(preferences, MOBILE, text_scale);
    // Stock Makepad scrollbar DSL colors are dark-only. Keep every desktop
    // scrollbar (including nested PortalLists) on the same runtime palette.
    makepad_widgets::scroll_bar::set_desktop_scroll_bar_color(palette.foreground);
    CURRENT.with(|current| {
        let mut current = current.borrow_mut();
        if current.palette == palette && current.typography == typography {
            return false;
        }
        current.palette = palette;
        current.typography = typography;
        current.epoch += 1;
        true
    })
}

pub fn current_palette() -> Palette {
    CURRENT.with(|current| current.borrow().palette)
}

pub fn current_typography() -> Typography {
    CURRENT.with(|current| current.borrow().typography)
}

/// The palette of the UI being dispatched (one palette per process).
pub fn palette(_ui: &UiContext) -> Palette {
    current_palette()
}

pub fn typography(_ui: &UiContext) -> Typography {
    current_typography()
}

pub fn epoch() -> u64 {
    CURRENT.with(|current| current.borrow().epoch)
}

/// Invalidates epoch-keyed caches (layout keys, measured fields) without a palette/typography
/// change, e.g. after fonts are redefined.
pub fn bump_epoch() {
    CURRENT.with(|current| current.borrow_mut().epoch += 1);
}

/// Runs `apply` (typically `widget.apply_over(cx, live!{…})`) once per theme change.
pub fn apply_if_changed(seen_epoch: &mut u64, apply: impl FnOnce(&Palette, &Typography)) {
    let now = epoch();
    if *seen_epoch != now {
        *seen_epoch = now;
        apply(&current_palette(), &current_typography());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use psess_gui_platform::appearance::TextScale;
    use serde_json::json;

    fn enlarged_text() -> TextScale {
        TextScale::from_dp([0.0, 16.0, 20.0, 24.0, 28.0, 34.0, 36.0, 40.0, 46.0, 116.0])
    }

    #[test]
    fn system_text_scale_preserves_app_preferences_and_layout_width() {
        let preferences = json!({"uiBaseFontSize": 18, "contentFontSize": 20, "codeFontSize": 10, "contentMaxWidth": 900});
        let normal = typography_with_text_scale(&preferences, true, TextScale::default());
        let enlarged = typography_with_text_scale(&preferences, true, enlarged_text());
        assert_eq!(
            enlarged.ui_size(14.0),
            enlarged_text().logical_size(normal.ui_size(14.0))
        );
        assert_eq!(
            enlarged.ui_size(12.0),
            enlarged_text().logical_size(normal.ui_size(12.0))
        );
        assert_eq!(enlarged.content_font_size, 36.0);
        assert_eq!(enlarged.code_font_size, 20.0);
        assert_eq!(enlarged.content_max_width, normal.content_max_width);
        assert_eq!(Typography::pt(enlarged.content_font_size), 27.0);
        let clamped =
            typography_with_text_scale(&json!({"contentFontSize": 200}), true, enlarged_text());
        assert_eq!(
            clamped.content_font_size,
            enlarged_text().logical_size(21.0)
        );
    }

    #[test]
    fn system_text_scale_invalidates_once_and_restores_metrics() {
        let preferences = json!({"theme": "light", "uiBaseFontSize": 17});
        update_with_text_scale(&preferences, false, TextScale::default());
        let normal = current_typography();
        let original_epoch = epoch();
        let original_height = control_height(ControlSize::Sm);
        assert!(update_with_text_scale(&preferences, false, enlarged_text()));
        assert_eq!(epoch(), original_epoch + 1);
        assert!(control_height(ControlSize::Sm) > original_height);
        assert!(!update_with_text_scale(
            &preferences,
            false,
            enlarged_text()
        ));
        assert_eq!(epoch(), original_epoch + 1);
        assert!(update_with_text_scale(
            &preferences,
            false,
            TextScale::default()
        ));
        assert_eq!(current_typography(), normal);
        assert_eq!(control_height(ControlSize::Sm), original_height);
    }

    /// WCAG minimums for the text and icon tokens on every surface they are drawn on: 4.5:1
    /// for text, 3:1 for icons and focus borders.
    #[test]
    fn every_palette_meets_text_and_icon_contrast() {
        let mut failures = Vec::new();
        for &theme in THEMES {
            let preferences = json!({ "theme": theme });
            let Some(dark) = theme_mode(&preferences) else {
                assert_eq!(theme, "auto");
                continue;
            };
            let p = palette_for(&preferences, dark);
            let backgrounds = [
                ("surface0", p.surface0),
                ("surface1", p.surface1),
                ("surface2", p.surface2),
                ("surface3", p.surface3),
                ("selected", p.selected),
                ("sidebar", p.sidebar),
                ("dialog", p.dialog),
            ];
            let text = [
                ("foreground", p.foreground),
                ("muted", p.muted),
                ("extra_muted", p.extra_muted),
                ("accent", p.accent),
                ("accent_bright", p.accent_bright),
                ("danger", p.danger),
                ("warning", p.warning),
                ("success", p.success),
                ("field_error", p.field_error),
                ("removed", p.removed),
                ("added", p.added),
                ("running", p.running),
                ("merged", p.merged),
            ];
            for (bg_name, bg) in backgrounds {
                for (name, color) in text {
                    let ratio = contrast(color, bg);
                    if ratio < 4.5 {
                        failures.push(format!("{theme}: {name} on {bg_name} = {ratio:.2}"));
                    }
                }
            }
            for (name, fg, bg, min) in [
                ("on_tertiary on accent", p.on_tertiary, p.accent, 4.5),
                ("white on destructive", argb(0xffffffff), p.destructive, 4.5),
                ("on_primary on primary", p.on_primary, p.primary, 4.5),
                ("focus border (muted) on surface2", p.muted, p.surface2, 3.0),
            ] {
                let ratio = contrast(fg, bg);
                if ratio < min {
                    failures.push(format!("{theme}: {name} = {ratio:.2}"));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "contrast below WCAG minimums:\n{}",
            failures.join("\n")
        );
    }
}
