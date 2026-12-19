//! Owner-bound text commands. Android paints the system toolbar. Other hosts
//! paint this geometry above their content without taking the editor's focus.
use super::{
    Event, KeyCode, TextActionCapabilities, TextActionsAnchor, TextActionsRequest,
    TextClipboardEvent, TextInputEvent, TextInteraction, TouchState,
};
use crate::{
    area::{Area, InstanceArea},
    cursor::MouseCursor,
    cx::Cx,
    makepad_math::{dvec2, DVec2, Rect},
    window::WindowId,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextMenuCommand {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

impl TextActionCapabilities {
    fn commands(self) -> impl Iterator<Item = TextMenuCommand> {
        use TextMenuCommand::*;
        [
            self.cut.then_some(Cut),
            self.copy.then_some(Copy),
            (self.paste && !cfg!(target_arch = "wasm32")).then_some(Paste),
            self.select_all.then_some(SelectAll),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TextMenu {
    pub bounds: Rect,
    pub active: Option<TextMenuCommand>,
    capabilities: TextActionCapabilities,
    horizontal: bool,
}

impl TextMenu {
    fn layout(
        view: Rect,
        anchor: Rect,
        caps: TextActionCapabilities,
        horizontal: bool,
    ) -> Option<Self> {
        let count = caps.commands().count() as f64;
        if count == 0.0 || view.size.x <= 0.0 || view.size.y <= 0.0 {
            return None;
        }
        let mut size = if horizontal {
            dvec2(90.0 * count, 44.0)
        } else {
            dvec2(174.0, 34.0 * count)
        };
        size.x = size.x.min(view.size.x);
        size.y = size.y.min(view.size.y);
        let mut pos = anchor.pos;
        if horizontal {
            pos.x += (anchor.size.x - size.x) * 0.5;
            pos.y -= size.y + 8.0;
            if pos.y < view.pos.y {
                pos.y = anchor.pos.y + anchor.size.y + 24.0;
            }
        } else if pos.y + size.y > view.pos.y + view.size.y {
            pos.y -= size.y;
        }
        pos.x = view.pos.x.max(pos.x.min(view.pos.x + view.size.x - size.x));
        pos.y = view.pos.y.max(pos.y.min(view.pos.y + view.size.y - size.y));
        Some(Self {
            bounds: Rect { pos, size },
            active: None,
            capabilities: caps,
            horizontal,
        })
    }

    pub fn items(self) -> impl Iterator<Item = (TextMenuCommand, Rect)> {
        let count = self.capabilities.commands().count() as f64;
        let mut size = self.bounds.size;
        let stride = if self.horizontal {
            size.x /= count;
            dvec2(size.x, 0.0)
        } else {
            size.y /= count;
            dvec2(0.0, size.y)
        };
        self.capabilities
            .commands()
            .enumerate()
            .map(move |(i, command)| {
                (
                    command,
                    Rect {
                        pos: self.bounds.pos + stride * i as f64,
                        size,
                    },
                )
            })
    }

    fn hit(self, point: DVec2) -> Option<TextMenuCommand> {
        self.items()
            .find(|(_, rect)| rect.contains(point))
            .map(|(command, _)| command)
    }
}

/// Read the clipboard through the host, then return the token with the result.
#[derive(Clone, Copy, Debug)]
pub struct TextMenuPaste(pub u64);

#[derive(Default)]
pub(crate) struct TextMenuState {
    anchor: Option<Rect>,
    menu: Option<TextMenu>,
    pointer: Option<DVec2>,
    pressed: Option<(Option<u64>, TextMenuCommand)>,
    awaiting_paste: bool,
}

impl Cx {
    pub fn show_text_context_menu(
        &mut self,
        owner: Area,
        abs: DVec2,
        caps: TextActionCapabilities,
    ) {
        if TextInteraction::is_mobile() || caps.commands().next().is_none() {
            return;
        }
        self.claim_text_selection(owner);
        if !owner.is_valid(self) || self.keyboard.next_key_focus != owner {
            return;
        }
        self.keyboard
            .show_text_actions(owner, TextActionsAnchor::Point(abs), caps);
        self.keyboard.text_menu.pointer = Some(abs);
        self.keyboard.text_menu.anchor = Some(Rect {
            pos: abs,
            size: DVec2::default(),
        });
        owner.redraw(self);
    }

    pub(crate) fn text_action_rect(&self, request: TextActionsRequest) -> Option<Rect> {
        let clip = request.area.clipped_rect(self);
        if clip.size.x <= 0.0 || clip.size.y <= 0.0 {
            return None;
        }
        let rect = match request.anchor {
            TextActionsAnchor::Point(pos) => {
                return Some(Rect {
                    pos,
                    size: DVec2::default(),
                })
            }
            TextActionsAnchor::Rect(relative) => {
                relative.translate(self.text_handle_screen_rect(request.area).pos)
            }
            TextActionsAnchor::Area(area) => {
                if !area.is_valid(self) {
                    return None;
                }
                if let Area::Instance(instance) = area {
                    let item =
                        &self.draw_lists[instance.draw_list_id].draw_items[instance.draw_item_id];
                    let shader = item.draw_call()?.draw_shader;
                    let stride = self.draw_shaders[shader.draw_shader_id]
                        .mapping
                        .instances
                        .total_slots;
                    return (0..instance.instance_count).find_map(|index| {
                        let part = Area::Instance(InstanceArea {
                            instance_offset: instance.instance_offset + index * stride,
                            instance_count: 1,
                            ..instance
                        });
                        let rect = part
                            .clipped_rect(self)
                            .clip((clip.pos, clip.pos + clip.size));
                        (rect.size.x > 0.0 && rect.size.y > 0.0).then_some(rect)
                    });
                }
                area.clipped_rect(self)
            }
        }
        .clip((clip.pos, clip.pos + clip.size));
        (rect.size.x > 0.0 && rect.size.y > 0.0).then_some(rect)
    }

    fn text_menu_owner_valid(&self, owner: Area) -> bool {
        owner.is_valid(self)
            && self.has_key_focus(owner)
            && self.keyboard.next_key_focus == owner
            && self.keyboard.text_selection == owner
    }

    // The shell paints while its enclosing turtle is still open. At that
    // point even a fully visible editor can have a provisional zero clip.
    pub(crate) fn finish_text_menu_layout(&mut self) {
        if cfg!(target_os = "android") {
            return;
        }
        let Some(request) = self.keyboard.text_actions else {
            return;
        };
        let anchor = self
            .text_menu_owner_valid(request.area)
            .then(|| self.text_action_rect(request))
            .flatten();
        if anchor.is_none() {
            self.hide_text_actions(request.area);
        } else if self.keyboard.text_menu.anchor != anchor {
            self.keyboard.text_menu.anchor = anchor;
            request.area.redraw(self);
        }
    }

    pub fn text_menu_for_window(&mut self, window: WindowId, viewport: Rect) -> Option<TextMenu> {
        if cfg!(target_os = "android") || self.keyboard.text_menu.awaiting_paste {
            return None;
        }
        let request = self.keyboard.text_actions?;
        if self.area_window_id(request.area) != Some(window) {
            return None;
        }
        let mut menu = TextMenu::layout(
            viewport,
            self.keyboard.text_menu.anchor?,
            request.capabilities,
            TextInteraction::is_mobile(),
        )?;
        menu.active = self
            .keyboard
            .text_menu
            .menu
            .and_then(|previous| previous.active);
        self.keyboard.text_menu.menu = Some(menu);
        Some(menu)
    }

    pub fn complete_text_menu_paste(&mut self, token: u64, text: Option<&str>) -> Option<Event> {
        let request = self.keyboard.text_actions?;
        if request.token != token || !self.keyboard.text_menu.awaiting_paste {
            return None;
        }
        self.hide_text_actions(request.area);
        if !request.capabilities.paste || !self.text_menu_owner_valid(request.area) {
            return None;
        }
        Some(Event::TextInput(TextInputEvent {
            input: text.filter(|text| !text.is_empty())?.to_owned(),
            replace_last: false,
            was_paste: true,
        }))
    }

    fn run_text_menu_command(&mut self, request: TextActionsRequest, command: TextMenuCommand) {
        use TextMenuCommand::*;
        if !request.capabilities.commands().any(|c| c == command) {
            return;
        }
        if command == Paste {
            self.keyboard.text_menu = TextMenuState {
                awaiting_paste: true,
                ..Default::default()
            };
            request.area.redraw(self);
            self.action(TextMenuPaste(request.token));
            return;
        }
        self.hide_text_actions(request.area);
        if command == SelectAll {
            self.call_event_handler(&Event::TextSelectAll);
        } else {
            let response = std::rc::Rc::new(std::cell::RefCell::new(None));
            let clipboard = TextClipboardEvent {
                response: response.clone(),
            };
            let event = if command == Cut {
                Event::TextCut(clipboard)
            } else {
                Event::TextCopy(clipboard)
            };
            self.call_event_handler(&event);
            if let Some(text) = response.take() {
                self.platform_ops
                    .push(crate::cx_api::CxOsOp::CopyToClipboard(text));
            }
        }
    }

    /// Consume menu gestures before outside-tap dismissal or a second editor can
    /// take focus. A paste request is invalidated by subsequent input as well.
    pub(crate) fn route_text_menu_event(&mut self, event: &Event) -> bool {
        if cfg!(target_os = "android") {
            return false;
        }
        let Some(request) = self.keyboard.text_actions else {
            return false;
        };
        let owner = request.area;
        if !self.text_menu_owner_valid(owner) {
            self.hide_text_actions(owner);
            return false;
        }
        let window = self.area_window_id(owner);
        let menu = self.keyboard.text_menu.menu;
        let pressed = self.keyboard.text_menu.pressed;
        let hit = |point| menu.and_then(|menu| menu.hit(point));
        let mut active = None;
        let mut activate = None;
        match event {
            Event::MouseDown(e) => {
                if window == Some(e.window_id) && e.button.is_primary() {
                    active = hit(e.abs);
                }
                self.keyboard.text_menu.pressed = active.map(|command| (None, command));
                if active.is_none() {
                    self.hide_text_actions(owner);
                    return false;
                }
            }
            Event::MouseMove(e) if window == Some(e.window_id) => {
                active = hit(e.abs);
                if active.is_some() {
                    self.set_cursor(MouseCursor::Default);
                }
                // A redraw replays hover at the last mouse position. Do not
                // replace a keyboard choice until the pointer actually moves.
                if self.keyboard.text_menu.pointer.replace(e.abs) == Some(e.abs) {
                    return active.is_some() || pressed.is_some();
                }
            }
            Event::MouseUp(e) if e.button.is_primary() && matches!(pressed, Some((None, _))) => {
                self.keyboard.text_menu.pressed = None;
                if window == Some(e.window_id) {
                    activate = hit(e.abs).filter(|c| Some((None, *c)) == pressed);
                }
            }
            Event::TouchUpdate(update) => {
                if let Some((Some(uid), command)) = pressed {
                    if update.cancelled || update.touches.len() != 1 {
                        self.hide_text_actions(owner);
                        return true;
                    }
                    let touch = &update.touches[0];
                    if touch.uid != uid {
                        return true;
                    }
                    active = hit(touch.abs).filter(|c| *c == command);
                    if matches!(touch.state, TouchState::Stop) {
                        self.keyboard.text_menu.pressed = None;
                        activate = active;
                    }
                } else if let Some(touch) = update
                    .touches
                    .iter()
                    .find(|t| matches!(t.state, TouchState::Start))
                {
                    if window == Some(update.window_id)
                        && update.touches.len() == 1
                        && !update.cancelled
                    {
                        active = hit(touch.abs);
                    }
                    self.keyboard.text_menu.pressed =
                        active.map(|command| (Some(touch.uid), command));
                    if active.is_none() {
                        self.hide_text_actions(owner);
                        return false;
                    }
                } else {
                    return false;
                }
            }
            Event::LongPress(_) if pressed.is_some() => return true,
            Event::KeyDown(key) if self.keyboard_event_is_for_area(event, owner) => {
                if let Some(menu) = menu {
                    match key.key_code {
                        KeyCode::ArrowDown
                        | KeyCode::ArrowRight
                        | KeyCode::ArrowUp
                        | KeyCode::ArrowLeft => {
                            let n = menu.capabilities.commands().count();
                            let pos = menu
                                .capabilities
                                .commands()
                                .position(|c| Some(c) == menu.active);
                            let next =
                                if matches!(key.key_code, KeyCode::ArrowUp | KeyCode::ArrowLeft) {
                                    (pos.unwrap_or(0) + n - 1) % n
                                } else {
                                    pos.map_or(0, |i| (i + 1) % n)
                                };
                            active = menu.capabilities.commands().nth(next);
                        }
                        KeyCode::ReturnKey | KeyCode::NumpadEnter => activate = menu.active,
                        _ => {
                            self.hide_text_actions(owner);
                            return key.key_code == KeyCode::Escape;
                        }
                    }
                } else {
                    self.hide_text_actions(owner);
                    return key.key_code == KeyCode::Escape;
                }
            }
            Event::AppLostFocus
            | Event::Background
            | Event::Pause
            | Event::Scroll(_)
            | Event::TextInput(_)
            | Event::TextCut(_)
            | Event::TextIme(_)
            | Event::TextSelectAll => {
                self.hide_text_actions(owner);
                return false;
            }
            _ => return false,
        }
        if let Some(command) = activate {
            self.run_text_menu_command(request, command);
        } else if let Some(menu) = &mut self.keyboard.text_menu.menu {
            if menu.active != active {
                menu.active = active;
                owner.redraw(self);
            }
        }
        !matches!(event, Event::MouseMove(_)) || active.is_some() || pressed.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_items_stay_inside_the_view_and_exclude_disallowed_edits() {
        let view = Rect {
            pos: dvec2(5.0, 40.0),
            size: dvec2(260.0, 160.0),
        };
        for horizontal in [false, true] {
            for pos in [view.pos, view.pos + view.size] {
                let caps = TextActionCapabilities {
                    copy: true,
                    select_all: true,
                    ..Default::default()
                };
                let menu = TextMenu::layout(
                    view,
                    Rect {
                        pos,
                        size: dvec2(0.0, 18.0),
                    },
                    caps,
                    horizontal,
                )
                .unwrap();
                assert_eq!(
                    menu.bounds.clip((view.pos, view.pos + view.size)),
                    menu.bounds
                );
                let mut commands = menu
                    .items()
                    .map(|(_, rect)| menu.hit(rect.center()).unwrap());
                assert_eq!(commands.next(), Some(TextMenuCommand::Copy));
                assert_eq!(commands.next(), Some(TextMenuCommand::SelectAll));
                assert_eq!(commands.next(), None);
            }
        }
    }
}
