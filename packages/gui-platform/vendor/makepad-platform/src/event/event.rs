use {
    std::{
        rc::Rc,
        cell::{Cell, RefCell},
        collections::{HashSet, HashMap}
    },
    crate::{
        //makepad_live_compiler::LiveEditEvent,
        makepad_live_id::LiveId,
        cx::Cx,
        area::Area,
        //midi::{Midi1InputData, MidiInputInfo},
        event::{
            finger::*,
            keyboard::*,
            window::*,
            xr::*,
            drag_drop::*,
            designer::*,
            network::*,
            video_playback::*,
        },
        action::ActionsBuf,
        animator::Ease,
        audio::AudioDevicesEvent,
        midi::MidiPortsEvent,
        video::VideoInputsEvent,
        draw_list::{CxDrawListPool, DrawListId},
    },
};

/// Events that can be sent between the Makepad framework and the application.
#[derive(Debug)]
pub enum Event {
    /// The application has just been created.
    ///
    /// * This event is always sent exactly once (before any other event)
    ///   at the very beginning of the application lifecycle.
    /// * This is a good point for one-time initialization of application state, resources, tasks, etc.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onCreate`]                |
    /// | others   | coming soon...              |
    ///
    /// [`onCreate`]: https://developer.android.com/reference/android/app/Activity#onCreate(android.os.Bundle)
    Startup,
    /// The application is being shut down is about to close and be destroyed.
    ///
    /// * This event may not be sent at all, so you should not rely on it.
    ///   * For example, some mobile platforms do not always send this event when closing the app.
    ///   * Desktop platforms do typically send this event when the user closes the application.
    /// * If it is sent, it will be sent only once at the end of the application lifecycle.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onDestroy`]               |
    /// | others   | coming soon...              |
    ///
    /// [`onDestroy`]: https://developer.android.com/reference/android/app/Activity#onDestroy()
    Shutdown,

    /// The application has been started in the foreground and is now visible to the user,
    /// but is not yet actively receiving user input.
    ///
    /// * This event can be sent multiple times over the course of the application's lifecycle.
    ///   * For example, it will be sent right after `Startup` has been sent
    ///     at the beginning of the application.
    ///   * It can also be sent after `Stop` if the user starts the application again
    ///     by navigating back to the application.
    ///   * It will be sent when the application was re-opened and shown again
    ///     after being previously hidden in the background.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onStart`]                 |
    /// | others   | coming soon...              |
    ///
    /// [`onStart`]: https://developer.android.com/reference/android/app/Activity#onStart(
    #[doc(alias("start, restart, show"))]
    Foreground,
    /// The application has been hidden in the background and is no longer visible to the user.
    ///
    /// * This event may be sent multiple times over the course of the application's lifecycle.
    ///   * For example, it can be sent after `Pause` has been sent, i.e., when the user
    ///     navigates away from the application, causing it to be no longer visible.
    /// * This is a good point to stop updating the UI/animations and other visual elements.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onStop`]                  |
    /// | others   | coming soon...              |
    ///
    /// [`onStop`]: https://developer.android.com/reference/android/app/Activity#onStop()
    #[doc(alias("stop, hide")) ]
    Background,

    /// The application is now in the foreground and being actively used,
    /// i.e., it is receiving input from the user.
    ///
    /// * This event may be sent multiple times over the course of the application's lifecycle.
    ///   * For example, it will be sent after `Start` once the application is fully in the foreground.
    ///     It can also be sent after `Pause`, once the user navigates back to the application.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onResume`]                |
    /// | others   | coming soon...              |
    ///
    /// [`onResume`]: https://developer.android.com/reference/android/app/Activity#onResume()
    Resume,
    /// The application has been temporarily paused and is still visible in the foregound,
    /// but is not actively receiving input from the user.
    ///
    /// * This event may be sent multiple times over the course of the application's lifecycle.
    /// * This is a good point to save temporary application states in case the application
    ///   is about to be stopped or destroyed.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onPause`]                 |
    /// | others   | coming soon...              |
    ///
    /// [`onPause`]: https://developer.android.com/reference/android/app/Activity#onPause()
    Pause,
    
    Draw(DrawEvent),
    LiveEdit,
    /// The application has gained focus and is now the active window receiving user input.
    AppGotFocus,
    /// The application has lost focus and is no longer the active window receiving user input.
    AppLostFocus,
    NextFrame(NextFrameEvent),
    XrUpdate(XrUpdateEvent),
    XrLocal(XrLocalEvent),
    
    WindowDragQuery(WindowDragQueryEvent),
    WindowCloseRequested(WindowCloseRequestedEvent),
    WindowClosed(WindowClosedEvent),
    WindowGeomChange(WindowGeomChangeEvent),
    VirtualKeyboard(VirtualKeyboardEvent),
    ClearAtlasses,
    AccessibilityAction(crate::AccessibilityActionEvent),

    /// The raw event that occurs when the user presses a mouse button down.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit`` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerDown`].
    MouseDown(MouseDownEvent),
    /// The raw event that occurs when the user moves the mouse.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit`].
    MouseMove(MouseMoveEvent),
    /// The raw event that occurs when the user releases a previously-pressed mouse button.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerUp`].
    MouseUp(MouseUpEvent),
    /// The raw event that occurs when the user moves the mouse outside of the window.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerOverOut`].
    MouseLeave(MouseLeaveEvent),
    /// The raw event that occurs when the user touches the screen.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit`].
    TouchUpdate(TouchUpdateEvent),
    /// The raw event that occurs when the user finishes a long press touch/click.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerLongPress`].
    LongPress(LongPressEvent),
    /// The raw event that occurs when the user scrolls, e.g.,
    /// by using the mouse wheel or a touch flick.
    ///
    /// Do not match upon or handle this event directly; instead use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerScroll`].
    Scroll(ScrollEvent), // this is the MouseWheel / touch scroll event sent by the OS

    Timer(TimerEvent),

    Signal,
    Trigger(TriggerEvent),
    MacosMenuCommand(LiveId),
    KeyFocus(KeyFocusEvent),
    KeyFocusLost(KeyFocusEvent),
    KeyDown(KeyEvent),
    KeyUp(KeyEvent),
    TextInput(TextInputEvent),
    TextPasteShortcut(TextPasteShortcutEvent),
    TextIme(TextImeEvent),
    TextHandle(super::TextHandleEvent),
    TextCopy(TextClipboardEvent),
    TextCut(TextClipboardEvent),
    TextSelectAll,

    Drag(DragEvent),
    Drop(DropEvent),
    DragEnd,

    Actions(ActionsBuf),
    AudioDevices(AudioDevicesEvent),
    MidiPorts(MidiPortsEvent),
    VideoInputs(VideoInputsEvent),
    NetworkResponses(NetworkResponsesEvent),

    VideoPlaybackPrepared(VideoPlaybackPreparedEvent),
    VideoTextureUpdated(VideoTextureUpdatedEvent),
    VideoPlaybackCompleted(VideoPlaybackCompletedEvent),
    VideoPlaybackResourcesReleased(VideoPlaybackResourcesReleasedEvent),
    VideoDecodingError(VideoDecodingErrorEvent),
    TextureHandleReady(TextureHandleReadyEvent),
    
    /// The "go back" navigational button or gesture was performed.
    ///
    /// Tip: use the [`Event::consume_back_pressed()`] method to handle this event
    /// instead of matching on it directly.
    ///
    /// Once a widget has handled this event, it should set the `handled` flag to `true`
    /// to ensure that a single "go back" action is not handled multiple times.
    BackPressed {
        handled: Cell<bool>,
    },
    #[cfg(target_arch = "wasm32")]
    ToWasmMsg(ToWasmMsgEvent),
    
    DesignerPick(DesignerPickEvent),
}

impl Event{
    /// Window-owned input. Focus transitions and derived actions remain broadcasts.
    /// Source identity lives in the Cx dispatch scope, not the serialized payload.
    pub fn is_keyboard_input(&self) -> bool {
        matches!(self, Self::KeyDown(_) | Self::KeyUp(_) | Self::TextInput(_)
            | Self::TextIme(_) | Self::TextCopy(_) | Self::TextCut(_) | Self::TextSelectAll | Self::TextPasteShortcut(_))
    }

    pub fn name(&self)->&'static str{
        Self::name_from_u32(self.to_u32())
    }

    pub fn name_from_u32(v:u32)->&'static str{
        match v{
            1=>"Startup",
            2=>"Shutdown",

            3=>"Foreground",
            4=>"Background",

            5=>"Resume",
            6=>"Pause",

            7=>"Draw",
            8=>"LiveEdit",
            9=>"AppGotFocus",
            10=>"AppLostFocus",
            11=>"NextFrame",
            12=>"XRUpdate",

            13=>"WindowDragQuery",
            14=>"WindowCloseRequested",
            15=>"WindowClosed",
            16=>"WindowGeomChange",
            17=>"VirtualKeyboard",
            18=>"ClearAtlasses",

            19=>"MouseDown",
            20=>"MouseMove",
            21=>"MouseUp",
            22=>"TouchUpdate",
            23=>"LongPress",
            24=>"Scroll",

            25=>"Timer",

            26=>"Signal",
            27=>"Trigger",
            28=>"MacosMenuCommand",
            29=>"KeyFocus",
            30=>"KeyFocusLost",
            31=>"KeyDown",
            32=>"KeyUp",
            33=>"TextInput",
            34=>"TextCopy",
            35=>"TextCut",

            36=>"Drag",
            37=>"Drop",
            38=>"DragEnd",

            39=>"AudioDevices",
            40=>"MidiPorts",
            41=>"VideoInputs",
            42=>"NetworkResponses",

            43=>"VideoPlaybackPrepared",
            44=>"VideoTextureUpdated",
            45=>"VideoPlaybackCompleted",
            46=>"VideoDecodingError",
            47=>"VideoPlaybackResourcesReleased",
            48=>"TextureHandleReady",
            49=>"MouseLeave",
            50=>"Actions",
            51=>"BackPressed",

            #[cfg(target_arch = "wasm32")]
            52=>"ToWasmMsg",
            
            53=>"DesignerPick",
            54=>"XrLocal",
            55=>"TextIme",
            56=>"TextSelectAll",
            57=>"TextHandle",
            58=>"TextPasteShortcut",
            59=>"AccessibilityAction",
            _=>panic!()
        }
    }

    pub fn to_u32(&self)->u32{
        match self{
            Self::Startup=>1,
            Self::Shutdown=>2,

            Self::Foreground=>3,
            Self::Background=>4,

            Self::Resume=>5,
            Self::Pause=>6,

            Self::Draw(_)=>7,
            Self::LiveEdit=>8,
            Self::AppGotFocus=>9,
            Self::AppLostFocus=>10,
            Self::NextFrame(_)=>11,
            Self::XrUpdate(_)=>12,

            Self::WindowDragQuery(_)=>13,
            Self::WindowCloseRequested(_)=>14,
            Self::WindowClosed(_)=>15,
            Self::WindowGeomChange(_)=>16,
            Self::VirtualKeyboard(_)=>17,
            Self::ClearAtlasses=>18,

            Self::MouseDown(_)=>19,
            Self::MouseMove(_)=>20,
            Self::MouseUp(_)=>21,
            Self::TouchUpdate(_)=>22,
            Self::LongPress(_)=>23,
            Self::Scroll(_)=>24,

            Self::Timer(_)=>25,

            Self::Signal=>26,
            Self::Trigger(_)=>27,
            Self::MacosMenuCommand(_)=>28,
            Self::KeyFocus(_)=>29,
            Self::KeyFocusLost(_)=>30,
            Self::KeyDown(_)=>31,
            Self::KeyUp(_)=>32,
            Self::TextInput(_)=>33,
            Self::TextIme(_)=>55,
            Self::TextCopy(_)=>34,
            Self::TextCut(_)=>35,
            Self::TextSelectAll=>56,
            Self::TextHandle(_)=>57,
            Self::TextPasteShortcut(_)=>58,
            Self::AccessibilityAction(_)=>59,

            Self::Drag(_)=>36,
            Self::Drop(_)=>37,
            Self::DragEnd=>38,

            Self::AudioDevices(_)=>39,
            Self::MidiPorts(_)=>40,
            Self::VideoInputs(_)=>41,
            Self::NetworkResponses(_)=>42,

            Self::VideoPlaybackPrepared(_)=>43,
            Self::VideoTextureUpdated(_)=>44,
            Self::VideoPlaybackCompleted(_)=>45,
            Self::VideoDecodingError(_)=>46,
            Self::VideoPlaybackResourcesReleased(_)=>47,
            Self::TextureHandleReady(_)=>48,
            Self::MouseLeave(_)=>49,
            Self::Actions(_)=>50,
            Self::BackPressed{..}=>51,
            
            #[cfg(target_arch = "wasm32")]
            Self::ToWasmMsg(_)=>52,
            
            Self::DesignerPick(_) =>53,
            Self::XrLocal(_)=>54
        }
    }

    /// A convenience function to check if the event is a [`BackPressed`] event
    /// that has not yet been handled, and then mark it as handled.
    ///
    /// Returns `true` if the event was a [`BackPressed`] event that wasn't already handled.
    pub fn back_pressed(&self) -> bool {
        if let Self::BackPressed { handled } = self {
            if !handled.get() {
                handled.set(true);
                return true;
            }
        }
        false
    }
}


#[derive(Debug)]
pub enum Hit{
    KeyFocus(KeyFocusEvent),
    KeyFocusLost(KeyFocusEvent),
    KeyDown(KeyEvent),
    KeyUp(KeyEvent),
    Trigger(TriggerHitEvent),
    TextInput(TextInputEvent),
    TextPasteShortcut(TextPasteShortcutEvent),
    TextIme(TextImeEvent),
    TextCopy(TextClipboardEvent),
    TextCut(TextClipboardEvent),

    FingerScroll(FingerScrollEvent),
    FingerDown(FingerDownEvent),
    FingerMove(FingerMoveEvent),
    FingerHoverIn(FingerHoverEvent),
    FingerHoverOver(FingerHoverEvent),
    FingerHoverOut(FingerHoverEvent),
    FingerUp(FingerUpEvent),
    FingerLongPress(FingerLongPressEvent),
    
    DesignerPick(DesignerPickEvent),

    Nothing
}

#[derive(Clone)]
pub enum DragHit{
    Drag(DragHitEvent),
    Drop(DropHitEvent),
    DragEnd,
    NoHit
}

impl Event{
    pub fn requires_visibility(&self) -> bool{
        match self{
            Self::MouseDown(_)|
            Self::MouseMove(_)|
            Self::TouchUpdate(_)|
            Self::Scroll(_)=>true,
            _=>false
        }
    }
}

#[derive(Clone, Debug)]
pub struct TriggerEvent {
    pub triggers: HashMap<Area, Vec<Trigger>>
}

/*
#[derive(Clone, Debug)]
pub struct MidiInputListEvent {
    pub inputs: Vec<MidiInputInfo>,
}*/

// Keep registration order, without allocating a table for the common single-list tick.
#[derive(Clone, Debug, Default)]
struct RedrawRequests {
    ids: Vec<DrawListId>,
    index: Option<Box<HashSet<DrawListId>>>,
}

impl RedrawRequests {
    const SMALL: usize = 8;

    fn insert(&mut self, id: DrawListId) {
        if self.ids.len() < Self::SMALL {
            if self.ids.contains(&id) { return; }
        } else {
            let index = self.index.get_or_insert_with(Default::default);
            if self.ids.len() == Self::SMALL && index.is_empty() {
                index.extend(self.ids.iter().copied());
            }
            if !index.insert(id) { return; }
        }
        self.ids.push(id);
    }

    fn contains(&self, id: DrawListId) -> bool {
        if self.ids.len() <= Self::SMALL {
            self.ids.contains(&id)
        } else {
            self.index.as_ref().unwrap().contains(&id)
        }
    }

    fn clear(&mut self) {
        self.ids.clear();
        if let Some(index) = &mut self.index {
            index.clear();
        }
    }
}

// Redraw follows codeflow, not render sublists or the most recent parent paint.
// A retained scene may deliberately stay linked while absent from composition.
fn redraw_parent(lists: &CxDrawListPool, id: DrawListId) -> Option<DrawListId> {
    lists.checked_index(id)?.codeflow_parent_id
}

fn any_ancestor(
    lists: &CxDrawListPool,
    mut id: DrawListId,
    matches: impl Fn(DrawListId) -> bool,
) -> bool {
    for _ in 0..=lists.slot_count() {
        if matches(id) { return true; }
        let Some(parent) = redraw_parent(lists, id) else { break };
        id = parent;
    }
    false
}

#[derive(Clone, Debug)]
struct RedrawPath {
    parent: Option<DrawListId>,
    requests: usize,
    visit: usize,
}

#[derive(Clone, Debug, Default)]
struct RedrawAncestors {
    paths: HashMap<DrawListId, RedrawPath>,
    pool: u64,
    epoch: u64,
    indexed: usize,
    visit: usize,
    cyclic: bool,
}

impl RedrawAncestors {
    fn clear(&mut self) {
        self.paths.clear();
        self.indexed = 0;
        self.visit = 0;
        self.cyclic = false;
    }

    fn add_path(&mut self, lists: &CxDrawListPool, mut next: Option<DrawListId>, requests: usize) {
        self.visit += 1;
        while let Some(id) = next {
            let path = self.paths.entry(id).or_insert_with(|| RedrawPath {
                parent: redraw_parent(lists, id),
                requests: 0,
                visit: 0,
            });
            if path.visit == self.visit {
                self.cyclic = true;
                break;
            }
            path.visit = self.visit;
            path.requests += requests;
            next = path.parent;
        }
    }

    // Change just the affected branch. Multiple dirty children can share an old
    // ancestor, so removing the last request through it is what clears the mark.
    fn refresh(&mut self, lists: &CxDrawListPool) -> bool {
        let Some(changes) = lists.mutations_since(self.epoch) else { return false };
        for id in changes {
            let Some(path) = self.paths.get_mut(&id) else { continue };
            let parent = redraw_parent(lists, id);
            if parent == path.parent { continue; }
            // A multi-edge move can transiently form a cycle in the old graph.
            // Rebuild from live edges rather than subtracting through that cycle.
            if self.cyclic { return false; }
            let requests = path.requests;
            let mut old = std::mem::replace(&mut path.parent, parent);
            while let Some(id) = old {
                let path = self.paths.get_mut(&id).unwrap();
                path.requests -= requests;
                old = path.parent;
                if path.requests == 0 { self.paths.remove(&id); }
            }
            self.add_path(lists, parent, requests);
            if self.cyclic { return false; }
        }
        true
    }

    fn contains(&mut self, lists: &CxDrawListPool, dirty: &[DrawListId], id: DrawListId) -> bool {
        let epoch = lists.mutation_epoch();
        if self.indexed != 0 && (self.pool != lists.pool_id()
            || (self.epoch != epoch && !self.refresh(lists)))
        {
            self.clear();
        }
        self.pool = lists.pool_id();
        self.epoch = epoch;
        for &root in &dirty[self.indexed..] {
            self.add_path(lists, Some(root), 1);
        }
        self.indexed = dirty.len();
        self.paths.contains_key(&id)
    }
}

#[derive(Clone, Debug, Default)]
pub struct DrawEvent {
    draw_lists: RedrawRequests,
    draw_lists_and_children: RedrawRequests,
    ancestors: RefCell<Option<Box<RedrawAncestors>>>,
    pub redraw_all: bool,
    pub xr_state: Option<Rc<XrState>>,
}

impl DrawEvent {
    pub fn draw_lists(&self) -> &[DrawListId] {
        &self.draw_lists.ids
    }

    pub fn draw_lists_and_children(&self) -> &[DrawListId] {
        &self.draw_lists_and_children.ids
    }

    pub fn redraw_list(&mut self, id: DrawListId) {
        self.draw_lists.insert(id);
    }

    pub fn redraw_list_and_children(&mut self, id: DrawListId) {
        self.draw_lists_and_children.insert(id);
    }

    pub(crate) fn clear(&mut self) {
        self.draw_lists.clear();
        self.draw_lists_and_children.clear();
        if let Some(index) = self.ancestors.get_mut() {
            index.clear();
        }
        self.redraw_all = false;
        self.xr_state = None;
    }

    pub fn will_redraw(&self) -> bool {
        self.redraw_all || !self.draw_lists().is_empty() || !self.draw_lists_and_children().is_empty()
    }

    pub fn draw_list_will_redraw(&self, cx: &Cx, id: DrawListId) -> bool {
        if self.redraw_all { return true; }
        let lists = &cx.draw_lists;
        let selected = match self.draw_lists() {
            [] => false,
            [only] => any_ancestor(lists, *only, |ancestor| ancestor == id),
            dirty => self.ancestors.borrow_mut().get_or_insert_with(Default::default)
                .contains(lists, dirty, id),
        };
        selected || (!self.draw_lists_and_children().is_empty()
            && any_ancestor(lists, id, |ancestor| self.draw_lists_and_children.contains(ancestor)))
    }
}

#[cfg(test)]
mod redraw_tests {
    use super::*;

    #[test]
    fn indexed_redraw_tracks_shared_paths_reparenting_and_recycled_generations() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let old = cx.draw_lists.alloc();
        let new = cx.draw_lists.alloc();
        let branch = cx.draw_lists.alloc();
        let leaf = cx.draw_lists.alloc();
        let other = cx.draw_lists.alloc();
        let unrelated = cx.draw_lists.alloc();
        cx.draw_lists[leaf.id()].codeflow_parent_id = Some(branch.id());
        cx.draw_lists[branch.id()].codeflow_parent_id = Some(old.id());
        cx.draw_lists[other.id()].codeflow_parent_id = Some(old.id());
        let mut event = DrawEvent::default();
        event.redraw_list(leaf.id());
        event.redraw_list(other.id());
        assert!(event.draw_list_will_redraw(&cx, old.id()));
        assert!(!event.draw_list_will_redraw(&cx, new.id()));
        cx.draw_lists[branch.id()].codeflow_parent_id = Some(new.id());
        assert!(event.draw_list_will_redraw(&cx, new.id()));
        assert!(event.draw_list_will_redraw(&cx, old.id()));
        cx.draw_lists[other.id()].codeflow_parent_id = None;
        assert!(!event.draw_list_will_redraw(&cx, old.id()));
        event.redraw_list(unrelated.id());
        assert!(event.draw_list_will_redraw(&cx, unrelated.id()));

        drop(branch);
        let replacement = cx.draw_lists.alloc();
        cx.draw_lists[replacement.id()].codeflow_parent_id = Some(old.id());
        assert!(!event.draw_list_will_redraw(&cx, new.id()));
        assert!(!event.draw_list_will_redraw(&cx, old.id()));
        assert!(!event.draw_list_will_redraw(&cx, replacement.id()));
        cx.draw_lists[leaf.id()].codeflow_parent_id = Some(replacement.id());
        assert!(event.draw_list_will_redraw(&cx, old.id()));
    }

    #[test]
    fn indexed_redraw_during_dispatch_only_schedules_explicit_next_frame_requests() {
        let mut cx = Cx::new(Box::new(|cx, event| {
            let Event::Draw(draw) = event else { return };
            if let &[first, second, ..] = draw.draw_lists() {
                cx.redraw_list(first);
                cx.redraw_list_and_children(first);
                cx.redraw_list_in_draw(second);
                cx.redraw_list_in_draw(second);
            }
        }));
        let first = cx.draw_lists.alloc();
        let second = cx.draw_lists.alloc();
        cx.redraw_list(first.id());
        cx.redraw_list(second.id());
        cx.call_draw_event();
        assert_eq!(cx.new_draw_event.draw_lists(), &[second.id()]);
        assert!(cx.new_draw_event.draw_lists_and_children().is_empty());
        cx.call_draw_event();
        assert!(!cx.new_draw_event.will_redraw());
    }

    #[test]
    fn indexed_redraw_keeps_request_directions_distinct_across_frames() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let lists: Vec<_> = (0..32).map(|_| cx.draw_lists.alloc()).collect();
        let ids: Vec<_> = lists.iter().map(|list| list.id()).collect();
        let parent = cx.draw_lists.alloc();
        let child = cx.draw_lists.alloc();
        cx.draw_lists[ids[0]].codeflow_parent_id = Some(parent.id());
        cx.draw_lists[child.id()].codeflow_parent_id = Some(ids[0]);
        for _ in 0..2 {
            for &id in &ids { cx.redraw_list_and_children(id); }
        }
        assert_eq!(cx.new_draw_event.draw_lists_and_children(), ids.as_slice());
        assert!(!cx.new_draw_event.draw_list_will_redraw(&cx, parent.id()));
        assert!(cx.new_draw_event.draw_list_will_redraw(&cx, child.id()));
        cx.draw_lists[child.id()].codeflow_parent_id = None;
        assert!(!cx.new_draw_event.draw_list_will_redraw(&cx, child.id()));
        for _ in 0..2 {
            for &id in &ids { cx.redraw_list(id); }
        }
        assert_eq!(cx.new_draw_event.draw_lists(), ids.as_slice());
        assert!(cx.new_draw_event.draw_list_will_redraw(&cx, parent.id()));
        cx.redraw_all();
        assert!(cx.new_draw_event.draw_list_will_redraw(&cx, child.id()));
        cx.new_draw_event.clear();
        assert!(!cx.new_draw_event.will_redraw());
        for &id in &ids[1..] { cx.redraw_list(id); }
        assert!(!cx.new_draw_event.draw_list_will_redraw(&cx, parent.id()));
    }
}


#[derive(Clone, Debug)]
pub enum VirtualKeyboardEvent{
    WillShow{time:f64, height:f64, duration:f64, ease:Ease},
    WillHide{time:f64, height:f64, duration:f64, ease:Ease},
    DidShow{time:f64, height:f64},
    DidHide{time:f64},
}

#[derive(Clone, Default, Debug)]
pub struct NextFrameEvent {
    pub frame: u64,
    pub time: f64,
    pub set: HashSet<NextFrame>
}

#[derive(Clone, Debug)]
pub struct TimerEvent {
    pub time: Option<f64>,
    pub timer_id: u64
}

#[derive(Clone, Debug, Default, Eq, Hash, Copy, PartialEq)]
pub struct Trigger{
    pub id:LiveId,
    pub from:Area
}

#[derive(Clone, Debug, PartialEq)]
pub struct TriggerHitEvent(pub Vec<Trigger>);

#[derive(Clone, Debug)]
pub struct WebSocketErrorEvent {
    pub socket_id: LiveId,
    pub error: String
}

#[derive(Clone, Debug)]
pub struct WebSocketMessageEvent {
    pub socket_id: LiveId,
    pub data: Vec<u8>
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Copy, Hash)]
pub struct NextFrame(pub u64);

impl NextFrame{
    pub fn is_event(&self, event:&Event)->Option<NextFrameEvent>{
        if let Event::NextFrame(ne) = event{
            if ne.set.contains(&self){
                return Some(ne.clone())
            }
        }
        None
    }
}

#[derive(Copy, Clone, Debug, Default)]
pub struct Timer(pub u64);

impl Timer {
    pub fn is_event(&self, event:&Event)->Option<TimerEvent>{
        if let Event::Timer(te) = event{
            if te.timer_id == self.0{
                return Some(te.clone())
            }
        }
        None
    }

    pub fn is_timer(&self, event:&TimerEvent)->Option<TimerEvent>{
        if event.timer_id == self.0{
            return Some(event.clone())
        }
        None
    }

    pub fn empty() -> Timer {
        Timer(0)
    }

    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }
}

#[cfg(target_arch = "wasm32")]
use crate::makepad_wasm_bridge::ToWasmMsg;

#[cfg(target_arch = "wasm32")]
use crate::makepad_wasm_bridge::ToWasmMsgRef;

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Debug)]
pub struct ToWasmMsgEvent{
    pub id: LiveId,
    pub msg: ToWasmMsg,
    pub offset: usize
}

#[cfg(target_arch = "wasm32")]
impl ToWasmMsgEvent{
    pub fn as_ref(&self) -> ToWasmMsgRef<'_> { self.msg.as_ref_at(self.offset) }
}
