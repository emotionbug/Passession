use {
    crate::{
        makepad_derive_widget::*,
        makepad_draw::{
            text::{
                geom::Point,
                selection::{
                    Cursor,
                    CursorPosition,
                    Selection
                },
                layouter::LaidoutText,
            },
            *
        },
        motion::{CaretStyle, Motion, StyleFamily},
        scroll_bars::TouchScroll,
        widget::*,
    },
    std::rc::Rc,
    unicode_segmentation::{GraphemeCursor, UnicodeSegmentation},
};
use crate::makepad_draw::event::{DigitId, TouchState};


live_design! {
    link widgets;

    use link::theme::*;
    use makepad_draw::shader::std::*;
    // Explicit import retains the lazily constructed handle shader in the
    // expanded dependency graph; wildcard imports only retain used identifiers.
    use crate::text_selection_handles::DrawTextSelectionHandle;

    pub TextInputBase = {{TextInput}} {}
    
    pub TextInput = <TextInputBase> {
        width: Fill, height: Fit,
        padding: <THEME_MSPACE_1> { left: (THEME_SPACE_2), right: (THEME_SPACE_2) }
        margin: <THEME_MSPACE_V_1> {}
        flow: RightWrap,
        is_password: false,
        is_read_only: false,
        is_numeric_only: false
        empty_text: "Your text here",
        
        draw_bg: {
            instance hover: 0.0
            instance focus: 0.0
            instance down: 0.0
            instance empty: 0.0
            instance disabled: 0.0

            uniform border_radius: (THEME_CORNER_RADIUS)
            uniform border_size: (THEME_BEVELING)

            uniform color_dither: 1.0

            color: (THEME_COLOR_INSET)
            uniform color_hover: (THEME_COLOR_INSET_HOVER)
            uniform color_focus: (THEME_COLOR_INSET_FOCUS)
            uniform color_down: (THEME_COLOR_INSET_DOWN)
            uniform color_empty: (THEME_COLOR_INSET_EMPTY)
            uniform color_disabled: (THEME_COLOR_INSET_DISABLED)

            uniform border_color_1: (THEME_COLOR_BEVEL_INSET_2)
            uniform border_color_1_hover: (THEME_COLOR_BEVEL_INSET_2_HOVER)
            uniform border_color_1_focus: (THEME_COLOR_BEVEL_INSET_2_FOCUS)
            uniform border_color_1_down: (THEME_COLOR_BEVEL_INSET_2_DOWN)
            uniform border_color_1_empty: (THEME_COLOR_BEVEL_INSET_2_EMPTY)
            uniform border_color_1_disabled: (THEME_COLOR_BEVEL_INSET_2_DISABLED)

            uniform border_color_2: (THEME_COLOR_BEVEL_INSET_1)
            uniform border_color_2_hover: (THEME_COLOR_BEVEL_INSET_1_HOVER)
            uniform border_color_2_focus: (THEME_COLOR_BEVEL_INSET_1_FOCUS)
            uniform border_color_2_down: (THEME_COLOR_BEVEL_INSET_1_DOWN)
            uniform border_color_2_empty: (THEME_COLOR_BEVEL_INSET_1_EMPTY)
            uniform border_color_2_disabled: (THEME_COLOR_BEVEL_INSET_1_DISABLED)

            fn pixel(self) -> vec4 {
                let sdf = Sdf2d::viewport(self.pos * self.rect_size);
                let dither = Math::random_2d(self.pos.xy) * 0.04 * self.color_dither;
                
                let border_sz_uv = vec2(
                    self.border_size / self.rect_size.x,
                    self.border_size / self.rect_size.y
                )

                let scale_factor_border = vec2(
                    self.rect_size.x / self.rect_size.x,
                    self.rect_size.y / self.rect_size.y
                );

                let gradient_border = vec2(
                    self.pos.x * scale_factor_border.x + dither,
                    self.pos.y * scale_factor_border.y + dither
                )

                let sz_inner_px = vec2(
                    self.rect_size.x - self.border_size * 2.,
                    self.rect_size.y - self.border_size * 2.
                );

                let scale_factor_fill = vec2(
                    self.rect_size.x / sz_inner_px.x,
                    self.rect_size.y / sz_inner_px.y
                );

                let gradient_fill = vec2(
                    self.pos.x * scale_factor_fill.x - border_sz_uv.x * 2. + dither,
                    self.pos.y * scale_factor_fill.y - border_sz_uv.y * 2. + dither
                )

                sdf.box(
                    self.border_size,
                    self.border_size,
                    self.rect_size.x - self.border_size * 2.,
                    self.rect_size.y - self.border_size * 2.,
                    self.border_radius
                )

                sdf.fill_keep(
                    mix(
                        mix(
                            mix(
                                mix(
                                    self.color,
                                    self.color_empty,
                                    self.empty
                                ),
                                self.color_focus,
                                self.focus
                            ),
                            mix(
                                self.color_hover,
                                self.color_down,
                                self.down
                            ),
                            self.hover
                        ),
                        self.color_disabled,
                        self.disabled
                    )
                );

                sdf.stroke(
                    mix(
                        mix(
                            mix(
                                mix(
                                    mix(self.border_color_1, self.border_color_2, gradient_border.y),
                                    mix(self.border_color_1_empty, self.border_color_2_empty, gradient_border.y),
                                    self.empty
                                ),
                                mix(self.border_color_1_focus, self.border_color_2_focus, gradient_border.y),
                                self.focus
                            ),
                            mix(
                                mix(self.border_color_1_hover, self.border_color_2_hover, gradient_border.y),
                                mix(self.border_color_1_down, self.border_color_2_down, gradient_border.y),
                                self.down
                            ),
                            self.hover
                        ),
                        mix(self.border_color_1_disabled, self.border_color_2_disabled, gradient_border.y),
                        self.disabled
                    ),
                    self.border_size
                );

                
                return sdf.result;
            }
        }

        draw_text: {
            instance hover: 0.0
            instance focus: 0.0
            instance down: 0.0
            instance empty: 0.0
            instance disabled: 0.0

            color: (THEME_COLOR_TEXT)
            uniform color_hover: (THEME_COLOR_TEXT_HOVER)
            uniform color_focus: (THEME_COLOR_TEXT_FOCUS)
            uniform color_down: (THEME_COLOR_TEXT_DOWN)
            uniform color_disabled: (THEME_COLOR_TEXT_DISABLED)
            uniform color_empty: (THEME_COLOR_TEXT_PLACEHOLDER)
            uniform color_empty_hover: (THEME_COLOR_TEXT_PLACEHOLDER_HOVER)
            uniform color_empty_focus: (THEME_COLOR_TEXT_FOCUS)

            text_style: <THEME_FONT_REGULAR> {
                line_spacing: (THEME_FONT_WDGT_LINE_SPACING),
                font_size: (THEME_FONT_SIZE_P)
            }

            fn get_color(self) -> vec4 {
                return
                    mix( 
                        mix(
                            mix(
                                mix(
                                    self.color,
                                    mix(
                                        self.color_hover,
                                        self.color_down,
                                        self.down
                                    ),
                                    self.hover
                                ),
                                self.color_empty,
                                self.empty
                            ),
                            self.color_focus,
                            self.focus
                        ),
                        self.color_disabled,
                        self.disabled
                    )
            }
        }

        draw_selection: {
            instance hover: 0.0
            instance focus: 0.0
            instance down: 0.0
            instance empty: 0.0
            instance disabled: 0.0

            uniform border_radius: (THEME_TEXTSELECTION_CORNER_RADIUS)

            uniform color: (THEME_COLOR_SELECTION)
            uniform color_hover: (THEME_COLOR_SELECTION_HOVER)
            uniform color_focus: (THEME_COLOR_SELECTION_FOCUS)
            uniform color_down: (THEME_COLOR_SELECTION_DOWN)
            uniform color_empty: (THEME_COLOR_SELECTION_EMPTY)
            uniform color_disabled: (THEME_COLOR_SELECTION_DISABLED)

            fn pixel(self) -> vec4 {
                let sdf = Sdf2d::viewport(self.pos * self.rect_size);
                sdf.box(
                    0.0,
                    0.0,
                    self.rect_size.x,
                    self.rect_size.y,
                    self.border_radius
                );
                sdf.fill(
                    mix(
                        mix(
                            mix(
                                mix(
                                    self.color,
                                    self.color_empty,
                                    self.empty
                                ),
                                self.color_focus,
                                self.focus
                            ),
                            mix(
                                self.color_hover,
                                self.color_down,
                                self.down
                            ),
                            self.hover
                        ),
                        self.color_disabled,
                        self.disabled
                    )
                );
                return sdf.result;
            }
        }

        draw_cursor: {
            instance focus: 0.0
            instance down: 0.0
            instance empty: 0.0
            instance disabled: 0.0
            instance blink: 0.0
            
            uniform border_radius: 0.5

            uniform color: (THEME_COLOR_TEXT_CURSOR)

            // A solid bar; `draw_cursor` places it on whole device pixels. The antialiased
            // `Sdf2d::box` left a 2px caret at about a third of its colour on 1x displays,
            // split unevenly over the pixel columns it straddled.
            fn pixel(self) -> vec4 {
                let color = mix(THEME_COLOR_U_HIDDEN, self.color, (1.0-self.blink) * self.focus);
                return vec4(color.rgb * color.a, color.a);
            }
        }

        animator: {
            empty = {
                default: off,
                off = {
                    from: {all: Forward {duration: 0.}}
                    apply: {
                        draw_bg: {empty: 0.0}
                        draw_text: {empty: 0.0}
                        draw_selection: {empty: 0.0}
                        draw_cursor: {empty: 0.0}
                    }
                }
                on = {
                    from: {all: Forward {duration: 0.2}}
                    apply: {
                        draw_bg: {empty: 1.0}
                        draw_text: {empty: 1.0}
                        draw_selection: {empty: 1.0}
                        draw_cursor: {empty: 1.0}
                    }
                }
            }
            hover = {
                default: off,
                off = {
                    from: {all: Forward {duration: 0.1}}
                    apply: {
                        draw_bg: {down: 0.0, hover: 0.0}
                        draw_text: {down: 0.0, hover: 0.0}
                    }
                }
                
                on = {
                    from: {
                        all: Forward {duration: 0.1}
                        down: Forward {duration: 0.01}
                    }
                    apply: {
                        draw_bg: {down: 0.0, hover: [{time: 0.0, value: 1.0}],}
                        draw_text: {down: 0.0, hover: [{time: 0.0, value: 1.0}],}
                    }
                }
                
                down = {
                    from: {all: Forward {duration: 0.2}}
                    apply: {
                        draw_bg: {down: [{time: 0.0, value: 1.0}], hover: 1.0,}
                        draw_text: {down: [{time: 0.0, value: 1.0}], hover: 1.0,}
                    }
                }
            }
            disabled = {
                default: off,
                off = {
                    from: {all: Forward {duration: 0.}}
                    apply: {
                        draw_bg: {disabled: 0.0}
                        draw_text: {disabled: 0.0}
                        draw_selection: {disabled: 0.0}
                        draw_cursor: {disabled: 0.0}
                    }
                }
                on = {
                    from: {all: Forward {duration: 0.2}}
                    apply: {
                        draw_bg: {disabled: 1.0}
                        draw_text: {disabled: 1.0}
                        draw_selection: {disabled: 1.0}
                        draw_cursor: {disabled: 1.0}
                    }
                }
            }
            hover = {
                default: off,
                off = {
                    from: {all: Forward {duration: 0.1}}
                    apply: {
                        draw_bg: {down: 0.0, hover: 0.0}
                        draw_text: {down: 0.0, hover: 0.0}
                    }
                }
                
                on = {
                    from: {
                        all: Forward {duration: 0.1}
                        down: Forward {duration: 0.01}
                    }
                    apply: {
                        draw_bg: {down: 0.0, hover: [{time: 0.0, value: 1.0}],}
                        draw_text: {down: 0.0, hover: [{time: 0.0, value: 1.0}],}
                    }
                }
                
                down = {
                    from: {all: Forward {duration: 0.2}}
                    apply: {
                        draw_bg: {down: [{time: 0.0, value: 1.0}], hover: 1.0,}
                        draw_text: {down: [{time: 0.0, value: 1.0}], hover: 1.0,}
                    }
                }
            }
            focus = {
                default: off
                off = {
                    from: {
                        all: Forward { duration: 0.25 }
                    }
                    apply: {
                        draw_bg: { focus: 0.0 }
                        draw_text: { focus: 0.0 },
                        draw_cursor: { focus: 0.0 },
                        draw_selection: { focus: 0.0 }
                    }
                }
                on = {
                    from: { all: Snap }
                    apply: {
                        draw_bg: { focus: 1.0 }
                        draw_text: { focus: 1.0 }
                        draw_cursor: { focus: 1.0 },
                        draw_selection: { focus: 1.0 }
                    }
                }
            }
        }
    }

    pub TextInputFlat = <TextInput> {
        draw_bg: {
            border_color_1: (THEME_COLOR_BEVEL)
            border_color_1_hover: (THEME_COLOR_BEVEL_HOVER)
            border_color_1_focus: (THEME_COLOR_BEVEL_FOCUS)
            border_color_1_down: (THEME_COLOR_BEVEL_DOWN)
            border_color_1_empty: (THEME_COLOR_BEVEL_EMPTY)
            border_color_1_disabled: (THEME_COLOR_BEVEL_DISABLED)

            border_color_2: (THEME_COLOR_BEVEL)
            border_color_2_hover: (THEME_COLOR_BEVEL_HOVER)
            border_color_2_focus: (THEME_COLOR_BEVEL_FOCUS)
            border_color_2_down: (THEME_COLOR_BEVEL_DOWN)
            border_color_2_empty: (THEME_COLOR_BEVEL_EMPTY)
            border_color_2_disabled: (THEME_COLOR_BEVEL_DISABLED)
        }
    }

    pub TextInputFlatter = <TextInputFlat> { draw_bg: { border_size: 0. } }

    pub TextInputGradientX = <TextInput> {
        draw_bg: {
            instance hover: 0.0
            instance focus: 0.0
            instance down: 0.0
            instance disabled: 0.0
            instance empty: 0.0

            uniform border_radius: (THEME_CORNER_RADIUS)
            uniform border_size: (THEME_BEVELING)

            uniform color_dither: 1.0

            uniform color_1: (THEME_COLOR_INSET_1)
            uniform color_1_hover: (THEME_COLOR_INSET_1_HOVER)
            uniform color_1_focus: (THEME_COLOR_INSET_1_FOCUS)
            uniform color_1_down: (THEME_COLOR_INSET_1_DOWN)
            uniform color_1_empty: (THEME_COLOR_INSET_1_EMPTY)
            uniform color_1_disabled: (THEME_COLOR_INSET_1_DISABLED)

            uniform color_2: (THEME_COLOR_INSET_2)
            uniform color_2_hover: (THEME_COLOR_INSET_2_HOVER)
            uniform color_2_focus: (THEME_COLOR_INSET_2_FOCUS)
            uniform color_2_down: (THEME_COLOR_INSET_2_DOWN)
            uniform color_2_empty: (THEME_COLOR_INSET_2_EMPTY)
            uniform color_2_disabled: (THEME_COLOR_INSET_2_DISABLED)

            uniform border_color_1: (THEME_COLOR_BEVEL_INSET_2)
            uniform border_color_1_hover: (THEME_COLOR_BEVEL_INSET_2_HOVER)
            uniform border_color_1_focus: (THEME_COLOR_BEVEL_INSET_2_FOCUS)
            uniform border_color_1_down: (THEME_COLOR_BEVEL_INSET_2_DOWN)
            uniform border_color_1_empty: (THEME_COLOR_BEVEL_INSET_2_EMPTY)
            uniform border_color_1_disabled: (THEME_COLOR_BEVEL_INSET_2_DISABLED)

            uniform border_color_2: (THEME_COLOR_BEVEL_INSET_1)
            uniform border_color_2_hover: (THEME_COLOR_BEVEL_INSET_1_HOVER)
            uniform border_color_2_focus: (THEME_COLOR_BEVEL_INSET_1_FOCUS)
            uniform border_color_2_down: (THEME_COLOR_BEVEL_INSET_1_DOWN)
            uniform border_color_2_empty: (THEME_COLOR_BEVEL_INSET_1_EMPTY)
            uniform border_color_2_disabled: (THEME_COLOR_BEVEL_INSET_1_DISABLED)

            fn pixel(self) -> vec4 {
                let sdf = Sdf2d::viewport(self.pos * self.rect_size);
                let dither = Math::random_2d(self.pos.xy) * 0.04 * self.color_dither;

                let border_sz_uv = vec2(
                    self.border_size / self.rect_size.x,
                    self.border_size / self.rect_size.y
                )

                let scale_factor_border = vec2(
                    self.rect_size.x / self.rect_size.x,
                    self.rect_size.y / self.rect_size.y
                );

                let gradient_border = vec2(
                    self.pos.x * scale_factor_border.x + dither,
                    self.pos.y * scale_factor_border.y + dither
                )

                let sz_inner_px = vec2(
                    self.rect_size.x - self.border_size * 2.,
                    self.rect_size.y - self.border_size * 2.
                );

                let scale_factor_fill = vec2(
                    self.rect_size.x / sz_inner_px.x,
                    self.rect_size.y / sz_inner_px.y
                );

                let gradient_fill = vec2(
                    self.pos.x * scale_factor_fill.x - border_sz_uv.x * 2. + dither,
                    self.pos.y * scale_factor_fill.y - border_sz_uv.y * 2. + dither
                )
                
                sdf.box(
                    self.border_size,
                    self.border_size,
                    self.rect_size.x - self.border_size * 2.,
                    self.rect_size.y - self.border_size * 2.,
                    self.border_radius
                )

                sdf.fill_keep(
                    mix(
                        mix(
                            mix(
                                mix(
                                    mix(self.color_1, self.color_2, gradient_fill.x),
                                    mix(self.color_1_empty, self.color_2_empty, gradient_fill.x),
                                    self.empty
                                ),
                                mix(self.color_1_focus, self.color_2_focus, gradient_fill.x),
                                self.focus
                            ),
                            mix(
                                mix(self.color_1_hover, self.color_2_hover, gradient_fill.x),
                                mix(self.color_1_down, self.color_2_down, gradient_fill.x),
                                self.down
                            ),
                            self.hover
                        ),
                        mix(self.color_1_disabled, self.color_2_disabled, gradient_fill.x),
                        self.disabled
                    )
                );

                sdf.stroke(
                    mix(
                        mix(
                            mix(
                                mix(
                                    mix(self.border_color_1, self.border_color_2, gradient_border.y),
                                    mix(self.border_color_1_empty, self.border_color_2_empty, gradient_border.y),
                                    self.empty
                                ),
                                mix(self.border_color_1_focus, self.border_color_2_focus, gradient_border.y),
                                self.focus
                            ),
                            mix(
                                mix(self.border_color_1_hover, self.border_color_2_hover, gradient_border.y),
                                mix(self.border_color_1_down, self.border_color_2_down, gradient_border.y),
                                self.down
                            ),
                            self.hover
                        ),
                        mix(self.border_color_1_disabled, self.border_color_2_disabled, gradient_border.y),
                        self.disabled
                    ),
                    self.border_size
                );
                
                return sdf.result
            }
        }

        draw_selection: {
            instance hover: 0.0
            instance focus: 0.0
            instance down: 0.0
            instance disabled: 0.0
            instance empty: 0.0

            uniform border_radius: (THEME_TEXTSELECTION_CORNER_RADIUS)

            uniform color_1: (THEME_COLOR_SELECTION)
            uniform color_1_hover: (THEME_COLOR_SELECTION_HOVER)
            uniform color_1_focus: (THEME_COLOR_SELECTION_FOCUS)
            uniform color_1_down: (THEME_COLOR_SELECTION_DOWN)
            uniform color_1_empty: (THEME_COLOR_SELECTION_EMPTY)
            uniform color_1_disabled: (THEME_COLOR_SELECTION_DISABLED)

            uniform color_2: (THEME_COLOR_SELECTION)
            uniform color_2_hover: (THEME_COLOR_SELECTION_HOVER)
            uniform color_2_focus: (THEME_COLOR_SELECTION_FOCUS)
            uniform color_2_down: (THEME_COLOR_SELECTION_DOWN)
            uniform color_2_empty: (THEME_COLOR_SELECTION_EMPTY)
            uniform color_2_disabled: (THEME_COLOR_SELECTION_DISABLED)

            fn pixel(self) -> vec4 {
                let sdf = Sdf2d::viewport(self.pos * self.rect_size);

                sdf.box(
                    0.0,
                    0.0,
                    self.rect_size.x,
                    self.rect_size.y,
                    self.border_radius
                )

                sdf.fill(
                    mix(
                        mix(
                            mix(
                                mix(
                                    mix(self.color_1, self.color_2, self.pos.x),
                                    mix(self.color_1_empty, self.color_2_empty, self.pos.x),
                                    self.empty
                                ),
                                mix(self.color_1_focus, self.color_2_focus, self.pos.x),
                                self.focus
                            ),
                            mix(
                                mix(self.color_1_hover, self.color_2_hover, self.pos.x),
                                mix(self.color_1_down, self.color_2_down, self.pos.x),
                                self.down
                            ),
                            self.hover
                        ),
                        mix(self.color_1_disabled, self.color_2_disabled, self.pos.x),
                        self.disabled
                    )
                );

                return sdf.result
            }
        }
    }
        

    pub TextInputGradientY = <TextInputGradientX> {
        draw_bg: {
            fn pixel(self) -> vec4 {
                let sdf = Sdf2d::viewport(self.pos * self.rect_size);
                let dither = Math::random_2d(self.pos.xy) * 0.04 * self.color_dither;

                let border_sz_uv = vec2(
                    self.border_size / self.rect_size.x,
                    self.border_size / self.rect_size.y
                )

                let scale_factor_border = vec2(
                    self.rect_size.x / self.rect_size.x,
                    self.rect_size.y / self.rect_size.y
                );

                let gradient_border = vec2(
                    self.pos.x * scale_factor_border.x + dither,
                    self.pos.y * scale_factor_border.y + dither
                )

                let sz_inner_px = vec2(
                    self.rect_size.x - self.border_size * 2.,
                    self.rect_size.y - self.border_size * 2.
                );

                let scale_factor_fill = vec2(
                    self.rect_size.x / sz_inner_px.x,
                    self.rect_size.y / sz_inner_px.y
                );

                let gradient_fill = vec2(
                    self.pos.x * scale_factor_fill.x - border_sz_uv.x * 2. + dither,
                    self.pos.y * scale_factor_fill.y - border_sz_uv.y * 2. + dither
                )
                
                sdf.box(
                    self.border_size,
                    self.border_size,
                    self.rect_size.x - self.border_size * 2.,
                    self.rect_size.y - self.border_size * 2.,
                    self.border_radius
                )

                sdf.fill_keep(
                    mix(
                        mix(
                            mix(
                                mix(
                                    mix(self.color_1, self.color_2, gradient_fill.y),
                                    mix(self.color_1_empty, self.color_2_empty, gradient_fill.y),
                                    self.empty
                                ),
                                mix(self.color_1_focus, self.color_2_focus, gradient_fill.y),
                                self.focus
                            ),
                            mix(
                                mix(self.color_1_hover, self.color_2_hover, gradient_fill.y),
                                mix(self.color_1_down, self.color_2_down, gradient_fill.y),
                                self.down
                            ),
                            self.hover
                        ),
                        mix(self.color_1_disabled, self.color_2_disabled, gradient_fill.y),
                        self.disabled
                    )
                );

                sdf.stroke(
                    mix(
                        mix(
                            mix(
                                mix(
                                    mix(self.border_color_1, self.border_color_2, gradient_border.y),
                                    mix(self.border_color_1_empty, self.border_color_2_empty, gradient_border.y),
                                    self.empty
                                ),
                                mix(self.border_color_1_focus, self.border_color_2_focus, gradient_border.y),
                                self.focus
                            ),
                            mix(
                                mix(self.border_color_1_hover, self.border_color_2_hover, gradient_border.y),
                                mix(self.border_color_1_down, self.border_color_2_down, gradient_border.y),
                                self.down
                            ),
                            self.hover
                        ),
                        mix(self.border_color_1_disabled, self.border_color_2_disabled, gradient_border.y),
                        self.disabled
                    ),
                    self.border_size
                );
                
                return sdf.result
            }
        }

        draw_selection: {
            fn pixel(self) -> vec4 {
                let sdf = Sdf2d::viewport(self.pos * self.rect_size);

                sdf.box(
                    0.0,
                    0.0,
                    self.rect_size.x,
                    self.rect_size.y,
                    self.border_radius
                )

                sdf.fill(
                    mix(
                        mix(
                            mix(
                                mix(
                                    mix(self.color_1, self.color_2, self.pos.y),
                                    mix(self.color_1_empty, self.color_2_empty, self.pos.y),
                                    self.empty
                                ),
                                mix(self.color_1_focus, self.color_2_focus, self.pos.y),
                                self.focus
                            ),
                            mix(
                                mix(self.color_1_hover, self.color_2_hover, self.pos.y),
                                mix(self.color_1_down, self.color_2_down, self.pos.y),
                                self.down
                            ),
                            self.hover
                        ),
                        mix(self.color_1_disabled, self.color_2_disabled, self.pos.y),
                        self.disabled
                    )
                );

                return sdf.result
            }
        }
    }
}

#[derive(PartialEq)]
struct TextInputLayoutMetrics {
    font_revision: u64,
    font_family: crate::makepad_draw::shader::draw_text::FontFamily,
    font_size: f32,
    line_spacing: f32,
    font_scale: f32,
    max_width: Option<f32>,
    wrap: bool,
    align_x: f64,
    align_y: f64,
}

#[derive(Live, Widget)]
pub struct TextInput {
    #[animator] animator: Animator,

    #[redraw] #[live] draw_bg: DrawColor,
    #[live] draw_text: DrawText,
    #[live] draw_selection: DrawQuad,
    #[live] draw_cursor: DrawQuad,

    #[layout] layout: Layout,
    #[walk] walk: Walk,
    #[live] label_align: Align,

    #[live] is_password: bool,
    #[live] is_read_only: bool,
    #[live] is_numeric_only: bool,
    /// Explicit editor mode, independent of wrapping, height or current content.
    #[live(false)] is_multiline: bool,
    /// Desktop chat composers submit on Enter; mobile multiline editors always insert.
    #[live(false)] return_key_submits: bool,
    #[live] empty_text: String,
    #[rust] text: String,
    /// Seconds between opacity toggles; omit to use the platform default.
    /// Zero holds the caret visible.
    #[live] blink_speed: Option<f64>,

    #[rust] password_text: String,
    #[rust] laidout_text: Option<Rc<LaidoutText>>,
    #[rust] previous_layout: Option<Rc<LaidoutText>>,
    #[rust] layout_metrics: Option<TextInputLayoutMetrics>,
    #[rust] selection: Selection,
    #[rust] history: History,
    #[rust] blink_timer: Timer,
    #[rust] blink_frame: NextFrame,
    #[rust] blink_motion: Option<Motion>,
    #[rust] blink_hidden: bool,
    #[rust] blink_amount: f32,
    #[rust] blink_suspended: bool,
    #[rust] ime_composing: bool,
    #[rust] touch_selection: Option<DVec2>,
    #[rust] touch_focus: Option<DigitId>,
    #[rust] selection_handles: Option<crate::TextSelectionHandles>,
    #[rust] touch_handles: bool,
    #[rust] text_scroll: DVec2,
    #[rust] text_scroll_max: DVec2,
    #[rust(true)] reveal_cursor: bool,
    #[rust] text_viewport: Option<DVec2>,
    #[rust] touch_scroll: TouchScroll,
}

 impl LiveHook for TextInput{
     fn apply_value_unknown(&mut self, cx: &mut Cx, apply: &mut Apply, index: usize, nodes: &[LiveNode]) -> usize {
        if nodes[index].id == live_id!(text){
            if !apply.from.is_update_from_doc(){
                return self.text.apply(cx, apply, index, nodes)
            }
        }
        else{
            cx.apply_error_no_matching_field(live_error_origin!(), index, nodes);
        }
        nodes.skip_node(index)
     }
     fn after_new_from_doc(&mut self, cx:&mut Cx){
         self.check_text_is_empty(cx);
     }
 }

/// Native editing intent shared by widgets and manually drawn editors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextInputMotion {
    Left, Right, WordLeft, WordRight, NextWord,
    LineStart, LineEnd, DocumentStart, DocumentEnd, Up, Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextInputKeyCommand {
    Move(TextInputMotion),
    Delete(TextInputMotion),
}

impl TextInputKeyCommand {
    pub fn resolve(key: KeyCode, modifiers: KeyModifiers, apple: bool) -> Option<Self> {
        use TextInputMotion::*;
        let KeyModifiers { control, alt, logo, shift } = modifiers;
        // Exact modifiers leave AltGr, window-manager shortcuts and unimplemented
        // paragraph/scroll commands with their owner instead of editing the draft.
        let plain = !control && !alt && !logo;
        let word = if apple { alt && !control && !logo } else { control && !alt && !logo };
        let command = apple && logo && !control && !alt;
        let motion = match key {
            KeyCode::ArrowLeft if plain => Left,
            KeyCode::ArrowRight if plain => Right,
            KeyCode::ArrowLeft if word => WordLeft,
            KeyCode::ArrowRight if word => if apple { WordRight } else { NextWord },
            KeyCode::ArrowLeft if command => LineStart,
            KeyCode::ArrowRight if command => LineEnd,
            KeyCode::ArrowUp if command => DocumentStart,
            KeyCode::ArrowDown if command => DocumentEnd,
            KeyCode::ArrowUp if plain => Up,
            KeyCode::ArrowDown if plain => Down,
            KeyCode::Home if plain => if apple { DocumentStart } else { LineStart },
            KeyCode::End if plain => if apple { DocumentEnd } else { LineEnd },
            KeyCode::Home if !apple && word => DocumentStart,
            KeyCode::End if !apple && word => DocumentEnd,
            KeyCode::Backspace if plain => return Some(Self::Delete(Left)),
            KeyCode::Delete if plain && !shift => return Some(Self::Delete(Right)),
            KeyCode::Backspace if word && !shift => return Some(Self::Delete(WordLeft)),
            KeyCode::Delete if word && !shift => return Some(Self::Delete(WordRight)),
            KeyCode::Backspace if command && !shift => return Some(Self::Delete(LineStart)),
            KeyCode::Delete if command && !shift => return Some(Self::Delete(LineEnd)),
            _ => return None,
        };
        Some(Self::Move(motion))
    }
}

/// Word targets stay on grapheme boundaries and stop at paragraph breaks.
pub fn text_input_word_boundary(text: &str, index: usize, motion: TextInputMotion) -> usize {
    use TextInputMotion::*;
    if motion == WordLeft {
        let start = text[..index].rfind('\n').map_or(0, |at| at + 1);
        if start == index { return prev_grapheme_boundary(text, index); }
        return text[start..index].split_word_bound_indices().rev()
            .find(|(_, word)| !word.chars().all(char::is_whitespace))
            .map_or(start, |(at, _)| start + at);
    }
    let mut end = text[index..].find('\n').map_or(text.len(), |at| index + at);
    if end > index && text.as_bytes()[end - 1] == b'\r' { end -= 1; }
    if index == end { return next_grapheme_boundary(text, index); }
    let mut segments = text[index..end].split_word_bound_indices();
    if motion == NextWord {
        // Ctrl+Right on Windows/Linux lands at the next word's start.
        segments.next();
        segments.find(|(_, word)| !word.chars().all(char::is_whitespace))
            .map_or(end, |(at, _)| index + at)
    } else {
        segments.find(|(_, word)| !word.chars().all(char::is_whitespace))
            .map_or(end, |(at, word)| index + at + word.len())
    }
}

impl TextInput {
    pub fn is_password(&self) -> bool {
        self.is_password
    }

    pub fn set_is_password(&mut self, cx: &mut Cx, is_password: bool) {
        self.is_password = is_password;
        self.laidout_text = None;
        self.previous_layout = None;
        self.draw_bg.redraw(cx);
    }

    pub fn toggle_is_password(&mut self, cx: &mut Cx) {
        self.set_is_password(cx, !self.is_password);
    }

    pub fn is_read_only(&self) -> bool {
        self.is_read_only
    }

    pub fn set_is_read_only(&mut self, cx: &mut Cx, is_read_only: bool) {
        if self.is_read_only != is_read_only {
            self.is_read_only = is_read_only;
            self.stop_blink(cx);
            self.reveal_cursor = true;
            self.laidout_text = None;
            self.previous_layout = None;
            self.draw_bg.redraw(cx);
        }
    }

    pub fn toggle_is_read_only(&mut self, cx: &mut Cx) {
        self.set_is_read_only(cx, !self.is_read_only);
    }

    pub fn is_numeric_only(&self) -> bool {
        self.is_numeric_only
    }

    pub fn set_is_numeric_only(&mut self, cx: &mut Cx, is_numeric_only: bool) {
        self.is_numeric_only = is_numeric_only;
        self.laidout_text = None;
        self.draw_bg.redraw(cx);
    }

    pub fn toggle_is_numeric_only(&mut self, cx: &mut Cx) {
        self.set_is_numeric_only(cx, !self.is_numeric_only);
    }

    pub fn set_is_multiline(&mut self, cx: &mut Cx, is_multiline: bool) {
        if self.is_multiline != is_multiline {
            self.is_multiline = is_multiline;
            self.reveal_cursor = true;
            self.laidout_text = None;
            self.previous_layout = None;
            self.draw_bg.redraw(cx);
        }
    }

    fn handle_return(&mut self, cx: &mut Cx, modifiers: KeyModifiers, mobile: bool, scope: &Scope) {
        let uid = self.widget_uid();
        if self.is_multiline && (modifiers.shift || mobile || !self.return_key_submits) {
            if self.is_read_only {
                return;
            }
            self.create_or_extend_edit_group(EditKind::Other);
            self.apply_edit(cx, Edit {
                start: self.selection.start().index,
                end: self.selection.end().index,
                replace_with: "\n".to_string(),
            });
            self.draw_bg.redraw(cx);
            cx.widget_action(uid, &scope.path, TextInputAction::Changed(self.text.clone()));
        } else {
            // A multiline desktop submit is not a request to close its editor.
            if !self.is_multiline {
                cx.hide_text_ime();
            }
            cx.widget_action(uid, &scope.path, TextInputAction::Returned(self.text.clone(), modifiers));
        }
    }

    pub fn empty_text(&self) -> &str {
        &self.empty_text
    }

    pub fn set_empty_text(&mut self, cx: &mut Cx, empty_text: String) {
        self.empty_text = empty_text;
        if self.text.is_empty() {
            self.draw_bg.redraw(cx);
        }
    }


    pub fn selection(&self) -> Selection {
        self.selection
    }

    pub fn set_selection(&mut self, cx: &mut Cx, selection: Selection) {
        self.touch_focus = None;
        self.selection = selection;
        self.reveal_cursor = true;
        // A programmatic selection can be made during draw. Restart from the
        // next visible event so its timer is routed to the widget.
        self.stop_blink(cx);
        let area = self.draw_bg.area();
        if cx.has_key_focus(area) {
            if self.touch_handles || self.selection.anchor.index != self.selection.cursor.index {
                cx.claim_text_selection(area);
            } else if !cx.text_actions_active(area) {
                cx.clear_text_selection(area);
            }
        }
        self.history.force_new_edit_group();
        self.draw_bg.redraw(cx);
    }

    pub fn cursor(&self) -> Cursor {
        self.selection.cursor
    }

    pub fn set_cursor(&mut self, cx: &mut Cx, cursor: Cursor, keep_selection: bool) {
        self.set_selection(
            cx,
            Selection {
                anchor: if keep_selection {
                    self.selection.anchor
                } else {
                    cursor
                },
                cursor
            }
        );
    }
    
    pub fn selected_text(&self) -> &str {
        &self.text[self.selection.start().index..self.selection.end().index]
    }

    fn text_action_capabilities(&self) -> TextActionCapabilities {
        let selected = self.selection.anchor.index != self.selection.cursor.index;
        TextActionCapabilities {
            copy: selected && !self.is_password,
            cut: selected && !self.is_password && !self.is_read_only,
            paste: !self.is_read_only,
            select_all: !self.text.is_empty(),
        }
    }

    fn open_text_actions(&mut self, cx: &mut Cx) {
        if !cfg!(target_os = "android") { return; }
        let area = self.draw_bg.area();
        // Keep the source area until parent layout finalizes its clip and alignment.
        cx.show_text_actions_for_area(area, area, self.text_action_capabilities());
        self.draw_bg.redraw(cx);
    }

    fn blink_half_period(&self) -> Option<f64> {
        let period = self.blink_speed.unwrap_or_else(|| {
            CaretStyle::resolve(StyleFamily::current())
                .half_period
                .as_secs_f64()
        });
        (period.is_finite() && period > 0.0).then_some(period)
    }

    fn active_blink_period(&self, cx: &Cx) -> Option<f64> {
        let area = self.draw_bg.area();
        if self.is_read_only
            || self.blink_suspended
            || !cx.has_key_focus(area)
            || !area.is_attached(cx)
        {
            return None;
        }
        let size = self.draw_cursor.area().clipped_rect(cx).size;
        if size.x <= 0.0 || size.y <= 0.0 {
            return None;
        }
        self.blink_half_period()
    }

    fn set_blink_amount(&mut self, cx: &mut Cx, amount: f32) {
        if self.blink_amount != amount {
            self.blink_amount = amount;
            self.draw_cursor.apply_over(cx, live! { blink: (amount) });
        }
    }

    fn stop_blink(&mut self, cx: &mut Cx) {
        cx.stop_timer(std::mem::take(&mut self.blink_timer));
        self.blink_frame = NextFrame::default();
        self.blink_motion = None;
        self.blink_hidden = false;
        self.set_blink_amount(cx, 0.0);
    }

    pub fn reset_blink_timer(&mut self, cx: &mut Cx) {
        self.stop_blink(cx);
        if let Some(period) = self.active_blink_period(cx) {
            self.blink_timer = cx.start_timeout(period);
        }
    }

    fn handle_blink(&mut self, cx: &mut Cx, event: &Event) {
        match event {
            Event::Background | Event::Pause | Event::AppLostFocus => {
                self.blink_suspended = true;
                self.stop_blink(cx);
                return;
            }
            Event::Resume | Event::AppGotFocus => {
                self.blink_suspended = false;
                self.reset_blink_timer(cx);
                return;
            }
            _ => {}
        }
        let tick = self.blink_timer.is_event(event).is_some();
        let frame_time = match event {
            Event::NextFrame(frame) if frame.set.contains(&self.blink_frame) => Some(frame.time),
            _ => None,
        };
        if !tick && frame_time.is_none() {
            return;
        }
        if tick {
            self.blink_timer = Timer::default();
        }
        let Some(period) = self.active_blink_period(cx) else {
            self.stop_blink(cx);
            return;
        };
        if tick {
            self.blink_timer = cx.start_timeout(period);
            self.blink_hidden = !self.blink_hidden;
            let target = if self.blink_hidden { 1.0 } else { 0.0 };
            let fade = CaretStyle::resolve(StyleFamily::current()).fade;
            if fade.is_immediate() {
                self.set_blink_amount(cx, target);
            } else {
                self.blink_motion = Some(Motion::new(
                    self.blink_amount as f64,
                    target as f64,
                    0.0,
                    fade,
                ));
                if self.blink_frame.0 == 0 {
                    self.blink_frame = cx.new_next_frame();
                }
            }
        } else if let Some(time) = frame_time {
            self.blink_frame = NextFrame::default();
            if let Some(motion) = &mut self.blink_motion {
                let sample = motion.sample(time);
                self.set_blink_amount(cx, sample.value as f32);
                if sample.settled {
                    self.blink_motion = None;
                } else {
                    self.blink_frame = cx.new_next_frame();
                }
            } else {
                // A returning view asks for one event so its timeout inherits the event owner.
                self.blink_timer = cx.start_timeout(period);
            }
        }
    }

    /// Release a retained editor even when its last draw area is no longer valid.
    /// A newer editor's pending focus and IME ownership are left untouched.
    pub fn release_focus(&mut self, cx: &mut Cx) {
        let released = cx.clear_key_focus_if(self.draw_bg.area());
        self.end_focus(cx, released);
    }

    fn end_focus(&mut self, cx: &mut Cx, hide_ime: bool) {
        self.touch_scroll.reset();
        self.touch_handles = false;
        if let Some(handles) = &mut self.selection_handles { handles.cancel(cx); }
        self.ime_composing = false;
        self.touch_selection = None;
        self.touch_focus = None;
        self.selection.anchor = self.selection.cursor;
        cx.clear_text_selection(self.draw_bg.area());
        self.history.force_new_edit_group();
        cx.clear_text_input(self.draw_bg.area());
        self.animator_cut(cx, id!(focus.off));
        self.stop_blink(cx);
        #[cfg(not(target_os = "android"))]
        if hide_ime {
            cx.hide_text_ime();
        }
        #[cfg(target_os = "android")]
        let _ = hide_ime;
    }

    fn cursor_to_position(&self, cursor: Cursor) -> Result<CursorPosition, ()> {
        let Some(laidout_text) = self.laidout_text.as_ref() else {
            return Err(());
        };
        let position = laidout_text.cursor_to_position(self.cursor_to_password_cursor(cursor));
        Ok(CursorPosition {
            row_index: position.row_index,
            x_in_lpxs: position.x_in_lpxs * self.draw_text.font_scale,
        })
    }

    fn point_in_lpxs_to_cursor(&self, point_in_lpxs: Point<f32>) -> Result<Cursor, ()> {
        let Some(laidout_text) = self.laidout_text.as_ref() else {
            return Err(());
        };
        let cursor = laidout_text.point_in_lpxs_to_cursor(point_in_lpxs / self.draw_text.font_scale);
        Ok(self.password_cursor_to_cursor(cursor))
    }

    fn position_to_cursor(&self, position: CursorPosition) -> Result<Cursor, ()> {
        let Some(laidout_text) = self.laidout_text.as_ref() else {
            return Err(());
        };
        let cursor = laidout_text.position_to_cursor(CursorPosition {
            row_index: position.row_index,
            x_in_lpxs: position.x_in_lpxs / self.draw_text.font_scale,
        });
        Ok(self.password_cursor_to_cursor(cursor))
    }

    fn selection_to_password_selection(&self, selection: Selection) -> Selection {
        Selection {
            cursor: self.cursor_to_password_cursor(selection.cursor),
            anchor: self.cursor_to_password_cursor(selection.anchor),
        }
    }

    fn cursor_to_password_cursor(&self, cursor: Cursor) -> Cursor {
        Cursor {
            index: self.index_to_password_index(cursor.index),
            prefer_next_row: cursor.prefer_next_row,
        }
    }

    fn password_cursor_to_cursor(&self, password_cursor: Cursor) -> Cursor {
        Cursor {
            index: self.password_index_to_index(password_cursor.index),
            prefer_next_row: password_cursor.prefer_next_row,
        }
    }

    fn index_to_password_index(&self, index: usize) -> usize {
        if !self.is_password {
            return index;
        }
        let grapheme_index = self.text[..index].graphemes(true).count();
        self.password_text
            .grapheme_indices(true)
            .nth(grapheme_index).map_or(self.password_text.len(), |(index, _)| index)
    }

    fn password_index_to_index(&self, password_index: usize) -> usize {
        if !self.is_password {
            return password_index;
        }
        let grapheme_index = self.password_text[..password_index].graphemes(true).count();
        self.text
            .grapheme_indices(true)
            .nth(grapheme_index).map_or(self.text.len(), |(index, _)| index)
    }

    fn inner_walk(&self) -> Walk {
        if self.walk.width.is_fit() {
            Walk::fit()
        } else {
            Walk::fill_fit()
        }
    }

    // Selectable read-only paragraphs share TextInput but have no Return key.
    fn single_line_field(&self) -> bool {
        !self.is_multiline && !self.is_read_only
    }

    fn wrap_text(&self) -> bool {
        self.layout.flow == Flow::RightWrap && !self.single_line_field()
    }

    // Preserve programmatic source and byte offsets if a multiline value is
    // temporarily displayed in a single-line field (e.g. before reconfiguration).
    fn display_lines(text: &str, single_line: bool) -> std::borrow::Cow<'_, str> {
        if single_line && text.contains(['\n', '\r']) {
            text.replace(['\n', '\r'], " ").into()
        } else {
            text.into()
        }
    }

    fn layout_text(&mut self, cx: &mut Cx2d) {
        let turtle_rect = cx.turtle().padded_rect();
        let max_width_in_lpxs = if !turtle_rect.size.x.is_nan() {
            Some(turtle_rect.size.x as f32)
        } else {
            None
        };
        self.update_text_layout(cx, max_width_in_lpxs, self.wrap_text());
    }

    fn update_text_layout(&mut self, cx: &mut Cx, max_width_in_lpxs: Option<f32>, wrap: bool) {
        CxDraw::lazy_construct_fonts(cx);
        let font_revision = cx.get_global::<Rc<std::cell::RefCell<crate::makepad_draw::text::fonts::Fonts>>>().borrow().revision();
        let metrics = TextInputLayoutMetrics {
            font_revision,
            font_family: self.draw_text.text_style.font_family.clone(),
            font_size: self.draw_text.text_style.font_size,
            line_spacing: self.draw_text.text_style.line_spacing,
            font_scale: self.draw_text.font_scale,
            max_width: max_width_in_lpxs,
            wrap,
            align_x: self.label_align.x,
            align_y: self.label_align.y,
        };
        if self.layout_metrics.as_ref() != Some(&metrics) {
            self.previous_layout = None;
        } else if self.laidout_text.is_some() {
            return;
        }
        self.layout_metrics = Some(metrics);
        self.rebuild_text_layout(cx, max_width_in_lpxs, wrap);
    }

    // Editing invalidates layout before the next paint. Navigation must resolve
    // the new text with the last viewport instead of using stale rows or dropping keys.
    fn ensure_text_layout(&mut self, cx: &mut Cx) -> Result<(), ()> {
        let metrics = self.layout_metrics.as_ref().ok_or(())?;
        self.update_text_layout(cx, metrics.max_width, self.wrap_text());
        Ok(())
    }

    /// Measures with the editor's font, alignment and wrapping. Width is in
    /// viewport logical pixels; returned layout coordinates precede font_scale.
    pub fn text_layout(&self, cx: &mut Cx, text: &str, width: Option<f32>) -> Rc<LaidoutText> {
        let display = Self::display_lines(text, self.single_line_field());
        self.layout_display_text(cx, &display, width, self.wrap_text())
    }

    /// The current editor layout shared by measurement, navigation and painting.
    /// Refreshes the existing cache without changing text, selection or IME state.
    pub fn retained_text_layout(&mut self, cx: &mut Cx, width: Option<f32>) -> Rc<LaidoutText> {
        self.update_text_layout(cx, width, self.wrap_text());
        self.laidout_text.as_ref().expect("updated text layout").clone()
    }

    pub fn text_ref(&self) -> &str {
        &self.text
    }

    pub fn text_scale(&self) -> f32 {
        self.draw_text.font_scale
    }

    fn layout_display_text(&self, cx: &mut Cx, text: &str, width: Option<f32>, wrap: bool) -> Rc<LaidoutText> {
        // DrawText::layout operates before the draw-time font_scale transform.
        self.draw_text.layout(cx, 0.0, 0.0, width.map(|width| width / self.draw_text.font_scale), wrap, self.label_align, text)
    }

    fn rebuild_text_layout(&mut self, cx: &mut Cx, max_width_in_lpxs: Option<f32>, wrap: bool) {
        let text = if self.is_password {
            self.password_text.clear();
            for grapheme in self.text.graphemes(true) {
                self.password_text.push(if grapheme == "\n" {
                    '\n'
                } else {
                    '•'
                });
            }
            &self.password_text
        } else {
            &self.text
        };
        let display = Self::display_lines(text, self.single_line_field());
        self.laidout_text = Some(self.draw_text.layout_editor(
            cx, &display, max_width_in_lpxs, wrap, self.label_align, self.previous_layout.take(),
        ));
    }

    fn invalidate_edited_layout(&mut self) {
        // More edits can arrive before painting. Preserve just the last
        // measured snapshot, never use its old byte offsets for navigation.
        if let Some(layout) = self.laidout_text.take() {
            self.previous_layout = Some(layout);
        }
        if self.text.is_empty() || self.is_password {
            self.previous_layout = None;
        }
    }

    fn draw_text(&mut self, cx: &mut Cx2d) -> Option<Rect> {
        let inner_walk = self.inner_walk();
        let placeholder = self.text.is_empty().then(|| {
            self.text_layout(cx, &self.empty_text, self.layout_metrics.as_ref().and_then(|metrics| metrics.max_width))
        });
        let size = placeholder.as_ref().or(self.laidout_text.as_ref()).unwrap().size_in_lpxs * self.draw_text.font_scale;
        if placeholder.is_some() {
            self.text_scroll = DVec2::default();
            self.text_scroll_max = DVec2::default();
        } else {
            // Fit editors are scrolled by their parent. Its clip limits paint,
            // not the editor's own scroll extent or the walk's natural height.
            let viewport = cx.turtle().padded_rect();
            let width = if viewport.size.x.is_finite() { viewport.size.x.max(0.0) } else { size.width as f64 };
            let height = if viewport.size.y.is_finite() { viewport.size.y.max(0.0) } else { size.height as f64 };
            let reveal = cx.has_key_focus(self.draw_bg.area())
                && !self.selection_handles.as_ref().is_some_and(|h| h.is_dragging());
            self.update_text_scroll(dvec2(width, height), dvec2(size.width as f64, size.height as f64), reveal);
        }
        let walk_rect = cx.walk_turtle(Walk {
            width: Size::Fixed(cx.turtle().max_width(inner_walk).unwrap_or(size.width as f64)),
            height: Size::Fixed(cx.turtle().max_height(inner_walk).unwrap_or(size.height as f64)),
            ..inner_walk
        });
        let pos = walk_rect.pos - self.text_scroll;
        let clip = cx.turtle_paint_clip();
        self.draw_selection(cx, pos, clip);
        let layout = placeholder.as_ref().or(self.laidout_text.as_ref()).unwrap();
        // All paths retain the complete, aligned text area for hit testing.
        match clip {
            Some(view) if view.size.x <= 0.0 || view.size.y <= 0.0 =>
                self.draw_text.draw_abs_laidout_rows(cx, pos, layout, 0..0),
            Some(view) => self.draw_text.draw_abs_laidout_viewport(cx, pos, layout, view),
            None => self.draw_text.draw_abs_laidout_rows(cx, pos, layout, 0..layout.rows.len()),
        }
        clip
    }

    /// A keyboard resize/reflow reveals the existing cursor without an edit or a
    /// selection reset. Ordinary redraws still respect manual text scrolling.
    fn update_text_scroll(&mut self, viewport: DVec2, content: DVec2, reveal: bool) {
        self.reveal_cursor |= self.text_viewport != Some(viewport);
        self.text_viewport = Some(viewport);
        // Soft wrapping hangs breakable whitespace beyond the viewport. Those
        // advances are selectable source, not horizontal scroll extent: revealing
        // them would shift every wrapped row and clip its first visible glyph.
        let wrap = self.layout_metrics.as_ref().is_some_and(|metrics| metrics.wrap);
        // The caret straddles the end of the last glyph. Include its right
        // half so the trailing device pixel is not clipped when scrolled.
        let end = content.x + self.draw_text.font_scale as f64;
        self.text_scroll_max = dvec2(
            if wrap { 0.0 } else { (end - viewport.x).max(0.0) },
            if self.single_line_field() { 0.0 } else { (content.y - viewport.y).max(0.0) },
        );
        self.text_scroll.x = self.text_scroll.x.clamp(0.0, self.text_scroll_max.x);
        self.text_scroll.y = self.text_scroll.y.clamp(0.0, self.text_scroll_max.y);
        if self.reveal_cursor && reveal {
            let caret = self.caret_rect(self.selection.cursor, DVec2::default());
            if caret.pos.x < self.text_scroll.x { self.text_scroll.x = caret.pos.x.max(0.0); }
            if caret.pos.x + caret.size.x > self.text_scroll.x + viewport.x {
                self.text_scroll.x = (caret.pos.x + caret.size.x - viewport.x).clamp(0.0, self.text_scroll_max.x);
            }
            if caret.pos.y < self.text_scroll.y { self.text_scroll.y = caret.pos.y.max(0.0); }
            if caret.pos.y + caret.size.y > self.text_scroll.y + viewport.y {
                self.text_scroll.y = (caret.pos.y + caret.size.y - viewport.y).clamp(0.0, self.text_scroll_max.y);
            }
        }
        self.reveal_cursor = false;
    }

    fn caret_rect(&self, cursor: Cursor, origin: DVec2) -> Rect {
        let Some(layout) = self.laidout_text.as_ref() else { return Rect::default(); };
        let Ok(position) = self.cursor_to_position(cursor) else { return Rect::default(); };
        let row = &layout.rows[position.row_index];
        Rect {
            pos: origin + dvec2((position.x_in_lpxs - self.draw_text.font_scale) as f64, ((row.origin_in_lpxs.y - row.ascender_in_lpxs) * self.draw_text.font_scale) as f64),
            size: dvec2((2.0 * self.draw_text.font_scale) as f64, ((row.ascender_in_lpxs - row.descender_in_lpxs) * self.draw_text.font_scale) as f64),
        }
    }

    /// Draws the caret and returns its absolute rect.
    fn draw_cursor(&mut self, cx: &mut Cx2d, text_rect: Rect) -> Rect {
        let caret = self.caret_rect(self.selection.cursor, text_rect.pos);
        // Whole device pixels, at least one wide.
        let dpi = cx.current_dpi_factor();
        let snap = |v: f64| (v * dpi).round() / dpi;
        let caret = rect(
            snap(caret.pos.x),
            snap(caret.pos.y),
            snap(caret.size.x).max(1.0 / dpi),
            snap(caret.size.y),
        );
        self.draw_cursor.draw_abs(cx, caret);
        caret
    }

    fn draw_selection(&mut self, cx: &mut Cx2d, origin: DVec2, clip: Option<Rect>) {
        let mut drawing = false;
        if self.selection.anchor.index != self.selection.cursor.index
            && !clip.is_some_and(|view| view.size.x <= 0.0 || view.size.y <= 0.0)
        {
            let layout = self.laidout_text.as_ref().unwrap();
            let scale = self.draw_text.font_scale;
            let (top, bottom) = match clip {
                Some(view) if scale > 0.0 => (
                    ((view.pos.y - origin.y) / scale as f64) as f32,
                    ((view.pos.y + view.size.y - origin.y) / scale as f64) as f32,
                ),
                _ => (f32::NEG_INFINITY, f32::INFINITY),
            };
            let selection = self.selection_to_password_selection(self.selection);
            for r in layout.selection_rects_in_lpxs_clipped(selection, top, bottom) {
                let selected = rect(
                    origin.x + (r.origin.x * scale) as f64,
                    origin.y + (r.origin.y * scale) as f64,
                    (r.size.width * scale) as f64,
                    (r.size.height * scale) as f64,
                );
                if clip.is_some_and(|view| !view.intersects(selected)) { continue; }
                if !drawing {
                    self.draw_selection.begin_many_instances(cx);
                    drawing = true;
                }
                self.draw_selection.draw_abs(cx, selected);
            }
        }
        if drawing {
            self.draw_selection.end_many_instances(cx);
        } else {
            // A scrolled-away selection must not keep a stale text-action anchor.
            self.draw_selection.draw_vars.area = cx.update_area_refs(self.draw_selection.area(), Area::Empty);
        }
    }

    fn keyboard_target(&mut self, cx: &mut Cx, motion: TextInputMotion) -> Result<Cursor, ()> {
        use TextInputMotion::*;
        let index = self.selection.cursor.index;
        let target = match motion {
            Left => prev_grapheme_boundary(&self.text, index),
            Right => next_grapheme_boundary(&self.text, index),
            WordLeft if self.is_password => 0,
            WordRight | NextWord if self.is_password => self.text.len(),
            WordLeft | WordRight | NextWord => text_input_word_boundary(&self.text, index, motion),
            DocumentStart => 0,
            DocumentEnd => self.text.len(),
            LineStart | LineEnd => {
                self.ensure_text_layout(cx)?;
                let position = self.cursor_to_position(self.cursor())?;
                return self.position_to_cursor(CursorPosition {
                    row_index: position.row_index,
                    x_in_lpxs: if motion == LineStart { 0.0 } else { f32::MAX },
                });
            }
            Up | Down => {
                self.ensure_text_layout(cx)?;
                let position = self.cursor_to_position(self.cursor())?;
                let last = self.laidout_text.as_ref().ok_or(())?.rows.len() - 1;
                let row_index = if motion == Up {
                    position.row_index.saturating_sub(1)
                } else {
                    (position.row_index + 1).min(last)
                };
                return self.position_to_cursor(CursorPosition { row_index, ..position });
            }
        };
        Ok(Cursor { index: target, prefer_next_row: target <= index })
    }

    fn handle_edit_key(&mut self, cx: &mut Cx, command: TextInputKeyCommand, shift: bool, scope: &Scope) {
        if self.ime_composing { return; }
        match command {
            TextInputKeyCommand::Move(motion) => {
                let selected = self.selection.anchor.index != self.selection.cursor.index;
                let cursor = if selected && !shift && motion == TextInputMotion::Left {
                    self.selection.start()
                } else if selected && !shift && motion == TextInputMotion::Right {
                    self.selection.end()
                } else {
                    let Ok(cursor) = self.keyboard_target(cx, motion) else { return; };
                    cursor
                };
                self.set_cursor(cx, cursor, shift);
            }
            TextInputKeyCommand::Delete(motion) if !self.is_read_only => {
                let mut start = self.selection.start().index;
                let mut end = self.selection.end().index;
                if start == end {
                    let Ok(cursor) = self.keyboard_target(cx, motion) else { return; };
                    start = start.min(cursor.index);
                    end = end.max(cursor.index);
                }
                if start == end { return; }
                let kind = match motion {
                    TextInputMotion::Left => EditKind::Backspace,
                    TextInputMotion::Right => EditKind::Delete,
                    _ => EditKind::Other,
                };
                self.create_or_extend_edit_group(kind);
                self.apply_edit(cx, Edit { start, end, replace_with: String::new() });
                self.draw_bg.redraw(cx);
                cx.widget_action(self.widget_uid(), &scope.path, TextInputAction::Changed(self.text.clone()));
            }
            _ => {}
        }
    }

    pub fn move_cursor_left(&mut self, cx: &mut Cx, keep_selection: bool) {
        self.set_cursor(
            cx,
            Cursor {
                index: prev_grapheme_boundary(&self.text, self.selection.cursor.index),
                prefer_next_row: true,
            },
            keep_selection
        );
    }

    pub fn move_cursor_right(&mut self, cx: &mut Cx, keep_selection: bool) {
        self.set_cursor(
            cx,
            Cursor {
                index: next_grapheme_boundary(&self.text, self.selection.cursor.index),
                prefer_next_row: false,
            },
            keep_selection,
        );
    }

    pub fn move_cursor_up(&mut self, cx: &mut Cx, keep_selection: bool) -> Result<(), ()> {
        self.ensure_text_layout(cx)?;
        let position = self.cursor_to_position(self.selection.cursor)?;
        self.set_cursor(
            cx,
            self.position_to_cursor(CursorPosition {
                row_index: if position.row_index == 0 {
                    0
                } else {
                    position.row_index - 1
                },
                x_in_lpxs: position.x_in_lpxs,
            })?,
            keep_selection
        );
        Ok(())
    }

    pub fn move_cursor_down(&mut self, cx: &mut Cx, keep_selection: bool) -> Result<(), ()> {
        self.ensure_text_layout(cx)?;
        let laidout_text = self.laidout_text.as_ref().ok_or(())?;
        let position = self.cursor_to_position(self.selection.cursor)?;
        self.set_cursor(
            cx,
            self.position_to_cursor(CursorPosition {
                row_index: if position.row_index == laidout_text.rows.len() - 1 {
                    laidout_text.rows.len() - 1
                } else {
                    position.row_index + 1 
                },
                x_in_lpxs: position.x_in_lpxs,
            })?,
            keep_selection
        );
        Ok(())
    }

    pub fn select_all(&mut self, cx: &mut Cx) {
        self.set_selection(
            cx,
            Selection {
                anchor: Cursor { index: 0, prefer_next_row: false },
                cursor: Cursor { index: self.text.len(), prefer_next_row: false },
            }
        );
    }

    pub fn select_word(&mut self, cx: &mut Cx) {
        if self.selection.cursor.index < self.selection.anchor.index { 
            self.set_cursor(
                cx, 
                Cursor {
                    index: self.ceil_word_boundary(self.selection.cursor.index),
                    prefer_next_row: true,
                },
                true,
            );
        } else if self.selection.cursor.index > self.selection.anchor.index {
            self.set_cursor(
                cx,
                Cursor {
                    index: self.floor_word_boundary(self.selection.cursor.index),
                    prefer_next_row: false,
                },
                true,
            );
        } else {
            let anchor = self.ceil_word_boundary(self.selection.cursor.index);
            let cursor = self.floor_word_boundary(self.selection.cursor.index);
            // A press on the empty line after a trailing line break finds no word: the
            // segment before the end of the text is the break itself. Selecting that
            // invisible range leaves the text actions nothing to anchor to (no Paste on
            // the last line), so keep the caret there instead, like a platform editor.
            if self.text[anchor..cursor].chars().all(|c| c == '\n' || c == '\r') {
                return;
            }
            self.set_selection(
                cx,
                Selection {
                    anchor: Cursor { index: anchor, prefer_next_row: true },
                    cursor: Cursor { index: cursor, prefer_next_row: false },
                },
            );
        }
    }

    pub fn force_new_edit_group(&mut self) {
        self.history.force_new_edit_group();
    }

    /// Replace the selection as a user edit. The caller propagates the change
    /// to its owner; programmatic `set_text` would erase the editor's undo stack.
    pub fn insert_text(&mut self, cx: &mut Cx, mut input: String, paste: bool) -> bool {
        if self.is_read_only {
            return false;
        }
        if self.is_numeric_only {
            input = self.filter_input(&input, false);
        } else if self.single_line_field() && input.contains(['\r', '\n']) {
            // Clipboard CRLF is one separator, unlike a native IME edit
            // whose selection still indexes the original replacement.
            if input.contains("\r\n") {
                input = input.replace("\r\n", "\n");
            }
            input = input.replace(['\r', '\n'], " ");
        }
        if input.is_empty() {
            return false;
        }
        self.create_or_extend_edit_group(if paste { EditKind::Other } else { EditKind::Insert });
        self.apply_edit(cx, Edit {
            start: self.selection.start().index,
            end: self.selection.end().index,
            replace_with: input,
        });
        self.animator_play(cx, id!(empty.off));
        self.draw_bg.redraw(cx);
        true
    }

    fn ceil_word_boundary(&self, index: usize) -> usize {
        let mut prev_word_boundary_index = 0;
        for (word_boundary_index, _) in self.text.split_word_bound_indices() {
            if word_boundary_index > index {
                return prev_word_boundary_index;
            }
            prev_word_boundary_index = word_boundary_index;
        }
        prev_word_boundary_index
    }

    fn floor_word_boundary(&self, index: usize) -> usize {
        let mut prev_word_boundary_index = self.text.len();
        for (word_boundary_index, _) in self.text.split_word_bound_indices().rev() {
            if word_boundary_index < index {
                return prev_word_boundary_index;
            }
            prev_word_boundary_index = word_boundary_index;
        }
        prev_word_boundary_index
    }

    fn filter_input(&self, input: &str, is_set_text: bool) -> String {
        if self.is_numeric_only {
            let mut contains_dot = if is_set_text {
                false   
            } else {
                self.text[..self.selection.start().index].contains('.')
                    || self.text[self.selection.end().index..].contains('.')
            };
            input.chars().filter(|char| {
                match char {
                    '.' | ',' if !contains_dot => {
                        contains_dot = true;
                        true
                    },
                    char => char.is_ascii_digit(),
                }
            }).collect()
        } else if !is_set_text && self.single_line_field() {
            // IME selection offsets refer to the unfiltered replacement.
            input.replace(['\n', '\r'], " ")
        } else {
            input.to_string()
        }
    }

    fn create_or_extend_edit_group(&mut self, edit_kind: EditKind) {
        self.history.create_or_extend_edit_group(edit_kind, self.selection);
    }

    fn apply_edit(&mut self, cx: &mut Cx, edit: Edit) {
        self.reveal_cursor = true;
        self.selection.cursor.index = edit.start + edit.replace_with.len();
        self.selection.anchor.index = self.selection.cursor.index;
        self.history.apply_edit(edit, &mut self.text);
        self.invalidate_edited_layout();
        self.reset_blink_timer(cx);
        self.check_text_is_empty(cx);
    }

    fn undo(&mut self, cx: &mut Cx) -> bool {
        if let Some(new_selection) = self.history.undo(self.selection, &mut self.text) {
            self.invalidate_edited_layout();
            self.selection = new_selection;
            self.reveal_cursor = true;
            self.reset_blink_timer(cx);
            self.check_text_is_empty(cx);
            true
        } else {
            false
        }
    }

    fn redo(&mut self, cx: &mut Cx) -> bool {
        if let Some(new_selection) = self.history.redo(self.selection, &mut self.text) {
            self.invalidate_edited_layout();
            self.selection = new_selection;
            self.reveal_cursor = true;
            self.reset_blink_timer(cx);
            self.check_text_is_empty(cx);
            true
        } else {
            false
        }
    }

    fn scroll_text(&mut self, cx: &mut Cx, delta: f64) -> bool {
        if !self.touch_scroll.apply_delta(&mut self.text_scroll.y, delta, self.text_scroll_max.y) {
            return false;
        }
        self.reveal_cursor = false;
        self.draw_bg.redraw(cx);
        true
    }

    fn handle_text_scroll(&mut self, cx: &mut Cx, event: &Event, hit: &Hit) {
        if !self.is_multiline || self.text_scroll_max.y <= 0.0 || event.is_keyboard_input() {
            self.touch_scroll.reset();
            return;
        }
        let owned_pan = self.touch_scroll.is_panning();
        if let Some(delta) = self.touch_scroll.handle_event(cx, event, hit) {
            let changed = self.scroll_text(cx, delta);
            if let Event::TouchUpdate(update) = event {
                if changed || owned_pan {
                    self.touch_focus = None;
                    for touch in &update.touches {
                        if matches!(touch.state, TouchState::Move) {
                            touch.handled.set(self.draw_bg.area());
                        }
                    }
                } else {
                    // A gesture starting outward at an edge belongs to the
                    // enclosing form; an owned pan keeps its reversal behavior.
                    self.touch_scroll.reset();
                }
            }
        }
        if let Event::Scroll(scroll) = event {
            if !scroll.handled_y.get()
                && self.draw_bg.area().clipped_rect(cx).contains(scroll.abs)
                && !cx.pointer_shielded(self.draw_bg.area(), scroll.abs)
            {
                self.touch_scroll.reset();
                if self.scroll_text(cx, scroll.scroll.y) {
                    scroll.handled_y.set(true);
                }
            }
        }
    }

    fn touch_focus_hit(&mut self, hit: &Hit) -> bool {
        match hit {
            Hit::FingerDown(fe) if fe.device.is_primary_hit() => {
                self.touch_focus = fe.device.is_touch().then_some(fe.digit_id);
            }
            Hit::FingerMove(fe) if fe.device.is_touch() && !fe.is_over => {
                self.touch_focus = None;
            }
            Hit::FingerUp(fe) => {
                return self.touch_focus.take() == Some(fe.digit_id) && fe.is_over && fe.was_tap();
            }
            Hit::FingerLongPress(fe) => {
                return self.touch_focus.take() == Some(fe.digit_id) && fe.rect.contains(fe.abs);
            }
            _ => {}
        }
        false
    }

    fn place_pointer_cursor(&mut self, cx: &mut Cx, abs: DVec2, tap_count: u32, keep_selection: bool) {
        if self.ensure_text_layout(cx).is_err() {
            return;
        }
        let rel = abs - self.draw_text.area().rect(cx).pos;
        let Ok(cursor) = self.point_in_lpxs_to_cursor(Point::new(rel.x as f32, rel.y as f32)) else {
            warning!("can't move cursor because layout was invalidated by earlier event");
            return;
        };
        self.set_cursor(cx, cursor, keep_selection);
        match tap_count {
            2 => self.select_word(cx),
            3 => self.select_all(cx),
            _ => {}
        }
    }

    fn check_text_is_empty(&mut self, cx: &mut Cx) {
        if self.text.is_empty() {
            self.animator_play(cx, id!(empty.on));
        } else {
            self.animator_play(cx, id!(empty.off));
        }
    }
    
}

impl Widget for TextInput {
        
    fn text(&self) -> String {
        self.text.clone()
    }
    
    fn set_text(&mut self, cx: &mut Cx, text: &str) {
        self.touch_focus = None;
        self.touch_selection = None;
        self.touch_handles = false;
        if let Some(handles) = &mut self.selection_handles { handles.cancel(cx); }
        cx.clear_text_selection(self.draw_bg.area());
        self.text = self.filter_input(text, true);
        self.set_selection(
            cx,
            Selection {
                anchor: Cursor {
                    index: floor_char_boundary(&self.text, self.selection.anchor.index),
                    prefer_next_row: self.selection.anchor.prefer_next_row,
                },
                cursor: Cursor {
                    index: floor_char_boundary(&self.text, self.selection.cursor.index),
                    prefer_next_row: self.selection.cursor.prefer_next_row,
                }
            }
        );
        self.history.clear();
        self.laidout_text = None;
        self.previous_layout = None;
        self.draw_bg.redraw(cx);
        self.check_text_is_empty(cx);
    }
    
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        // A different field's background uniforms (for example its focus border)
        // can start a newer draw call while our text still matches an older one.
        // Keep each input's background, selection, text and cursor in its own
        // batch group so that their draw order cannot cross another input.
        let draw_call_group = LiveId(self.widget_uid().0);
        self.draw_bg.draw_vars.set_draw_call_group(draw_call_group);
        self.draw_selection.draw_vars.set_draw_call_group(draw_call_group);
        self.draw_text.draw_vars.set_draw_call_group(draw_call_group);
        self.draw_cursor.draw_vars.set_draw_call_group(draw_call_group);
        self.draw_bg.begin(cx, walk, self.layout);
        self.layout_text(cx);
        let clip = self.draw_text(cx);
        let text_rect = self.draw_text.area().rect(cx);
        let caret = self.draw_cursor(cx, text_rect);
        self.draw_bg.end(cx);
        if cx.has_key_focus(self.draw_bg.area()) && !self.is_read_only {
            cx.update_text_input(self.draw_bg.area(), self.widget_uid().0, &self.text,
                self.selection.anchor.index, self.selection.cursor.index,
                self.is_password, self.is_numeric_only, !self.is_multiline);
            // The owner can be much taller than its clip. Anchor to the painted
            // caret so final alignment and parent scrolling are applied once.
            cx.show_text_ime_caret(self.draw_cursor.area(), Rect { pos: DVec2::default(), size: caret.size });
        }
        let area = self.draw_bg.area();
        if cx.has_key_focus(area)
            && !self.is_read_only
            && !self.blink_suspended
            && self.blink_timer.0 == 0
            && self.blink_frame.0 == 0
            && self.blink_half_period().is_some()
        {
            self.blink_frame = cx.new_next_frame();
        }
        if cx.has_key_focus(area) {
            if self.touch_handles || self.selection.anchor.index != self.selection.cursor.index {
                cx.claim_text_selection(area);
            } else if !cx.text_actions_active(area) {
                cx.clear_text_selection(area);
            }
            if cx.text_actions_active(area) && !self.selection_handles.as_ref().is_some_and(|h| h.is_dragging()) {
                let anchor = if self.selection.anchor.index == self.selection.cursor.index {
                    self.draw_cursor.area()
                } else {
                    self.draw_selection.area()
                };
                cx.show_text_actions_for_area(area, anchor, self.text_action_capabilities());
            }
        }
        if self.touch_handles && cx.has_key_focus(area) {
            // Ending the walk resolves Fit dimensions and may wrap the entire
            // editor onto another line. Move its known clip by the same amount.
            let origin = self.draw_text.area().rect(cx).pos;
            let mut handle_viewport = area.rect(cx);
            handle_viewport.pos += self.layout.padding.left_top();
            handle_viewport.size -= self.layout.padding.size();
            if let Some(clip) = clip {
                let pos = clip.pos + (origin - text_rect.pos);
                handle_viewport = handle_viewport.clip((pos, pos + clip.size));
            }
            let anchor = self.caret_rect(self.selection.anchor, origin);
            let cursor = self.caret_rect(self.selection.cursor, origin);
            self.selection_handles.get_or_insert_with(|| crate::TextSelectionHandles::new(cx))
                .draw(cx, area, handle_viewport, anchor, cursor,
                    self.selection.anchor.index == self.selection.cursor.index, !self.is_read_only);
        } else if let Some(handles) = &mut self.selection_handles {
            handles.cancel(cx);
        }
        cx.add_nav_stop(self.draw_bg.area(), NavRole::TextInput, Margin::default());
        DrawStep::done()
    }

    fn set_disabled(&mut self, cx:&mut Cx, disabled:bool){
        if disabled {
            self.touch_handles = false;
            if let Some(handles) = &mut self.selection_handles { handles.cancel(cx); }
        }
        self.animator_toggle(cx, disabled, Animate::Yes, id!(disabled.on), id!(disabled.off));
    }
                
    fn disabled(&self, cx:&Cx) -> bool {
        self.animator_in_state(cx, id!(disabled.on))
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.handle_blink(cx, event);
        let area = self.draw_bg.area();
        let handle_action = self.selection_handles.as_mut().and_then(|handles| handles.handle_event(cx, event, area));
        if let Some(action) = handle_action {
            self.touch_scroll.reset();
            self.reveal_cursor = false;
            self.touch_focus = None;
            self.touch_selection = None;
            if action.phase != TextHandlePhase::Cancel {
                if action.phase == TextHandlePhase::Start {
                    self.ime_composing = false;
                    self.history.force_new_edit_group();
                }
                let before = self.text_scroll;
                self.text_scroll.x = (before.x + action.scroll.x).clamp(0.0, self.text_scroll_max.x);
                self.text_scroll.y = (before.y + action.scroll.y).clamp(0.0, self.text_scroll_max.y);
                let rel = action.abs - self.draw_text.area().rect(cx).pos + self.text_scroll - before;
                if let Ok(cursor) = self.point_in_lpxs_to_cursor(Point::new(rel.x as f32, rel.y as f32)) {
                    match action.endpoint {
                        TextHandleEndpoint::Caret => self.selection = Selection { anchor: cursor, cursor },
                        TextHandleEndpoint::Anchor => self.selection.anchor = cursor,
                        TextHandleEndpoint::Cursor => self.selection.cursor = cursor,
                    }
                }
                self.reset_blink_timer(cx);
                if !self.is_read_only {
                    cx.update_text_input(area, self.widget_uid().0, &self.text,
                        self.selection.anchor.index, self.selection.cursor.index, self.is_password, self.is_numeric_only, !self.is_multiline);
                }
                if action.phase == TextHandlePhase::End { self.open_text_actions(cx); }
            }
            self.draw_bg.redraw(cx);
            return;
        }
        if matches!(event, Event::KeyFocus(_)) {
            self.touch_focus = None;
        }
        if matches!(event, Event::TouchUpdate(update) if update.cancelled) {
            self.touch_focus = None;
            self.touch_selection = None;
        }
        if self.animator_handle_event(cx, event).must_redraw() {
            self.draw_bg.redraw(cx);
        }

        let uid = self.widget_uid();
        let hit = event.hits(cx, self.draw_bg.area());
        self.handle_text_scroll(cx, event, &hit);
        let touch_focus = self.touch_focus_hit(&hit);
        let edit_command = match &hit {
            Hit::KeyDown(event) if !self.ime_composing => TextInputKeyCommand::resolve(
                event.key_code, event.modifiers, cfg!(target_vendor = "apple"),
            ),
            _ => None,
        };
        match hit {
            Hit::FingerHoverIn(_) => {
                // PSESS: upstream left the arrow over editable text.
                cx.set_cursor(MouseCursor::Text);
                self.animator_play(cx, id!(hover.on));
            }
            Hit::FingerHoverOut(_) => {
                self.animator_play(cx, id!(hover.off));
            }
            Hit::KeyFocus(_) => {
                self.ime_composing = false;
                self.animator_play(cx, id!(focus.on));
                self.reset_blink_timer(cx);
                cx.widget_action(uid, &scope.path, TextInputAction::KeyFocus);
            },
            Hit::KeyFocusLost(event) => {
                self.end_focus(cx, event.focus == Area::Empty);
                self.draw_bg.redraw(cx);
                cx.widget_action(uid, &scope.path, TextInputAction::KeyFocusLost);
            }
            Hit::KeyDown(event) if edit_command.is_some() => {
                self.handle_edit_key(cx, edit_command.unwrap(), event.modifiers.shift, scope);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyA,
                modifiers,
                ..
            }) if modifiers.is_primary() => self.select_all(cx),
            Hit::FingerDown(fe) if fe.device.is_primary_hit() => {
                self.touch_selection = None;
                // Touch owns neither focus nor the caret until release. In particular,
                // a pan through another input must leave the current IME untouched.
                if fe.device.is_touch() {
                    return;
                }
                self.touch_handles = false;
                if let Some(handles) = &mut self.selection_handles { handles.cancel(cx); }
                self.set_key_focus(cx);
                self.place_pointer_cursor(cx, fe.abs, fe.tap_count, false);
                if self.selection.anchor.index != self.selection.cursor.index {
                    cx.claim_text_selection(self.draw_bg.area());
                }

                self.animator_play(cx, id!(hover.down));
            }
            Hit::FingerLongPress(fe) if touch_focus => {
                // Selection is a distinct gesture, not a delayed ordinary tap.
                self.touch_handles = true;
                self.touch_selection = Some(fe.abs);
                self.set_key_focus(cx);
                self.place_pointer_cursor(cx, fe.abs, 2, false);
                cx.claim_text_selection(self.draw_bg.area());
                self.open_text_actions(cx);
            }
            Hit::FingerUp(fe) => {
                if touch_focus {
                    self.touch_handles = true;
                    self.set_key_focus(cx);
                    self.place_pointer_cursor(cx, fe.abs, fe.tap_count, false);
                }
                let selected_by_touch = self.touch_selection.take().is_some()
                    || (touch_focus && self.selection.anchor.index != self.selection.cursor.index);
                if selected_by_touch {
                    self.open_text_actions(cx);
                }
                if fe.is_over && fe.was_tap() {
                    if fe.has_hovers() {
                        self.animator_play(cx, id!(hover.on));
                    } else {
                        self.animator_play(cx, id!(hover.off));
                    }
                } else {
                    self.animator_play(cx, id!(hover.off));
                }
            }
            Hit::FingerMove(fe) if fe.device.is_primary_hit() => {
                if fe.device.is_touch() {
                    let Some(previous) = self.touch_selection.as_mut() else { return; };
                    // IME reflow must not turn a stationary hold into a new selection.
                    if *previous == fe.abs { return; }
                    *previous = fe.abs;
                }
                if !fe.device.is_touch() {
                    self.set_key_focus(cx);
                }
                self.place_pointer_cursor(cx, fe.abs, fe.tap_count, true);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::ReturnKey | KeyCode::NumpadEnter,
                modifiers,
                ..
            }) => {
                let mobile = matches!(cx.os_type(), OsType::Android(_) | OsType::Ios);
                self.handle_return(cx, modifiers, mobile, scope);
            }

            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::Escape,
                ..
            }) => {
                cx.widget_action(uid, &scope.path, TextInputAction::Escaped);
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyZ,
                modifiers: modifiers @ KeyModifiers {
                    shift: false,
                    ..
                },
                ..
            }) if modifiers.is_primary() && !self.is_read_only => {
                if !self.undo(cx) {
                    return;
                }
                self.draw_bg.redraw(cx);
                cx.widget_action(uid, &scope.path, TextInputAction::Changed(self.text.clone()));
            }
            Hit::KeyDown(KeyEvent {
                key_code: KeyCode::KeyZ,
                modifiers: modifiers @ KeyModifiers {
                    shift: true,
                    ..
                },
                ..
            }) if modifiers.is_primary() && !self.is_read_only => {
                if !self.redo(cx) {
                    return;
                }
                self.draw_bg.redraw(cx);
                cx.widget_action(uid, &scope.path, TextInputAction::Changed(self.text.clone()));
            }
            Hit::TextIme(edit) if !self.is_read_only => {
                let changed = self.text != edit.text;
                let composition = self.ime_composing || edit.composing.is_some();
                if changed {
                    if !self.ime_composing && composition { self.history.force_new_edit_group(); }
                    let (start, end, replacement) = edit.replacement(&self.text);
                    let kind = if composition {
                        EditKind::Ime
                    } else if start == end && replacement.chars().count() == 1 {
                        EditKind::Insert
                    } else if replacement.is_empty() && self.selection.anchor.index == self.selection.cursor.index {
                        if end == self.selection.cursor.index { EditKind::Backspace } else { EditKind::Delete }
                    } else {
                        EditKind::Other
                    };
                    self.create_or_extend_edit_group(kind);
                    self.selection.anchor.index = start;
                    self.selection.cursor.index = end;
                    let input = self.filter_input(replacement, false);
                    self.apply_edit(cx, Edit { start, end, replace_with: input });
                }
                let (anchor, cursor) = edit.selection_utf8();
                self.selection.anchor.index = floor_char_boundary(&self.text, anchor);
                self.selection.cursor.index = floor_char_boundary(&self.text, cursor);
                self.ime_composing = edit.composing.is_some();
                self.reveal_cursor = true;
                if !self.ime_composing && (composition || !changed) { self.history.force_new_edit_group(); }
                if !changed {
                    self.reset_blink_timer(cx);
                }
                self.draw_bg.redraw(cx);
                if changed {
                    cx.widget_action(uid, &scope.path, TextInputAction::Changed(self.text.clone()));
                }
            }
            Hit::TextInput(TextInputEvent {
                input,
                replace_last,
                was_paste,
                ..
            }) => {
                if self.insert_text(cx, input, replace_last || was_paste) {
                    cx.widget_action(uid, &scope.path, TextInputAction::Changed(self.text.clone()));
                }
            }
            Hit::TextCopy(event) if !self.is_password => {
                *event.response.borrow_mut() = Some(self.selected_text().to_string());
            }
            Hit::TextCut(event) if !self.is_password && !self.is_read_only => {
                *event.response.borrow_mut() = Some(self.selected_text().to_string());
                if !self.selected_text().is_empty() {
                    self.history.create_or_extend_edit_group(EditKind::Other, self.selection);
                    self.apply_edit(
                        cx,
                        Edit {
                            start: self.selection.start().index,
                            end: self.selection.end().index,
                            replace_with: String::new(),
                        }
                    );
                    self.draw_bg.redraw(cx);
                    cx.widget_action(uid, &scope.path, TextInputAction::Changed(self.text.clone()));
                }
            }
            Hit::KeyDown(event) => {
                cx.widget_action(uid, &scope.path, TextInputAction::KeyDownUnhandled(event));
            }
            _ => {}
        }
        if cx.has_key_focus(self.draw_bg.area()) && !self.is_read_only {
            cx.update_text_input(self.draw_bg.area(), self.widget_uid().0, &self.text,
                self.selection.anchor.index, self.selection.cursor.index,
                self.is_password, self.is_numeric_only, !self.is_multiline);
        }
    }
}

impl TextInputRef {
    pub fn set_is_multiline(&self, cx: &mut Cx, is_multiline: bool) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_is_multiline(cx, is_multiline);
        }
    }

    pub fn release_focus(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.release_focus(cx);
        }
    }

    pub fn is_password(&self) -> bool {
        if let Some(inner) = self.borrow(){
            inner.is_password()
        }
        else{
            false
        }
    }
 
    pub fn set_is_password(&self, cx: &mut Cx, is_password: bool) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.set_is_password(cx, is_password);
        }
    }
 
    pub fn toggle_is_password(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.toggle_is_password(cx);
        }
    }

    pub fn is_read_only(&self) -> bool {
        if let Some(inner) = self.borrow(){
            inner.is_read_only()
        }
        else{
            false
        }
    }

    pub fn set_is_read_only(&self, cx: &mut Cx, is_read_only: bool) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.set_is_read_only(cx, is_read_only);
        }
    }

    pub fn toggle_is_read_only(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.toggle_is_read_only(cx);
        }
    }

    pub fn is_numeric_only(&self) -> bool {
        if let Some(inner) = self.borrow(){
            inner.is_numeric_only()
        }
        else{
            false
        }
    }

    pub fn set_is_numeric_only(&self, cx: &mut Cx, is_numeric_only: bool) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.set_is_numeric_only(cx, is_numeric_only);
        }
    }

    pub fn toggle_is_numeric_only(&self, cx: &mut Cx) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.toggle_is_numeric_only(cx);
        }
    }

    pub fn empty_text(&self) -> String {
        if let Some(inner) = self.borrow(){
            inner.empty_text().to_string()
        }
        else{
            String::new()
        }
    }

    pub fn set_empty_text(&self, cx: &mut Cx, empty_text: String) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.set_empty_text(cx, empty_text);
        }
    }

    pub fn selection(&self) -> Selection {
        if let Some(inner) = self.borrow(){
            inner.selection()
        }
        else{
            Default::default()
        }
    }

    pub fn set_selection(&self, cx: &mut Cx, selection: Selection) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.set_selection(cx, selection);
        }
    }

    pub fn cursor(&self) -> Cursor {
        if let Some(inner) = self.borrow(){
            inner.cursor()
        }
        else{
            Default::default()
        }
    }

    pub fn set_cursor(&self, cx: &mut Cx, cursor: Cursor, keep_selection: bool) {
        if let Some(mut inner) = self.borrow_mut(){
            inner.set_cursor(cx, cursor, keep_selection);
        }
    }

    pub fn selected_text(&self) -> String {
        if let Some(inner) = self.borrow(){
            inner.selected_text().to_string()
        }
        else{
            String::new()
        }
    }

    pub fn returned(&self, actions: &Actions) -> Option<(String, KeyModifiers)> {
        for action in actions.filter_widget_actions_cast::<TextInputAction>(self.widget_uid()){
            if let TextInputAction::Returned(text, modifiers) = action {
                return Some((text, modifiers));
            }
        }
        None
    }
    
    pub fn escaped(&self, actions: &Actions) -> bool {
        for action in actions.filter_widget_actions_cast::<TextInputAction>(self.widget_uid()){
            if let TextInputAction::Escaped = action {
                return true;
            }
        }
        false
    }

    pub fn changed(&self, actions: &Actions) -> Option<String> {
        for action in actions.filter_widget_actions_cast::<TextInputAction>(self.widget_uid()){
            if let TextInputAction::Changed(text) = action{
                return Some(text);
            }
        }
        None
    }

    pub fn key_down_unhandled(&self, actions: &Actions) -> Option<KeyEvent> {
        for action in actions.filter_widget_actions_cast::<TextInputAction>(self.widget_uid()){
            if let TextInputAction::KeyDownUnhandled(event) = action{
                return Some(event);
            }
        }
        None
    }

    /// Saves the internal state of this text input widget
    /// to a new `TextInputState` object.
    pub fn save_state(&self) -> TextInputState {
        if let Some(inner) = self.borrow() {
            TextInputState {
                text: inner.text.clone(),
                password_text: inner.password_text.clone(),
                selection: inner.selection.clone(),
                history: inner.history.clone(),
            }
        } else {
            TextInputState::default()
        }
    }

    /// Restores the internal state of this text input widget
    /// from the given `TextInputState` object.
    pub fn restore_state(&self, cx: &mut Cx, state: TextInputState) {
        if let Some(mut inner) = self.borrow_mut() {
            inner.set_text(cx, &state.text);
            inner.password_text = state.password_text;
            inner.history = state.history;
            inner.set_selection(cx, state.selection);
        }
    }
}

/// The saved (checkpointed) state of a text input widget.
#[derive(Clone, Debug, Default)]
pub struct TextInputState {
    text: String,
    password_text: String,
    selection: Selection,
    history: History,
}

#[derive(Clone, Debug, DefaultNone)]
pub enum TextInputAction {
    None,
    KeyFocus,
    KeyFocusLost,
    Returned(String, KeyModifiers),
    Escaped,
    Changed(String),
    KeyDownUnhandled(KeyEvent),
}

#[derive(Clone, Debug, Default)]
struct History {
    current_edit_kind: Option<EditKind>,
    undo_stack: EditStack,
    redo_stack: EditStack,
}

impl History {
    fn force_new_edit_group(&mut self) {
        self.current_edit_kind = None;
    }

    fn create_or_extend_edit_group(&mut self, edit_kind: EditKind, selection: Selection) {
        if !self.current_edit_kind.map_or(false, |current_edit_kind| current_edit_kind.can_merge_with(edit_kind)) {
            self.undo_stack.push_edit_group(selection);
            self.current_edit_kind = Some(edit_kind);
        }
    }

    fn apply_edit(&mut self, edit: Edit, text: &mut String) {
        let inverted_edit = edit.invert(&text);
        edit.apply(text);
        self.undo_stack.push_edit(inverted_edit);
        self.redo_stack.clear();
    }

    fn undo(
        &mut self,
        selection: Selection,
        text: &mut String,
    ) -> Option<Selection> {
        if let Some((new_selection, edits)) = self.undo_stack.pop_edit_group() {
            self.redo_stack.push_edit_group(selection);
            for edit in &edits {
                let inverted_edit = edit.invert(text);
                edit.apply(text);
                self.redo_stack.push_edit(inverted_edit);
            }
            self.current_edit_kind = None;
            Some(new_selection)
        } else {
            None
        }
    }

    fn redo(
        &mut self,
        selection: Selection,
        text: &mut String,
    ) -> Option<Selection> {
        if let Some((new_selection, edits)) = self.redo_stack.pop_edit_group() {
            self.undo_stack.push_edit_group(selection);
            for edit in &edits {
                let inverted_edit = edit.invert(text);
                edit.apply(text);
                self.undo_stack.push_edit(inverted_edit);
            }
            self.current_edit_kind = None;
            Some(new_selection)
        } else {
            None
        }
    }

    fn clear(&mut self) {
        self.current_edit_kind = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EditKind {
    Insert,
    Backspace,
    Delete,
    Ime,
    Other,
}

impl EditKind {
    fn can_merge_with(self, other: EditKind) -> bool {
        if self == Self::Other {
            false
        } else {
            self == other
        }
    }
}

#[derive(Clone, Debug, Default)]
struct EditStack {
    edit_groups: Vec<EditGroup>,
    edits: Vec<Edit>,
}

impl EditStack {
    fn push_edit_group(&mut self, selection: Selection) {
        self.edit_groups.push(EditGroup {
            selection,
            edit_start: self.edits.len(),
        });
    }
    
    fn push_edit(&mut self, edit: Edit) {
        self.edits.push(edit);
    }
    
    fn pop_edit_group(&mut self) -> Option<(Selection, Vec<Edit>)> {
        match self.edit_groups.pop() {
            Some(edit_group) => Some((
                edit_group.selection,
                self.edits.drain(edit_group.edit_start..).rev().collect()
            )),
            None => None,
        }
    }
    
    fn clear(&mut self) {
        self.edit_groups.clear();
        self.edits.clear();
    }
}

#[derive(Clone, Copy, Debug)]
struct EditGroup {
    selection: Selection,
    edit_start: usize
}

#[derive(Clone, Debug)]
struct Edit {
    start: usize,
    end: usize,
    replace_with: String,
}

impl Edit {
    fn apply(&self, text: &mut String) {
        text.replace_range(self.start..self.end, &self.replace_with);
    }

    fn invert(&self, text: &str) -> Self {
        Self {
            start: self.start,
            end: self.start + self.replace_with.len(),
            replace_with: text[self.start..self.end].to_string(),
        }
    }
}

fn prev_grapheme_boundary(text: &str, index: usize) -> usize {
    let mut cursor = GraphemeCursor::new(index, text.len(), true);
    cursor.prev_boundary(text, 0).unwrap().unwrap_or(0)
}

fn next_grapheme_boundary(text: &str, index: usize) -> usize {
    let mut cursor = GraphemeCursor::new(index, text.len(), true);
    cursor.next_boundary(text, 0).unwrap().unwrap_or(text.len())
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) { index -= 1; }
    index
}

#[cfg(test)]
mod caret_blink_tests {
    use super::*;

    #[test]
    fn caret_blink_drops_pending_wakes_when_unfocused() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut input = TextInput::new(&mut cx);
        let style = CaretStyle::resolve(StyleFamily::Cupertino);
        input.blink_timer = cx.start_timeout(style.half_period.as_secs_f64());
        input.blink_frame = cx.new_next_frame();
        input.blink_motion = Some(Motion::new(0.0, 1.0, 0.0, style.fade));
        input.blink_amount = 0.5;
        let tick = Event::Timer(TimerEvent {
            timer_id: input.blink_timer.0,
            time: None,
        });
        let frame = Event::NextFrame(NextFrameEvent {
            frame: 0,
            time: 0.5,
            set: [input.blink_frame].into(),
        });

        // A retained editor can lose focus before the queued OS events are delivered.
        input.handle_blink(&mut cx, &frame);
        input.handle_blink(&mut cx, &tick);
        assert_eq!(input.blink_amount, 0.0);
        assert!(input.blink_motion.is_none());
        assert_eq!(input.blink_frame, NextFrame::default());
        assert_eq!(input.blink_timer.0, 0);
        input.reset_blink_timer(&mut cx);
        assert_eq!(input.blink_timer.0, 0);
    }
}

#[cfg(test)]
mod clipping_tests {
    use super::*;
    use super::keyboard_edit_tests::{editor, native_key};
    use crate::makepad_draw::text::{
        font::FontId,
        fonts::Fonts,
        loader::{FontDefinition, FontFamilyDefinition},
    };
    use std::{cell::RefCell, sync::Arc};

    fn install_font(cx: &mut Cx) {
        let mut fonts = Fonts::new(cx, Default::default());
        let font = FontId::from("input-clipping-test");
        fonts.define_font(font, FontDefinition {
            data: Arc::new(include_bytes!("../resources/LiberationMono-Regular.ttf").to_vec()),
            index: 0, variations: Vec::new(), ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0,
        });
        fonts.define_font_family(0.into(), FontFamilyDefinition { font_ids: vec![font] });
        cx.set_global(Rc::new(RefCell::new(fonts)));
    }

    fn instances(area: Area) -> usize {
        match area {
            Area::Instance(instance) => instance.instance_count,
            _ => 0,
        }
    }

    #[test]
    fn editor_viewport_preserves_source_caret_and_visible_paint() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        install_font(&mut cx);
        crate::live_design(&mut cx);
        TextInput::register_main_module(&mut cx);
        cx.live_expand();
        let mut input = TextInput::new(&mut cx);
        input.draw_bg = DrawColor::new_local(&mut cx);
        input.draw_text = DrawText::new_local(&mut cx);
        input.draw_selection = DrawQuad::new_local(&mut cx);
        input.draw_cursor = DrawQuad::new_local(&mut cx);
        input.draw_text.text_style.font_size = 12.0;
        input.draw_text.font_scale = 1.5;
        input.layout = Layout { flow: Flow::RightWrap, ..Layout::default() };
        input.set_is_multiline(&mut cx, true);
        input.walk = Walk::fill_fit();
        let viewport = rect(42.0, 110.0, 120.0, 58.0);
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(400.0, 500.0));
        let mut list = DrawList2d::new(&mut cx);
        let mut paint = |cx: &mut Cx, input: &mut TextInput, parent: Layout, walk: Walk| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            draw.begin_pass(&pass, Some(2.0));
            list.begin_always(&mut draw);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass_sized_turtle(Layout::default());
            cx.begin_turtle(Walk::abs_rect(viewport), parent);
            let _ = input.draw_walk(&mut cx, &mut Scope::empty(), walk);
            cx.end_turtle();
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
            cx.end_pass(&pass);
        };
        let glyphs = |input: &TextInput| input.draw_text.draw_areas().map(instances).sum::<usize>();
        let cursor = |index| Cursor { index, prefer_next_row: false };
        let text = "abcde\n".repeat(256);
        input.set_text(&mut cx, &text);
        input.set_cursor(&mut cx, cursor(text.len()), true);
        let layout = input.retained_text_layout(&mut cx, Some(viewport.size.x as f32));
        let row = &layout.rows[128];
        let scale = input.text_scale();
        let scroll = ((row.origin_in_lpxs.y - row.ascender_in_lpxs) * scale) as f64;
        let parent = Layout::flow_down().with_scroll(dvec2(0.0, scroll)).with_padding_top(6.0);
        paint(&mut cx, &mut input, parent, Walk::fill_fit());
        assert!((5..40).contains(&glyphs(&input)));
        assert!((1..6).contains(&instances(input.draw_selection.area())));
        assert_eq!(input.selected_text(), text);
        assert_eq!(input.text_scroll, DVec2::default());
        let full = input.draw_text.area().rect(&cx);
        assert_eq!(full.size.y, (layout.size_in_lpxs.height * scale) as f64);
        assert!((full.pos.y - (viewport.pos.y + 6.0 - scroll)).abs() < 0.01);

        // Dispatch pending focus, then repaint a selection ending on the visible line.
        cx.set_key_focus(input.draw_bg.area());
        cx.action(TextInputAction::KeyFocus);
        cx.handle_actions();
        input.set_cursor(&mut cx, cursor(128 * 6 + 3), true);
        input.touch_handles = true;
        paint(&mut cx, &mut input, parent, Walk::fill_fit());
        let ime = cx.get_ime_area_rect();
        assert_eq!(ime, input.draw_cursor.area().rect(&cx));
        assert!((ime.pos.y - (viewport.pos.y + 6.0)).abs() <= 0.5);
        assert!((ime.size.y - ((row.ascender_in_lpxs - row.descender_in_lpxs) * scale) as f64).abs() <= 0.5);
        let center = ime.pos + ime.size * 0.5;
        assert!(viewport.contains(center));
        input.place_pointer_cursor(&mut cx, center, 1, false);
        assert_eq!(input.cursor().index, 128 * 6 + 3);

        input.set_selection(&mut cx, Selection { anchor: cursor(0), cursor: cursor(3) });
        paint(&mut cx, &mut input, parent, Walk::fill_fit());
        assert_eq!(input.draw_selection.area(), Area::Empty);
        assert_eq!(input.selected_text(), "abc");

        // A pending alignment makes the outer clip unsafe for this Fit child.
        paint(&mut cx, &mut input, Layout::flow_down().with_align_y(1.0), Walk::fill_fit());
        assert_eq!(glyphs(&input), 256 * 5);

        input.set_is_multiline(&mut cx, false);
        input.draw_text.font_scale = 0.75;
        input.set_text(&mut cx, &"x".repeat(1024));
        input.set_cursor(&mut cx, cursor(1024), false);
        paint(&mut cx, &mut input, Layout::flow_down(), Walk::fixed(80.0, 32.0));
        assert!((5..24).contains(&glyphs(&input)));
        assert!(input.text_scroll.x > 0.0);
        assert!((input.draw_text.area().rect(&cx).pos.x + input.text_scroll.x - viewport.pos.x).abs() < 0.01);
        let caret = cx.get_ime_area_rect();
        assert!((caret.pos.x + caret.size.x - (viewport.pos.x + 80.0)).abs() <= 0.5);
        assert_eq!(input.laidout_text.as_ref().unwrap().rows.len(), 1);
        native_key(&mut cx, &mut input, KeyCode::Home, KeyModifiers::default(), false);
        paint(&mut cx, &mut input, Layout::flow_down(), Walk::fixed(80.0, 32.0));
        assert_eq!(input.text_scroll.x, 0.0);
        assert!(cx.get_ime_area_rect().pos.x < viewport.pos.x + 1.0);
    }

    #[test]
    fn single_line_paste_scrolls_with_the_caret_and_read_only_paragraphs_reflow() {
        for phrase in ["긴 한글 검색어 ", "a-long-branch-name/"] {
            let (mut cx, mut input) = editor();
            input.layout.flow = Flow::RightWrap;
            let width = 76.0;
            let text = phrase.repeat(8);
            assert!(input.insert_text(&mut cx, text.clone(), true));
            let hint = input.text_layout(&mut cx, &text, Some(width));
            let layout = input.retained_text_layout(&mut cx, Some(width));
            assert_eq!(layout.rows.len(), 1);
            assert_eq!(layout.size_in_lpxs, hint.size_in_lpxs);
            let content = dvec2(layout.size_in_lpxs.width as f64, layout.size_in_lpxs.height as f64);
            let reveal = |input: &mut TextInput| {
                input.update_text_scroll(dvec2(width as f64, 24.0), content, true);
                let caret = input.caret_rect(input.cursor(), DVec2::default());
                let center = caret.pos.x + caret.size.x * 0.5 - input.text_scroll.x;
                assert!((0.0..=width as f64).contains(&center));
                assert_eq!(input.text_scroll.y, 0.0);
            };
            reveal(&mut input);
            assert!(input.text_scroll.x > 0.0);
            for key in [KeyCode::ArrowLeft, KeyCode::ArrowRight] {
                for _ in text.chars() {
                    native_key(&mut cx, &mut input, key, KeyModifiers::default(), false);
                    reveal(&mut input);
                }
                if key == KeyCode::ArrowLeft {
                    assert_eq!((input.cursor().index, input.text_scroll.x), (0, 0.0));
                }
            }
            assert_eq!(input.cursor().index, text.len());
            assert!(input.insert_text(&mut cx, "a\r\nb\nc".into(), true));
            assert!(input.text_ref().ends_with("a b c"));
            assert!(input.undo(&mut cx));
            assert_eq!(input.text_ref(), text);
            input.set_is_read_only(&mut cx, true);
            assert!(input.retained_text_layout(&mut cx, Some(width)).rows.len() > 1);
            input.set_is_read_only(&mut cx, false);
            native_key(&mut cx, &mut input, KeyCode::Home, KeyModifiers::default(), false);
            assert_eq!(input.cursor().index, 0);
            input.set_is_multiline(&mut cx, true);
            assert!(input.insert_text(&mut cx, "one\ntwo\n".into(), true));
            assert!(input.text_ref().starts_with("one\ntwo\n"));
            assert!(input.retained_text_layout(&mut cx, Some(width)).rows.len() > 3);
        }
    }

    #[test]
    fn wrapped_whitespace_does_not_scroll_line_starts_out_of_view() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        install_font(&mut cx);
        let mut input = TextInput::new(&mut cx);
        input.set_is_multiline(&mut cx, true);
        input.draw_text.text_style.font_size = 12.0;
        input.draw_text.font_scale = 1.0;
        let text = "word   next";
        input.set_text(&mut cx, text);
        let width = input.layout_display_text(&mut cx, "word", None, false).size_in_lpxs.width + 0.01;
        let viewport = dvec2(width as f64, 20.0);
        let content = |input: &TextInput| {
            let size = input.laidout_text.as_ref().unwrap().size_in_lpxs;
            dvec2(size.width as f64, size.height as f64)
        };

        // An unwrapped field still reveals its end by scrolling horizontally.
        input.update_text_layout(&mut cx, Some(width), false);
        input.set_cursor(&mut cx, Cursor { index: text.len(), prefer_next_row: false }, false);
        input.update_text_scroll(viewport, content(&input), true);
        assert!(input.text_scroll.x > 0.0);

        // Reflow clears that offset. Moving to the end of the first visual row
        // must not reveal its hanging spaces at the expense of every row's ink.
        input.update_text_layout(&mut cx, Some(width), true);
        let first = &input.laidout_text.as_ref().unwrap().rows[0];
        assert_eq!(first.text.as_str(), "word   ");
        assert!(first.width_in_lpxs > width);
        input.set_cursor(&mut cx, Cursor { index: 7, prefer_next_row: false }, false);
        input.update_text_scroll(viewport, content(&input), true);
        assert_eq!(input.text_scroll.x, 0.0);
        assert_eq!(input.text_scroll_max.x, 0.0);
        input.set_cursor(&mut cx, Cursor { index: 0, prefer_next_row: true }, true);
        assert_eq!(input.selected_text(), "word   ");

        // Vertical caret reveal remains active in a height-constrained editor.
        input.set_cursor(&mut cx, Cursor { index: text.len(), prefer_next_row: false }, false);
        input.update_text_scroll(viewport, content(&input), true);
        assert!(input.text_scroll.y > 0.0);
        assert_eq!(input.text_scroll.x, 0.0);
    }
}

#[cfg(test)]
mod touch_focus_tests {
    use super::*;
    use crate::makepad_draw::event::{FingerLongPressEvent, TouchUpdateEvent};

    fn down() -> Hit {
        Hit::FingerDown(FingerDownEvent {
            window_id: WindowId(0, 0), abs: dvec2(5.0, 5.0),
            digit_id: live_id_num!(touch, 1).into(), device: DigitDevice::Touch { uid: 1 },
            tap_count: 1, modifiers: KeyModifiers::default(), time: 0.0, rect: Rect::default(),
        })
    }

    fn up() -> FingerUpEvent {
        FingerUpEvent {
            window_id: WindowId(0, 0), abs: dvec2(5.0, 5.0), abs_start: dvec2(5.0, 5.0),
            capture_time: 0.0, time: 0.1, digit_id: live_id_num!(touch, 1).into(),
            device: DigitDevice::Touch { uid: 1 }, has_long_press_occurred: false,
            tap_cancelled: false, tap_count: 1, modifiers: KeyModifiers::default(),
            rect: Rect::default(), is_over: true, is_sweep: false,
        }
    }

    #[test]
    fn input_focus_requires_its_own_uncancelled_inside_release() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut input = TextInput::new(&mut cx);
        assert!(!input.touch_focus_hit(&Hit::FingerUp(up())));
        for kind in 0..5 {
            assert!(!input.touch_focus_hit(&down()));
            let mut release = up();
            match kind {
                1 => release.is_over = false,
                2 => release.tap_cancelled = true,
                3 => release.has_long_press_occurred = true,
                4 => release.digit_id = live_id_num!(touch, 2).into(),
                _ => {}
            }
            assert_eq!(input.touch_focus_hit(&Hit::FingerUp(release)), kind == 0);
            assert!(!input.touch_focus_hit(&Hit::FingerUp(up())));
        }
    }

    #[test]
    fn leaving_input_or_changing_model_or_focus_invalidates_touch() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut input = TextInput::new(&mut cx);
        for transition in 0..4 {
            assert!(!input.touch_focus_hit(&down()));
            match transition {
                0 => {
                    input.touch_focus_hit(&Hit::FingerMove(FingerMoveEvent {
                        window_id: WindowId(0, 0), abs: dvec2(6.0, 5.0), abs_start: dvec2(5.0, 5.0),
                        digit_id: live_id_num!(touch, 1).into(), device: DigitDevice::Touch { uid: 1 },
                        tap_count: 1, modifiers: KeyModifiers::default(), time: 0.05,
                        rect: Rect::default(), is_over: false,
                    }));
                }
                1 => input.set_text(&mut cx, "replacement"),
                2 => input.handle_event(&mut cx, &Event::KeyFocus(KeyFocusEvent {
                    prev: Area::Empty, focus: Area::Empty,
                }), &mut Scope::empty()),
                _ => input.handle_event(&mut cx, &Event::TouchUpdate(TouchUpdateEvent {
                    window_id: WindowId(0, 0), time: 0.05, modifiers: KeyModifiers::default(),
                    touches: Vec::new(), cancelled: true,
                }), &mut Scope::empty()),
            }
            assert!(!input.touch_focus_hit(&Hit::FingerUp(up())));
        }
    }

    #[test]
    fn long_press_is_consumed_once_and_does_not_turn_into_a_tap() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut input = TextInput::new(&mut cx);
        input.touch_focus_hit(&down());
        let hold = Hit::FingerLongPress(FingerLongPressEvent {
            window_id: WindowId(0, 0), abs: dvec2(5.0, 5.0), capture_time: 0.0, time: 0.5,
            digit_id: live_id_num!(touch, 1).into(), device: DigitDevice::Touch { uid: 1 },
            rect: Rect { pos: dvec2(0.0, 0.0), size: dvec2(10.0, 10.0) },
        });
        assert!(input.touch_focus_hit(&hold));
        assert!(!input.touch_focus_hit(&hold));
        assert!(!input.touch_focus_hit(&Hit::FingerUp(up())));
    }

    #[test]
    fn word_selection_on_the_empty_last_line_keeps_the_caret() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut input = TextInput::new(&mut cx);
        let at = |input: &mut TextInput, cx: &mut Cx, text: &str, index: usize| {
            input.set_text(cx, text);
            input.set_cursor(cx, Cursor { index, prefer_next_row: false }, false);
            input.select_word(cx);
            (input.selection.anchor.index, input.selection.cursor.index)
        };
        // The only segment before the end is the trailing break: nothing to select, so the
        // text actions anchor to the caret and offer Paste.
        assert_eq!(at(&mut input, &mut cx, "abc\n", 4), (4, 4));
        assert_eq!(at(&mut input, &mut cx, "abc\r\n", 5), (5, 5));
        // A word still selects, including the last word of the text.
        assert_eq!(at(&mut input, &mut cx, "abc", 3), (0, 3));
        assert_eq!(at(&mut input, &mut cx, "abc def\n", 5), (4, 7));
    }
}

#[cfg(test)]
mod keyboard_edit_tests {
    use super::*;
    use std::cell::RefCell;
    use crate::makepad_draw::{
        event::{TouchPoint, TouchUpdateEvent},
        text::{font::FontId, fonts::Fonts, loader::{FontDefinition, FontFamilyDefinition}},
    };

    pub(super) fn editor() -> (Cx, TextInput) {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut fonts = Fonts::new(&mut cx, Default::default());
        let font = FontId::from("keyboard-edit-test");
        fonts.define_font(font, FontDefinition {
            data: std::sync::Arc::new(include_bytes!("../resources/LiberationMono-Regular.ttf").to_vec()),
            index: 0, variations: Vec::new(), ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0,
        });
        fonts.define_font_family(0.into(), FontFamilyDefinition { font_ids: vec![font] });
        cx.set_global(Rc::new(RefCell::new(fonts)));
        let mut input = TextInput::new(&mut cx);
        input.draw_text.text_style.font_size = 12.0;
        input.draw_text.font_scale = 1.0;
        input.layout_metrics = Some(TextInputLayoutMetrics {
            font_revision: cx.get_global::<Rc<RefCell<Fonts>>>().borrow().revision(),
            font_family: input.draw_text.text_style.font_family.clone(),
            font_size: 12.0, line_spacing: input.draw_text.text_style.line_spacing,
            font_scale: 1.0, max_width: None, wrap: false, align_x: 0.0, align_y: 0.0,
        });
        (cx, input)
    }

    fn enter(cx: &mut Cx, input: &mut TextInput, mobile: bool, shift: bool) -> Vec<TextInputAction> {
        let uid = input.widget_uid();
        cx.capture_actions(|cx| input.handle_return(
            cx, KeyModifiers { shift, ..Default::default() }, mobile, &Scope::empty(),
        )).filter_widget_actions_cast::<TextInputAction>(uid).collect()
    }

    #[test]
    fn multiline_mobile_enter_replaces_selection_once_and_retains_editor_state() {
        for shift in [false, true] {
            let (mut cx, mut input) = editor();
            input.set_is_multiline(&mut cx, true);
            // Even a desktop submit composer must remain an editor on mobile.
            input.return_key_submits = true;
            input.set_text(&mut cx, "앞 selected 뒤");
            input.set_selection(&mut cx, Selection {
                anchor: Cursor { index: "앞 ".len(), prefer_next_row: false },
                cursor: Cursor { index: "앞 selected".len(), prefer_next_row: false },
            });
            input.ime_composing = true;
            let actions = enter(&mut cx, &mut input, true, shift);
            assert!(matches!(actions.as_slice(), [TextInputAction::Changed(text)] if text == "앞 \n 뒤"));
            assert_eq!(input.text, "앞 \n 뒤");
            assert_eq!(input.selection.anchor.index, "앞 \n".len());
            assert_eq!(input.selection.cursor.index, "앞 \n".len());
            assert!(input.ime_composing);
            assert!(input.undo(&mut cx));
            assert_eq!(input.text, "앞 selected 뒤");
            assert_eq!(input.selected_text(), "selected");
            assert!(!input.undo(&mut cx));
        }
    }

    #[test]
    fn single_line_enter_and_shift_enter_return_without_editing() {
        for mobile in [false, true] {
            for shift in [false, true] {
                let (mut cx, mut input) = editor();
                input.set_text(&mut cx, "draft");
                input.set_cursor(&mut cx, Cursor { index: 2, prefer_next_row: false }, false);
                let actions = enter(&mut cx, &mut input, mobile, shift);
                assert!(matches!(actions.as_slice(), [TextInputAction::Returned(text, modifiers)]
                    if text == "draft" && modifiers.shift == shift));
                assert_eq!(input.text, "draft");
                assert_eq!(input.selection.cursor.index, 2);
                assert!(!input.undo(&mut cx));
            }
        }
    }

    #[test]
    fn desktop_multiline_submit_is_explicit_and_shift_enter_still_edits() {
        for submit in [false, true] {
            for shift in [false, true] {
                let (mut cx, mut input) = editor();
                input.set_is_multiline(&mut cx, true);
                input.return_key_submits = submit;
                input.set_text(&mut cx, "draft");
                input.set_cursor(&mut cx, Cursor { index: 5, prefer_next_row: false }, false);
                let actions = enter(&mut cx, &mut input, false, shift);
                if submit && !shift {
                    assert!(matches!(actions.as_slice(), [TextInputAction::Returned(text, _)] if text == "draft"));
                    assert_eq!(input.text, "draft");
                    assert_eq!(input.selection.cursor.index, 5);
                } else {
                    assert!(matches!(actions.as_slice(), [TextInputAction::Changed(text)] if text == "draft\n"));
                    assert_eq!(input.text, "draft\n");
                    assert_eq!(input.selection.cursor.index, 6);
                }
            }
        }
    }

    #[test]
    fn multiline_read_only_return_does_not_mutate_or_submit() {
        let (mut cx, mut input) = editor();
        input.set_is_multiline(&mut cx, true);
        input.set_is_read_only(&mut cx, true);
        input.set_text(&mut cx, "draft");
        for mobile in [false, true] {
            for shift in [false, true] {
                assert!(enter(&mut cx, &mut input, mobile, shift).is_empty());
                assert_eq!(input.text, "draft");
                assert!(!input.undo(&mut cx));
            }
        }
    }

    #[test]
    fn bounded_editor_pan_keeps_draft_and_composition_and_yields_at_an_edge() {
        let (mut cx, mut input) = editor();
        input.set_is_multiline(&mut cx, true);
        input.set_text(&mut cx, "첫 줄\n둘째 줄\n마지막 줄");
        input.set_cursor(&mut cx, Cursor { index: input.text.len(), prefer_next_row: false }, false);
        input.text_scroll_max.y = 200.0;
        input.ime_composing = true;
        let selection = input.selection();
        for (y, expected, panning) in [(200.0, 0.0, false), (0.0, 100.0, true)] {
            input.touch_scroll.begin(dvec2(20.0, 100.0), 0.0, true);
            let event = Event::TouchUpdate(TouchUpdateEvent {
                time: 0.1, cancelled: false, window_id: WindowId(0, 0),
                modifiers: KeyModifiers::default(),
                touches: vec![TouchPoint {
                    state: TouchState::Move, abs: dvec2(20.0, y), time: 0.1, uid: 1,
                    rotation_angle: 0.0, force: 1.0, radius: DVec2::default(),
                    handled: Default::default(), sweep_lock: Default::default(),
                }],
            });
            let hit = Hit::FingerMove(FingerMoveEvent {
                window_id: WindowId(0, 0), abs: dvec2(20.0, y), digit_id: DigitId::default(),
                device: DigitDevice::Touch { uid: 1 }, tap_count: 1,
                modifiers: KeyModifiers::default(), time: 0.1,
                abs_start: dvec2(20.0, 100.0), rect: Rect::default(), is_over: true,
            });
            input.handle_text_scroll(&mut cx, &event, &hit);
            assert_eq!(input.text_scroll.y, expected);
            assert_eq!(input.touch_scroll.is_panning(), panning);
            assert_eq!(input.text, "첫 줄\n둘째 줄\n마지막 줄");
            assert_eq!(input.selection().anchor, selection.anchor);
            assert_eq!(input.selection().cursor, selection.cursor);
            assert!(input.ime_composing);
        }
        assert!(!input.reveal_cursor);
    }

    #[test]
    fn keyboard_viewport_resize_reveals_caret_without_resetting_draft_or_ime() {
        let (mut cx, mut input) = editor();
        input.set_is_multiline(&mut cx, true);
        let draft = "첫 번째 줄입니다\n두 번째 줄입니다\n세 번째 줄입니다\n마지막 줄입니다";
        input.set_text(&mut cx, draft);
        input.set_cursor(&mut cx, Cursor { index: draft.len(), prefer_next_row: false }, false);
        input.create_or_extend_edit_group(EditKind::Other);
        input.apply_edit(&mut cx, Edit { start: draft.len(), end: draft.len(), replace_with: " 한".into() });
        input.ime_composing = true;
        let selection = input.selection();
        for viewport in [dvec2(200.0, 240.0), dvec2(200.0, 30.0), dvec2(100.0, 48.0), dvec2(200.0, 240.0)] {
            input.update_text_layout(&mut cx, Some(viewport.x as f32), true);
            let size = input.laidout_text.as_ref().unwrap().size_in_lpxs * input.text_scale();
            input.update_text_scroll(viewport, dvec2(size.width as f64, size.height as f64), true);
            let caret = input.caret_rect(input.cursor(), DVec2::default());
            assert!(caret.pos.y >= input.text_scroll.y - 0.01);
            assert!(caret.pos.y + caret.size.y <= input.text_scroll.y + viewport.y + 0.01);
            assert_eq!(input.text, format!("{draft} 한"));
            assert_eq!(input.selection().anchor, selection.anchor);
            assert_eq!(input.selection().cursor, selection.cursor);
            assert!(input.ime_composing);
        }
        assert!(input.undo(&mut cx));
        assert_eq!(input.text, draft);
    }

    #[test]
    fn unchanged_editor_viewport_respects_manual_scroll_until_typing() {
        let (mut cx, mut input) = editor();
        input.set_is_multiline(&mut cx, true);
        input.set_text(&mut cx, "one\ntwo\nthree\nfour\nfive");
        input.set_cursor(&mut cx, Cursor { index: input.text.len(), prefer_next_row: false }, false);
        input.update_text_layout(&mut cx, Some(120.0), true);
        let size = input.laidout_text.as_ref().unwrap().size_in_lpxs * input.text_scale();
        let viewport = dvec2(120.0, 24.0);
        let content = dvec2(size.width as f64, size.height as f64);
        input.update_text_scroll(viewport, content, true);
        assert!(input.text_scroll.y > 0.0);
        input.text_scroll.y = 0.0;
        input.update_text_scroll(viewport, content, true);
        assert_eq!(input.text_scroll.y, 0.0);
        let end = input.text.len();
        input.create_or_extend_edit_group(EditKind::Other);
        input.apply_edit(&mut cx, Edit { start: end, end, replace_with: "!".into() });
        input.update_text_layout(&mut cx, Some(120.0), true);
        input.update_text_scroll(viewport, content, true);
        assert!(input.text_scroll.y > 0.0);
    }

    #[test]
    fn vertical_navigation_after_edit_uses_new_rows_before_paint() {
        let (mut cx, mut input) = editor();
        input.set_is_multiline(&mut cx, true);
        input.set_text(&mut cx, "ab\ncd");
        input.set_cursor(&mut cx, Cursor { index: 1, prefer_next_row: false }, false);
        input.create_or_extend_edit_group(EditKind::Other);
        input.apply_edit(&mut cx, Edit { start: 1, end: 1, replace_with: "x\ny".into() });
        input.move_cursor_down(&mut cx, false).unwrap();
        assert_eq!((input.selection.anchor.index, input.selection.cursor.index), (7, 7));
        input.move_cursor_up(&mut cx, true).unwrap();
        assert_eq!(input.selected_text(), "b\nc");
        assert_eq!(input.text, "ax\nyb\ncd");

        assert!(input.undo(&mut cx));
        input.move_cursor_down(&mut cx, false).unwrap();
        assert_eq!((input.text.as_str(), input.selection.cursor.index), ("ab\ncd", 4));
        assert!(input.redo(&mut cx));
        input.move_cursor_up(&mut cx, false).unwrap();
        assert_eq!((input.text.as_str(), input.selection.cursor.index), ("ax\nyb\ncd", 1));
    }

    #[test]
    fn multiline_edits_before_paint_reflow_with_current_viewport_and_undo_group() {
        let (mut cx, mut input) = editor();
        input.set_is_multiline(&mut cx, true);
        input.layout.flow = Flow::RightWrap;
        input.set_text(&mut cx, "head\nbody\ntrailing text");
        input.set_cursor(&mut cx, Cursor { index: 5, prefer_next_row: true }, false);
        let old = input.retained_text_layout(&mut cx, Some(80.0));
        for value in ["한글 ", "a\u{301}\n"] {
            assert!(input.insert_text(&mut cx, value.into(), false));
        }
        for width in [80.0, 40.0, 300.0] {
            let actual = input.retained_text_layout(&mut cx, Some(width));
            let fresh = input.text_layout(&mut cx, input.text_ref(), Some(width));
            assert_eq!(actual.size_in_lpxs, fresh.size_in_lpxs);
            assert_eq!(actual.text.as_str(), "head\n한글 a\u{301}\nbody\ntrailing text");
            assert_eq!(actual.rows.last().unwrap().text.start_in_parent(),
                fresh.rows.last().unwrap().text.start_in_parent());
        }
        assert!(input.undo(&mut cx));
        assert_eq!(input.retained_text_layout(&mut cx, Some(80.0)).text, old.text);
        assert!(input.redo(&mut cx));
        assert_eq!(input.retained_text_layout(&mut cx, Some(80.0)).text.as_str(), "head\n한글 a\u{301}\nbody\ntrailing text");
    }

    #[test]
    fn scaled_editor_measurement_wrap_and_caret_hit_testing_agree() {
        let (mut cx, mut input) = editor();
        input.set_is_multiline(&mut cx, true);
        input.layout.flow = Flow::RightWrap;
        input.set_text(&mut cx, "ab cd ef gh ij kl");
        let unscaled = input.text_layout(&mut cx, &input.text, Some(40.0));
        input.draw_text.font_scale = 2.0;
        let measured = input.retained_text_layout(&mut cx, Some(80.0));
        input.update_text_layout(&mut cx, Some(80.0), true);
        let painted = input.laidout_text.as_ref().unwrap().clone();
        assert!(Rc::ptr_eq(&measured, &painted));
        assert_eq!(painted.rows.len(), unscaled.rows.len());
        assert!(painted.rows.len() > 1);
        for (row, original) in painted.rows.iter().zip(&unscaled.rows) {
            assert_eq!(row.text.as_str(), original.text.as_str());
            assert!(row.width_in_lpxs * input.text_scale() <= 80.01);
        }
        for index in 0..=input.text.len() {
            let cursor = Cursor { index, prefer_next_row: true };
            let caret = input.caret_rect(cursor, DVec2::default());
            let center = caret.pos + caret.size * 0.5;
            assert_eq!(input.point_in_lpxs_to_cursor(Point::new(center.x as f32, center.y as f32)).unwrap().index, index);
            assert_eq!(input.position_to_cursor(input.cursor_to_position(cursor).unwrap()).unwrap().index, index);
        }
        // The placeholder uses this same viewport-space width conversion.
        let placeholder = input.text_layout(&mut cx, "ab cd ef gh ij kl", Some(80.0));
        assert_eq!(placeholder.size_in_lpxs, painted.size_in_lpxs);
        assert!(placeholder.rows.iter().map(|r| &r.text).eq(painted.rows.iter().map(|r| &r.text)));
    }

    #[test]
    fn font_family_replacement_refreshes_retained_editor_without_resetting_ime() {
        let (mut cx, mut input) = editor();
        input.set_text(&mut cx, "WWWW iiiii");
        input.set_cursor(&mut cx, Cursor { index: 4, prefer_next_row: false }, false);
        input.ime_composing = true;
        input.ensure_text_layout(&mut cx).unwrap();
        let old = input.laidout_text.as_ref().unwrap().clone();
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        {
            let mut fonts = fonts.borrow_mut();
            let font = FontId::from("replacement-test");
            fonts.define_font(font, FontDefinition {
                data: std::sync::Arc::new(include_bytes!("../resources/NotoSans-Regular.ttf").to_vec()),
                index: 0, variations: Vec::new(), ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0,
            });
            fonts.redefine_font_family(0.into(), FontFamilyDefinition { font_ids: vec![font] });
        }
        let measured = input.retained_text_layout(&mut cx, None);
        input.ensure_text_layout(&mut cx).unwrap();
        let painted = input.laidout_text.as_ref().unwrap();
        assert!(!Rc::ptr_eq(&old, painted));
        assert!(Rc::ptr_eq(&measured, painted));
        assert_ne!(old.size_in_lpxs.width, painted.size_in_lpxs.width);
        assert!(input.ime_composing);
        assert_eq!(input.selection.cursor.index, 4);
        assert_eq!(input.text, "WWWW iiiii");
    }

    pub(super) fn native_key(cx: &mut Cx, input: &mut TextInput, key: KeyCode, modifiers: KeyModifiers, apple: bool) {
        if let Some(command) = TextInputKeyCommand::resolve(key, modifiers, apple) {
            input.handle_edit_key(cx, command, modifiers.shift, &Scope::empty());
        }
    }

    #[test]
    fn native_word_keys_select_delete_and_undo_unicode() {
        for apple in [false, true] {
            let (mut cx, mut input) = editor();
            let word = KeyModifiers { alt: apple, control: !apple, ..Default::default() };
            input.set_text(&mut cx, "한글 cafe\u{301} 👩‍💻 tail");
            native_key(&mut cx, &mut input, KeyCode::ArrowRight, word, apple);
            assert_eq!(input.cursor().index, if apple { "한글".len() } else { "한글 ".len() });
            input.set_cursor(&mut cx, Cursor { index: "한글 cafe\u{301}".len(), prefer_next_row: false }, false);
            native_key(&mut cx, &mut input, KeyCode::ArrowLeft, KeyModifiers { shift: true, ..word }, apple);
            assert_eq!(input.selected_text(), "cafe\u{301}");
            native_key(&mut cx, &mut input, KeyCode::Backspace, word, apple);
            assert_eq!(input.text, "한글  👩‍💻 tail");
            assert!(input.undo(&mut cx));
            assert_eq!(input.selected_text(), "cafe\u{301}");
            assert!(input.redo(&mut cx));
            assert_eq!(input.text, "한글  👩‍💻 tail");
            input.set_text(&mut cx, "한글 👩‍💻");
            input.set_cursor(&mut cx, Cursor { index: input.text.len(), prefer_next_row: false }, false);
            native_key(&mut cx, &mut input, KeyCode::Backspace, word, apple);
            assert_eq!(input.text, "한글 ");
            assert!(input.undo(&mut cx));
            assert_eq!(input.text, "한글 👩‍💻");
            native_key(&mut cx, &mut input, KeyCode::ArrowLeft, KeyModifiers::default(), apple);
            assert_eq!(input.cursor().index, "한글 ".len());
            native_key(&mut cx, &mut input, KeyCode::Delete, word, apple);
            assert_eq!(input.text, "한글 ");
        }
    }

    #[test]
    fn native_line_document_selection_and_deletion() {
        for apple in [false, true] {
            let (mut cx, mut input) = editor();
            input.set_is_multiline(&mut cx, true);
            input.set_text(&mut cx, "first\n한글 text\nlast");
            input.set_cursor(&mut cx, Cursor { index: "first\n한글".len(), prefer_next_row: false }, false);
            let line = KeyModifiers { logo: apple, ..Default::default() };
            native_key(&mut cx, &mut input, if apple { KeyCode::ArrowLeft } else { KeyCode::Home }, line, apple);
            assert_eq!(input.cursor().index, "first\n".len());
            native_key(&mut cx, &mut input, if apple { KeyCode::ArrowRight } else { KeyCode::End },
                KeyModifiers { shift: true, ..line }, apple);
            assert_eq!(input.selected_text(), "한글 text");
            native_key(&mut cx, &mut input, KeyCode::ArrowLeft, KeyModifiers::default(), apple);
            assert_eq!(input.cursor().index, "first\n".len());
            let document = KeyModifiers { logo: apple, control: !apple, ..Default::default() };
            native_key(&mut cx, &mut input, if apple { KeyCode::ArrowDown } else { KeyCode::End }, document, apple);
            assert_eq!(input.cursor().index, input.text.len());
            native_key(&mut cx, &mut input, if apple { KeyCode::ArrowUp } else { KeyCode::Home },
                KeyModifiers { shift: true, ..document }, apple);
            assert_eq!(input.selected_text(), "first\n한글 text\nlast");
        }
        let (mut cx, mut input) = editor();
        input.set_is_multiline(&mut cx, true);
        input.set_text(&mut cx, "first\n한글 text\nlast");
        input.set_cursor(&mut cx, Cursor { index: "first\n한글".len(), prefer_next_row: false }, false);
        let command = KeyModifiers { logo: true, ..Default::default() };
        native_key(&mut cx, &mut input, KeyCode::Backspace, command, true);
        assert_eq!(input.text, "first\n text\nlast");
        native_key(&mut cx, &mut input, KeyCode::Delete, command, true);
        assert_eq!(input.text, "first\n\nlast");
        assert!(input.undo(&mut cx));
        assert_eq!(input.text, "first\n text\nlast");
        assert!(input.undo(&mut cx));
        assert_eq!(input.text, "first\n한글 text\nlast");
    }

    #[test]
    fn native_edit_keys_preserve_ime_readonly_password_and_reserved_chords() {
        let (mut cx, mut input) = editor();
        let draft = "한글 secret";
        let ctrl = KeyModifiers { control: true, ..Default::default() };
        input.set_text(&mut cx, draft);
        input.set_cursor(&mut cx, Cursor { index: draft.len(), prefer_next_row: false }, false);
        for apple in [false, true] {
            for modifiers in [
                KeyModifiers { control: true, alt: true, ..Default::default() },
                KeyModifiers { control: true, logo: true, ..Default::default() },
            ] {
                for key in [KeyCode::ArrowLeft, KeyCode::ArrowRight, KeyCode::Home, KeyCode::Backspace, KeyCode::Delete] {
                    native_key(&mut cx, &mut input, key, modifiers, apple);
                    assert_eq!((input.text.as_str(), input.cursor().index), (draft, draft.len()));
                }
            }
        }
        input.ime_composing = true;
        native_key(&mut cx, &mut input, KeyCode::ArrowLeft, ctrl, false);
        native_key(&mut cx, &mut input, KeyCode::Backspace, ctrl, false);
        assert_eq!((input.text.as_str(), input.cursor().index), (draft, draft.len()));
        input.ime_composing = false;
        input.set_is_read_only(&mut cx, true);
        native_key(&mut cx, &mut input, KeyCode::Backspace, ctrl, false);
        assert_eq!(input.text, draft);
        native_key(&mut cx, &mut input, KeyCode::ArrowLeft, ctrl, false);
        assert_eq!(input.cursor().index, "한글 ".len());
        input.set_is_read_only(&mut cx, false);
        input.set_is_password(&mut cx, true);
        input.set_cursor(&mut cx, Cursor { index: draft.len(), prefer_next_row: false }, false);
        native_key(&mut cx, &mut input, KeyCode::ArrowLeft, KeyModifiers { shift: true, ..ctrl }, false);
        assert_eq!(input.selected_text(), draft);
        assert!(!input.text_action_capabilities().copy);
        native_key(&mut cx, &mut input, KeyCode::Backspace, ctrl, false);
        assert_eq!(input.text, "");
        assert!(input.undo(&mut cx));
        assert_eq!(input.text, draft);
    }

    #[test]
    fn native_word_delete_preserves_crlf_graphemes() {
        let (mut cx, mut input) = editor();
        input.set_text(&mut cx, "한글\r\n👩‍💻");
        let ctrl = KeyModifiers { control: true, ..Default::default() };
        native_key(&mut cx, &mut input, KeyCode::Delete, ctrl, false);
        assert_eq!(input.text, "\r\n👩‍💻");
        native_key(&mut cx, &mut input, KeyCode::Delete, ctrl, false);
        assert_eq!(input.text, "👩‍💻");
        assert!(input.undo(&mut cx));
        assert_eq!(input.text, "\r\n👩‍💻");
    }
}