use crate::file_dialogs::FileDialog;

use {
    crate::{
        area::Area,
        cursor::MouseCursor,
        cx::{Cx, CxRef, OsType, XrCapabilities},
        draw_list::{CxDrawListPool, DrawListId},
        event::{DragItem, HttpRequest, NextFrame, TextActionCapabilities, TextInteraction, Timer, Trigger, VideoSource},
        gpu_info::GpuInfo,
        macos_menu::MacosMenu,
        makepad_futures::executor::Spawner,
        makepad_live_id::*,
        event::xr::XrAnchor,
        makepad_math::{DVec2, Mat4, Rect},
        SmallVec,
        pass::{CxPassParent, CxPassRect, PassId, PassWalk},
        texture::Texture,
        window::WindowId,
        dvec2,
    },
    std::{
        any::{Any, TypeId},
        collections::HashMap,
        sync::Arc,
    },
};

// A transform covers the actual render edges, not the codeflow parent chain.
// Keep disjoint sets: setting a child independently or sharing it with another
// render tree must revoke the old root's proof that *all* descendants agree.
#[derive(Default)]
pub(crate) struct ViewTransforms {
    pool: u64,
    epoch: u64,
    trees: HashMap<DrawListId, TransformTree>,
    membership: HashMap<DrawListId, (DrawListId, u64)>,
    spare: SmallVec<[DrawListId; 1]>,
}

struct TransformTree {
    matrix: Mat4,
    lists: SmallVec<[DrawListId; 1]>,
}

impl ViewTransforms {
    fn invalidate(&mut self, root: DrawListId) {
        let mut tree = self.trees.remove(&root).unwrap();
        for id in tree.lists.drain(..) {
            self.membership.remove(&id);
        }
        if tree.lists.capacity() > self.spare.capacity() {
            self.spare = tree.lists;
        }
    }

    fn refresh(&mut self, lists: &CxDrawListPool) {
        if self.pool == lists.pool_id() {
            if self.epoch == lists.mutation_epoch() { return; }
            if let Some(changes) = lists.mutations_since(self.epoch) {
                for id in changes {
                    let Some(&(root, revision)) = self.membership.get(&id) else { continue };
                    // Retained replay writes pass and codeflow metadata, not paint.
                    if !lists.checked_index(id).is_some_and(|list| {
                        list.draw_items.paint_revision() == revision
                            && list.draw_list_uniforms.view_transform.v == self.trees[&root].matrix.v
                    }) {
                        self.invalidate(root);
                    }
                }
                return;
            }
        }
        self.trees.clear();
        self.membership.clear();
        self.pool = lists.pool_id();
    }

    fn update(&mut self, cx: &mut Cx, root: DrawListId, mat: &Mat4) {
        self.refresh(&cx.draw_lists);
        if let Some(&(owner, _)) = self.membership.get(&root) {
            let tree = self.trees.get_mut(&owner).unwrap();
            if tree.matrix.v == mat.v { return; }
            if owner == root {
                tree.matrix = *mat;
            } else {
                self.invalidate(owner);
            }
        }
        if !self.trees.contains_key(&root) {
            let mut lists = std::mem::take(&mut self.spare);
            lists.push(root);
            self.membership.insert(root, (root, cx.draw_lists[root].draw_items.paint_revision()));
            let mut index = 0;
            while index < lists.len() {
                let items = &cx.draw_lists[lists[index]].draw_items;
                index += 1;
                for slot in 0..items.len() {
                    let Some(id) = items[slot].sub_list() else { continue };
                    let Some(child) = cx.draw_lists.checked_index(id) else { continue };
                    if let Some(&(owner, _)) = self.membership.get(&id) {
                        if owner == root { continue; }
                        self.invalidate(owner);
                    }
                    self.membership.insert(id, (root, child.draw_items.paint_revision()));
                    lists.push(id);
                }
            }
            self.trees.insert(root, TransformTree { matrix: *mat, lists });
        }

        // During motion the member list stays flat, even for deep retained trees.
        for &id in &self.trees[&root].lists {
            if cx.draw_lists[id].draw_list_uniforms.view_transform.v != mat.v {
                let list = cx.draw_lists.paint_mut(id);
                list.draw_list_uniforms.view_transform = *mat;
                if let Some(pass) = list.pass_id {
                    cx.repaint_pass(pass);
                }
            }
        }
    }
}

/// Application-defined timer destination. The group routes to a service or
/// window; the target identifies an owner inside that group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimerOwner {
    pub group: u64,
    pub target: u64,
}

pub enum OpenUrlInPlace{
    Yes,
    No
}
pub trait CxOsApi {
    fn init_cx_os(&mut self);

    fn spawn_thread<F>(&mut self, f: F)
    where
        F: FnOnce() + Send + 'static;
        
    fn start_stdin_service(&mut self) {}
    fn pre_start() -> bool {
        false
    }
    
    fn open_url(&mut self, url:&str, in_place:OpenUrlInPlace);
    
    fn seconds_since_app_start(&self)->f64;
    
    fn default_window_size(&self)->DVec2{dvec2(800.,600.)}
    
    fn max_texture_width()->usize{4096}
    
    fn in_xr_mode(&self)->bool{false}
    
    fn micro_zbias_step(&self)->f32{0.00001}
    
    /*
    fn web_socket_open(&mut self, url: String, rec: WebSocketAutoReconnect) -> WebSocket;
    fn web_socket_send(&mut self, socket: WebSocket, data: Vec<u8>);*/
}

#[derive(Debug, PartialEq)]
pub struct ClipboardContent {
    pub text: String,
    pub html: Option<String>,
}

impl ClipboardContent {
    /// Apple and Linux clipboard readers need the encoding declared in the
    /// HTML itself. Check the wire size before moving a potentially large fragment.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios", test))]
    pub fn into_utf8(self, html_limit: usize) -> (String, Option<Vec<u8>>) {
        const META: &str = r#"<meta charset="utf-8">"#;
        let html = self.html.filter(|s| s.len() + META.len() <= html_limit).map(|mut fragment| {
            fragment.insert_str(0, META);
            fragment.into_bytes()
        });
        (self.text, html)
    }

    /// Both strings share Binder's 1 MiB transaction buffer. Leave room for
    /// ClipData metadata and avoid materializing an oversized HTML Java string.
    #[cfg(any(target_os = "android", test))]
    pub fn android_html(&self) -> Option<&str> {
        const MAX_UNITS: usize = 480 * 1024;
        let html = self.html.as_deref()?;
        if self.text.len() + html.len() > MAX_UNITS
            && self.text.encode_utf16().chain(html.encode_utf16()).nth(MAX_UNITS).is_some()
        {
            return None;
        }
        Some(html)
    }

    /// NUL-terminated Windows HTML Format. The offsets exclude the terminator
    /// and count bytes from the start of the fixed-width ASCII header.
    #[cfg(any(windows, test))]
    pub fn cf_html(&self) -> Option<String> {
        let fragment = self.html.as_deref()?;
        const PREFIX: &str = "<html><body><!--StartFragment-->";
        const SUFFIX: &str = "<!--EndFragment--></body></html>";
        const HEADER: usize = "Version:0.9\r\nStartHTML:\r\nEndHTML:\r\nStartFragment:\r\nEndFragment:\r\n".len() + 4 * 10;
        let start = HEADER + PREFIX.len();
        let end = start + fragment.len();
        let total = end + SUFFIX.len();
        Some(format!("Version:0.9\r\nStartHTML:{HEADER:010}\r\nEndHTML:{total:010}\r\n\
                      StartFragment:{start:010}\r\nEndFragment:{end:010}\r\n{PREFIX}{fragment}{SUFFIX}\0"))
    }
}

#[derive(PartialEq)]
pub enum CxOsOp {
    CreateWindow(WindowId),
    ResizeWindow(WindowId, DVec2),
    RepositionWindow(WindowId, DVec2),
    CloseWindow(WindowId),
    MinimizeWindow(WindowId),
    Deminiaturize(WindowId),
    MaximizeWindow(WindowId),
    FullscreenWindow(WindowId),
    NormalizeWindow(WindowId),
    RestoreWindow(WindowId),
    HideWindow(WindowId),
    SetTopmost(WindowId, bool),
    ShowInDock(bool),

    ShowTextIME(Area, DVec2),
    HideTextIME,
    SetCursor(MouseCursor),
    StartTimer {
        timer_id: u64,
        interval: f64,
        repeats: bool,
    },
    StopTimer(u64),
    Quit,

    StartDragging(Vec<DragItem>),
    UpdateMacosMenu(MacosMenu),
    CopyToClipboard(ClipboardContent),

    HttpRequest {
        request_id: LiveId,
        request: HttpRequest,
    },
    CancelHttpRequest{
        request_id: LiveId,
    },

    PrepareVideoPlayback(LiveId, VideoSource, u32, bool, bool),
    BeginVideoPlayback(LiveId),
    PauseVideoPlayback(LiveId),
    ResumeVideoPlayback(LiveId),
    MuteVideoPlayback(LiveId),
    UnmuteVideoPlayback(LiveId),
    CleanupVideoPlaybackResources(LiveId),
    UpdateVideoSurfaceTexture(LiveId),
    
    CreateWebView{
        id: LiveId,
        area: Area,
        texture: Texture,
        url: String
    },
    UpdateWebView{
        id: LiveId,
        area: Area
    },
    CloseWebView{
        id:LiveId
    },
    SaveFileDialog(FileDialog),
    SelectFileDialog(FileDialog),
    SaveFolderDialog(FileDialog),
    SelectFolderDialog(FileDialog),    
    
    XrStartPresenting,
    XrSetLocalAnchor(XrAnchor),
    XrAdvertiseAnchor(XrAnchor),
    XrDiscoverAnchor(u8),
    XrStopPresenting,
    
}

impl std::fmt::Debug for CxOsOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self{
            Self::CreateWindow(..)=>write!(f, "CreateWindow"),
            Self::CloseWindow(..)=>write!(f, "CloseWindow"),
            Self::MinimizeWindow(..)=>write!(f, "MinimizeWindow"),
            Self::Deminiaturize(..)=>write!(f, "Deminiaturize"),
            Self::MaximizeWindow(..)=>write!(f, "MaximizeWindow"),
            Self::FullscreenWindow(..)=>write!(f, "FullscreenWindow"),
            Self::NormalizeWindow(..)=>write!(f, "NormalizeWindow"),
            Self::RestoreWindow(..)=>write!(f, "RestoreWindow"),
            Self::HideWindow(..)=>write!(f, "HideWindow"),
            Self::SetTopmost(..)=>write!(f, "SetTopmost"),
            Self::ShowInDock(..)=>write!(f, "ShowInDock"),
            
            Self::ShowTextIME(..)=>write!(f, "ShowTextIME"),
            Self::HideTextIME=>write!(f, "HideTextIME"),
            Self::SetCursor(..)=>write!(f, "SetCursor"),
            Self::StartTimer{..}=>write!(f, "StartTimer"),
            Self::StopTimer(..)=>write!(f, "StopTimer"),
            Self::Quit=>write!(f, "Quit"),
            
            Self::StartDragging(..)=>write!(f, "StartDragging"),
            Self::UpdateMacosMenu(..)=>write!(f, "UpdateMacosMenu"),
            Self::CopyToClipboard(..)=>write!(f, "CopyToClipboard"),
            
            Self::HttpRequest{..}=>write!(f, "HttpRequest"),
            Self::CancelHttpRequest{..}=>write!(f, "CancelHttpRequest"),
            
            Self::PrepareVideoPlayback(..)=>write!(f, "PrepareVideoPlayback"),
            Self::BeginVideoPlayback(..)=>write!(f, "BeginVideoPlayback"),
            Self::PauseVideoPlayback(..)=>write!(f, "PauseVideoPlayback"),
            Self::ResumeVideoPlayback(..)=>write!(f, "ResumeVideoPlayback"),
            Self::MuteVideoPlayback(..)=>write!(f, "MuteVideoPlayback"),
            Self::UnmuteVideoPlayback(..)=>write!(f, "UnmuteVideoPlayback"),
            Self::CleanupVideoPlaybackResources(..)=>write!(f, "CleanupVideoPlaybackResources"),
            Self::UpdateVideoSurfaceTexture(..)=>write!(f, "UpdateVideoSurfaceTexture"),
            Self::CreateWebView{..}=>write!(f, "CreateWebView"),
            Self::UpdateWebView{..}=>write!(f, "UpdateWebView"),
            Self::CloseWebView{..}=>write!(f, "CloseWebView"),
            Self::SaveFileDialog(..)=>write!(f, "SaveFileDialog"),
            Self::SelectFileDialog(..)=>write!(f, "SelectFileDialog"),
            Self::SaveFolderDialog(..)=>write!(f, "SaveFolderDialog"),
            Self::SelectFolderDialog(..)=>write!(f, "SelectFolderDialog"),
            Self::ResizeWindow(..)=>write!(f, "ResizeWindow"),
            Self::RepositionWindow(..)=>write!(f, "RepositionWindow"),
            
            Self::XrStartPresenting=>write!(f, "XrStartPresenting"),
            Self::XrStopPresenting=>write!(f, "XrStopPresenting"),
            Self::XrAdvertiseAnchor(_)=>write!(f, "XrAdvertiseAnchor"),
            Self::XrSetLocalAnchor(_)=>write!(f, "XrSetLocalAnchor"),
            Self::XrDiscoverAnchor(_)=>write!(f, "XrDiscoverAnchor"),
        }
    }
}
impl Cx {
    pub fn in_draw_event(&self)->bool{
        self.in_draw_event
    }

    pub fn xr_capabilities(&self) -> &XrCapabilities {
        &self.xr_capabilities
    }

    pub fn get_ref(&self) -> CxRef {
        CxRef(self.self_ref.clone().unwrap())
    }
    
    pub fn take_dependency(&mut self, path: &str) -> Result<Arc<Vec<u8>>, String> {
        self.dependencies.get_mut(path)
            .and_then(|dep| dep.data.take())
            .unwrap_or_else(|| Err(format!("Dependency not loaded {path}")))
    }

    pub fn get_dependency(&self, path: &str) -> Result<Arc<Vec<u8>>, String> {
        self.dependencies.get(path)
            .and_then(|dep| dep.data.clone())
            .unwrap_or_else(|| Err(format!("Dependency not loaded {path}")))
    }

    pub fn null_texture(&self) -> Texture {
        self.null_texture.clone()
    }
    pub fn redraw_id(&self) -> u64 {
        self.redraw_id
    }

    pub fn os_type(&self) -> &OsType {
        &self.os_type
    }
    pub fn in_makepad_studio(&self) -> bool {
        self.in_makepad_studio
    }

    pub fn cpu_cores(&self) -> usize {
        self.cpu_cores
    }
    pub fn gpu_info(&self) -> &GpuInfo {
        &self.gpu_info
    }

    pub fn update_macos_menu(&mut self, menu: MacosMenu) {
        self.platform_ops.push(CxOsOp::UpdateMacosMenu(menu));
    }
    
    pub fn xr_start_presenting(&mut self) {
        self.platform_ops.push(CxOsOp::XrStartPresenting);
    }
    
    pub fn xr_advertise_anchor(&mut self, anchor:XrAnchor) {
        self.platform_ops.push(CxOsOp::XrAdvertiseAnchor(anchor));
    }
    
    pub fn xr_set_local_anchor(&mut self,  anchor:XrAnchor) {
        self.platform_ops.push(CxOsOp::XrSetLocalAnchor(anchor));
    }
            
    pub fn xr_discover_anchor(&mut self, id: u8) {
        self.platform_ops.push(CxOsOp::XrDiscoverAnchor(id));
    }
        
        
    pub fn quit(&mut self) {
        self.platform_ops.push(CxOsOp::Quit);
    }
    // Determines whether to show your application in the dock when it runs. The default value is true. 
    // You can remove the dock icon by setting this value to false. 
    pub fn show_in_dock(&mut self, show: bool) {
        self.platform_ops.push(CxOsOp::ShowInDock(show));
    }
    pub fn push_unique_platform_op(&mut self, op: CxOsOp) {
        if self.platform_ops.iter().find(|o| **o == op).is_none() {
            self.platform_ops.push(op);
        }
    }

    pub fn show_text_ime(&mut self, area: Area, pos: DVec2) {
        self.ime_caret_height = 0.0;
        self.request_text_ime(area, pos);
    }

    /// `show_text_ime` with the caret's rect relative to `area`: desktop input methods
    /// draw their composition at the caret's top-left at the caret's height.
    pub fn show_text_ime_caret(&mut self, area: Area, caret: Rect) {
        self.ime_caret_height = caret.size.y.max(0.0);
        self.request_text_ime(area, caret.pos);
    }

    fn request_text_ime(&mut self, area: Area, pos: DVec2) {
        if !self.keyboard.text_ime_dismissed {
            self.ime_area = area;
            #[cfg(target_os = "android")]
            {
                // Drawing updates the caret, but only focus/tap intent opens the IME.
                if !self.os.ime_show_pending { return; }
                self.os.ime_show_pending = false;
                self.os.ime_show_requested = true;
                self.platform_ops.retain(|op| !matches!(op, CxOsOp::ShowTextIME(..) | CxOsOp::HideTextIME));
            }
            self.platform_ops.push(CxOsOp::ShowTextIME(area, pos));
        }
    }

    /// Publish the focused native editor for inline composition. Selection offsets
    /// are UTF-8 bytes.
    pub fn update_text_input(&mut self, _area: Area, _editor: u64, _text: &str, _start: usize,
        _end: usize, _password: bool, _numeric: bool, _single_line: bool) {
        #[cfg(target_os = "android")]
        self.android_update_text_input(_area, _editor, _text, _start, _end, _password, _numeric, false, _single_line);
        #[cfg(all(target_os = "linux", not(linux_direct), not(target_env = "ohos")))]
        self.linux_update_text_input(_area, _editor, _text, _start, _end, if _password {
            crate::os::linux::ime::ImePurpose::Password
        } else {
            crate::os::linux::ime::ImePurpose::Normal
        });
        #[cfg(target_os = "windows")]
        self.windows_update_text_input(_area, _editor, _text, _start, _end);
        #[cfg(target_os = "macos")]
        self.macos_update_text_input(_area, _editor, _text, _start, _end);
        #[cfg(target_os = "ios")]
        self.ios_update_text_input(_area, _editor, _text, (_start, _end), (_password, _numeric, false, _single_line));
    }

    /// Publish a terminal's hidden editor. Mobile keyboards use plain text
    /// without auto-capitalization, suggestions or autocorrect. Offsets are UTF-8 bytes.
    pub fn update_terminal_text_input(&mut self, _area: Area, _editor: u64, _text: &str, _start: usize,
        _end: usize) {
        #[cfg(target_os = "android")]
        self.android_update_text_input(_area, _editor, _text, _start, _end, false, false, true, false);
        #[cfg(all(target_os = "linux", not(linux_direct), not(target_env = "ohos")))]
        self.linux_update_text_input(_area, _editor, _text, _start, _end, crate::os::linux::ime::ImePurpose::Terminal);
        #[cfg(target_os = "windows")]
        self.windows_update_text_input(_area, _editor, _text, _start, _end);
        #[cfg(target_os = "macos")]
        self.macos_update_text_input(_area, _editor, _text, _start, _end);
        #[cfg(target_os = "ios")]
        self.ios_update_text_input(_area, _editor, _text, (_start, _end), (false, false, true, false));
    }

    pub fn clear_text_input(&mut self, _area: Area) {
        // Android defers blur hiding until the next editor can publish on draw.
        #[cfg(target_os = "android")]
        self.android_clear_text_input(_area);
        #[cfg(all(target_os = "linux", not(linux_direct), not(target_env = "ohos")))]
        self.linux_clear_text_input(_area);
        #[cfg(target_os = "windows")]
        self.windows_clear_text_input(_area);
        #[cfg(target_os = "macos")]
        self.macos_clear_text_input(_area);
        #[cfg(target_os = "ios")]
        self.ios_clear_text_input(_area);
    }

    pub fn hide_text_ime(&mut self) {
        self.keyboard.reset_text_ime_dismissed();
        #[cfg(target_os = "android")]
        {
            self.os.ime_show_pending = false;
            self.os.ime_show_requested = false;
            self.os.ime_blur_pending = false;
            self.platform_ops.retain(|op| !matches!(op, CxOsOp::ShowTextIME(..) | CxOsOp::HideTextIME));
        }
        self.platform_ops.push(CxOsOp::HideTextIME);
    }

    pub fn text_ime_was_dismissed(&mut self) {
        self.keyboard.set_text_ime_dismissed();
        #[cfg(target_os = "android")]
        {
            self.os.ime_show_pending = false;
            self.os.ime_show_requested = false;
            self.os.ime_blur_pending = false;
            self.platform_ops.retain(|op| !matches!(op, CxOsOp::ShowTextIME(..) | CxOsOp::HideTextIME));
        }
        self.platform_ops.push(CxOsOp::HideTextIME);
    }

    /// One content owner retains selection, including when a toolbar is closed.
    pub fn claim_text_selection(&mut self, area: Area) {
        if area == Area::Empty || !area.is_valid(self) { return; }
        if self.keyboard.key_focus == area && self.keyboard.next_key_focus != area { return; }
        if self.keyboard.next_key_focus != area {
            self.set_key_focus(area);
        }
        self.keyboard.claim_text_selection(area);
    }

    /// Clear only this owner's selection registration, not a newer editor's focus.
    pub fn clear_text_selection(&mut self, area: Area) {
        if area == Area::Empty || self.keyboard.text_selection != area { return; }
        if self.keyboard.text_handles.is_some_and(|handles| handles.owner == area) {
            self.keyboard.text_handles = None;
            self.text_handle_magnifier(None);
        }
        self.keyboard.clear_text_selection(area);
        #[cfg(target_os = "android")]
        self.android_sync_text_actions();
    }

    pub(crate) fn hide_text_actions(&mut self, area: Area) {
        if !self.text_actions_active(area) { return; }
        self.keyboard.hide_text_actions(area);
        #[cfg(not(target_os = "android"))]
        if area.is_valid(self) { area.redraw(self); }
        #[cfg(target_os = "android")]
        self.android_sync_text_actions();
    }

    pub fn text_actions_active(&self, area: Area) -> bool {
        self.keyboard.text_actions.is_some_and(|request| request.area == area)
    }

    /// Android uses the system floating toolbar; source selection stays in its widget.
    pub fn show_text_actions(&mut self, area: Area, rect: Rect, capabilities: TextActionCapabilities) {
        if self.keyboard.text_handle_drag.is_some_and(|drag| drag.owner == area) { return; }
        self.claim_text_selection(area);
        if !TextInteraction::is_mobile() || !area.is_valid(self) || self.keyboard.next_key_focus != area { return; }
        let relative = Rect { pos: rect.pos - area.rect(self).pos, ..rect };
        self.keyboard.show_text_actions(area, crate::event::TextActionsAnchor::Rect(relative), capabilities);
    }

    /// Resolve painted selection/caret geometry only after parent layout is complete.
    pub fn show_text_actions_for_area(&mut self, owner: Area, anchor: Area, capabilities: TextActionCapabilities) {
        if self.keyboard.text_handle_drag.is_some_and(|drag| drag.owner == owner) { return; }
        self.claim_text_selection(owner);
        if !TextInteraction::is_mobile() || !owner.is_valid(self) || self.keyboard.next_key_focus != owner { return; }
        self.keyboard.show_text_actions(owner, crate::event::TextActionsAnchor::Area(anchor), capabilities);
    }

    /// Copies the given string to the clipboard.
    /// 
    /// Not available on tvOS.
    pub fn copy_to_clipboard(&mut self, content: &str) {
        self.platform_ops.push(CxOsOp::CopyToClipboard(ClipboardContent {
            text: content.to_owned(), html: None,
        }));
    }

    /// Copies a body-level HTML fragment together with its plain-text equivalent.
    pub fn copy_html_to_clipboard(&mut self, text: &str, html: &str) {
        self.platform_ops.push(CxOsOp::CopyToClipboard(ClipboardContent {
            text: text.to_owned(), html: Some(html.to_owned()),
        }));
    }

    pub fn start_dragging(&mut self, items: Vec<DragItem>) {
        self.platform_ops.iter().for_each(|p| {
            if let CxOsOp::StartDragging { .. } = p {
                panic!("start drag twice");
            }
        });
        self.platform_ops.push(CxOsOp::StartDragging(items));
    }

    pub fn set_cursor(&mut self, cursor: MouseCursor) {
        // PSESS: a request during a mouse move keeps the default arrow away (`crate::pointer`).
        self.pointer.requested = true;
        // down cursor overrides the hover cursor
        if let Some(p) = self.platform_ops.iter_mut().find(|p| match p {
            CxOsOp::SetCursor(_) => true,
            _ => false,
        }) {
            *p = CxOsOp::SetCursor(cursor)
        } else {
            self.platform_ops.push(CxOsOp::SetCursor(cursor))
        }
    }

    pub fn sweep_lock(&mut self, value: Area) {
        self.fingers.sweep_lock(value);
    }

    pub fn sweep_unlock(&mut self, value: Area) {
        self.fingers.sweep_unlock(value);
    }

    /// Stable recipient for deferred work created in this dispatch/draw scope.
    pub fn timer_owner(&self) -> Option<TimerOwner> { self.timer_owner }

    /// Set the destination inherited by timers created in this dispatch/draw scope.
    pub fn set_timer_owner(&mut self, owner: Option<TimerOwner>) -> Option<TimerOwner> {
        std::mem::replace(&mut self.timer_owner, owner)
    }

    pub fn with_timer_owner<R>(&mut self, owner: TimerOwner, f: impl FnOnce(&mut Self) -> R) -> R {
        let previous = self.set_timer_owner(Some(owner));
        let result = f(self);
        self.set_timer_owner(previous);
        result
    }

    /// Further narrow the inherited destination to a particular widget or store entry.
    pub fn set_timer_target(&mut self, target: u64) -> Option<TimerOwner> {
        if let Some(owner) = &mut self.timer_owner {
            let previous = *owner;
            owner.target = target;
            Some(previous)
        } else {
            None
        }
    }

    /// Look up the timer's recipient, consuming a one-shot registration.
    pub fn take_timer_owner(&mut self, timer_id: u64) -> Option<TimerOwner> {
        let &(owner, repeats) = self.timer_owners.get(&timer_id)?;
        if !repeats {
            self.timer_owners.remove(&timer_id);
        }
        Some(owner)
    }

    #[track_caller]
    pub fn start_timeout(&mut self, interval: f64) -> Timer {
        self.timer_id += 1;
        if let Some(owner) = self.timer_owner {
            self.timer_owners.insert(self.timer_id, (owner, false));
        }
        if let Some(trace) = &mut self.frame_trace {
            trace.start_timer(self.timer_id, std::panic::Location::caller(), false);
        }
        self.platform_ops.push(CxOsOp::StartTimer {
            timer_id: self.timer_id,
            interval,
            repeats: false,
        });
        Timer(self.timer_id)
    }

    #[track_caller]
    pub fn start_interval(&mut self, interval: f64) -> Timer {
        self.timer_id += 1;
        if let Some(owner) = self.timer_owner {
            self.timer_owners.insert(self.timer_id, (owner, true));
        }
        if let Some(trace) = &mut self.frame_trace {
            trace.start_timer(self.timer_id, std::panic::Location::caller(), true);
        }
        self.platform_ops.push(CxOsOp::StartTimer {
            timer_id: self.timer_id,
            interval,
            repeats: true,
        });
        Timer(self.timer_id)
    }

    pub fn stop_timer(&mut self, timer: Timer) {
        if timer.0 != 0 {
            self.timer_owners.remove(&timer.0);
            if let Some(trace) = &mut self.frame_trace {
                trace.stop_timer(timer.0);
            }
            self.platform_ops.push(CxOsOp::StopTimer(timer.0));
        }
    }

    /// PSESS: native window chrome follows the app's own light/dark theme rather than only
    /// the system setting: the Windows caption, the macOS title bar, menus and panels, and
    /// the X11 frame hint read by GTK-based window managers. Windows created later follow.
    pub fn set_window_dark_appearance(&mut self, dark: bool) {
        #[cfg(target_os = "windows")]
        crate::os::windows::win32_app::set_dark_appearance(dark);
        #[cfg(target_os = "macos")]
        crate::os::apple::macos::macos_app::set_dark_appearance(dark);
        #[cfg(all(target_os = "linux", not(linux_direct), not(target_env = "ohos")))]
        if crate::os::linux::wayland::active() {
            self.os.dark_appearance = Some(dark);
        } else {
            crate::os::linux::x11::xlib_app::set_dark_appearance(dark);
        }
        let _ = dark;
    }


    pub fn get_dpi_factor_of(&mut self, area: &Area) -> f64 {
        if let Some(draw_list_id) = area.draw_list_id() {
            let pass_id = self.draw_lists[draw_list_id].pass_id.unwrap();
            return self.get_delegated_dpi_factor(pass_id);
        }
        return 1.0;
    }
    
    pub fn get_pass_window_id(&self, mut pass_id: PassId) -> Option<WindowId> {
        for _ in 0..self.passes.live_count() {
            match self.passes.checked_index(pass_id)?.parent {
                CxPassParent::Window(window_id) => return Some(window_id),
                CxPassParent::Pass(parent) => pass_id = parent,
                _ => return None,
            }
        }
        None
    }

    pub fn get_delegated_dpi_factor(&mut self, pass_id: PassId) -> f64 {
        self.get_pass_window_id(pass_id)
            .filter(|&window| self.windows.is_created(window))
            .map_or(1.0, |window| self.windows[window].window_geom.dpi_factor)
    }

    #[track_caller]
    pub fn redraw_pass_and_parent_passes(&mut self, pass_id: PassId) {
        self.redraw_pass_tree(pass_id, PassWalk::Parents);
    }

    pub fn get_pass_rect(&self, pass_id: PassId, dpi: f64) -> Option<Rect> {
        match self.passes.checked_index(pass_id)?.pass_rect {
            Some(CxPassRect::Area(area)) => {
                let rect = area.rect(self);
                Some(Rect {
                    pos: (rect.pos * dpi).floor() / dpi,
                    size: (rect.size * dpi).ceil() / dpi,
                })
            }
            Some(CxPassRect::AreaOrigin(area, origin)) => {
                let rect = area.rect(self);
                Some(Rect {
                    pos: origin,
                    size: (rect.size * dpi).ceil() / dpi,
                })
            }
            /*Some(CxPassRect::ScaledArea(area, scale)) => {
                let rect = area.rect(self);
                Some(Rect {
                    pos: (rect.pos * dpi).floor() / dpi,
                    size: scale * (rect.size * dpi).ceil() / dpi,
                })
            }*/
            Some(CxPassRect::Size(size)) => Some(Rect {
                pos: DVec2::default(),
                size: (size * dpi).ceil() / dpi,
            }),
            None => None,
        }
    }

    pub fn get_pass_name(&self, pass_id: PassId) -> &str {
        &self.passes[pass_id].debug_name
    }

    pub fn set_draw_list_transform(&mut self, root: DrawListId, mat: &Mat4) {
        if self.draw_lists.checked_index(root).is_none() { return; }
        let mut transforms = self.view_transforms.take().unwrap_or_default();
        transforms.update(self, root, mat);
        transforms.epoch = self.draw_lists.mutation_epoch();
        self.view_transforms = Some(transforms);
    }

    #[track_caller]
    pub fn repaint_pass(&mut self, pass_id: PassId) {
        if let Some(trace) = &self.frame_trace {
            trace.redraw(std::panic::Location::caller());
        }
        self.passes.mark_dirty(Some(pass_id));
    }

    #[track_caller]
    pub fn repaint_pass_and_child_passes(&mut self, pass_id: PassId) {
        let caller = std::panic::Location::caller();
        self.passes.repaint_subtree(pass_id, || {
            if let Some(trace) = &self.frame_trace { trace.redraw(caller); }
        });
    }

    #[track_caller]
    pub fn redraw_pass_and_child_passes(&mut self, pass_id: PassId) {
        self.redraw_pass_tree(pass_id, PassWalk::Children);
    }

    #[track_caller]
    fn redraw_pass_tree(&mut self, pass_id: PassId, direction: PassWalk) {
        if self.in_draw_event { return; }
        let caller = std::panic::Location::caller();
        self.passes.visit(pass_id, direction, |list| {
            if let Some(list) = list {
                if let Some(trace) = &self.frame_trace { trace.redraw(caller); }
                self.new_draw_event.redraw_list_and_children(list);
            }
        });
    }

    #[track_caller]
    pub fn redraw_all(&mut self) {
        if let Some(trace) = &self.frame_trace {
            trace.redraw(std::panic::Location::caller());
        }
        self.passes.invalidate_windows(false);
        self.redraw_all_generation = self.redraw_all_generation.wrapping_add(1);
        self.new_draw_event.redraw_all = true;
    }

    #[track_caller]
    pub fn redraw_area(&mut self, area: Area) {
        if let Some(draw_list_id) = area.draw_list_id() {
            self.redraw_list(draw_list_id);
        }
    }
    
    #[track_caller]
    pub fn redraw_area_in_draw(&mut self, area: Area) {
        if let Some(draw_list_id) = area.draw_list_id() {
            self.redraw_list_in_draw(draw_list_id);
        }
    }
    
    #[track_caller]
    pub fn redraw_area_and_children(&mut self, area: Area) {
        if let Some(draw_list_id) = area.draw_list_id() {
            self.redraw_list_and_children(draw_list_id);
        }
    }

    #[track_caller]
    pub fn redraw_list(&mut self, draw_list_id: DrawListId) {
        if self.in_draw_event{
            return
        }
        self.redraw_list_in_draw(draw_list_id);
    }
    
    #[track_caller]
    pub fn redraw_list_in_draw(&mut self, draw_list_id: DrawListId) {
        if let Some(trace) = &self.frame_trace {
            trace.redraw(std::panic::Location::caller());
        }
        self.new_draw_event.redraw_list(draw_list_id);
    }

    #[track_caller]
    pub fn redraw_list_and_children(&mut self, draw_list_id: DrawListId) {
        if self.in_draw_event{
            return
        }
        if let Some(trace) = &self.frame_trace {
            trace.redraw(std::panic::Location::caller());
        }
        self.new_draw_event.redraw_list_and_children(draw_list_id);
    }

    pub fn get_ime_area_rect(&self) -> Rect {
        self.ime_area.rect(self)
    }

    pub fn update_area_refs(&mut self, old_area: Area, new_area: Area) -> Area {
        if old_area == Area::Empty {
            return new_area;
        }
        if self.ime_area == old_area {
            self.ime_area = new_area;
        }
        self.fingers.update_area(old_area, new_area);
        self.drag_drop.update_area(old_area, new_area);
        self.keyboard.update_area(old_area, new_area);
        self.windows.update_keyboard_focus_area(old_area, new_area);
        #[cfg(all(target_os = "linux", not(linux_direct), not(target_env = "ohos")))]
        self.linux_remap_text_input(old_area, new_area);
        #[cfg(target_os = "android")]
        if self.os.text_input.area == old_area {
            self.os.text_input.area = new_area;
        }

        new_area
    }

    pub fn set_key_focus(&mut self, focus_area: Area) {
        if self.keyboard.text_selection != focus_area {
            self.clear_text_selection(self.keyboard.text_selection);
        }
        #[cfg(target_os = "android")]
        if !self.has_key_focus(focus_area) || !self.os.ime_show_requested {
            self.os.ime_show_pending = true;
        }
        #[cfg(target_os = "android")]
        if self.os.text_input.area != focus_area && self.os.text_input.area != Area::Empty {
            self.android_clear_text_input(self.os.text_input.area);
        }
        self.keyboard.set_key_focus(focus_area);
    }

    /// Release an input that is closing without stealing a newer focus request.
    pub fn clear_key_focus_if(&mut self, focus_area: Area) -> bool {
        // An inactive window can close an editor without owning global key focus.
        self.windows.update_keyboard_focus_area(focus_area, Area::Empty);
        if focus_area != Area::Empty && self.keyboard.next_key_focus == focus_area {
            self.set_key_focus(Area::Empty);
            true
        } else {
            false
        }
    }

    pub fn revert_key_focus(&mut self) {
        #[cfg(target_os = "android")]
        if self.os.text_input.area != Area::Empty {
            self.android_clear_text_input(self.os.text_input.area);
        }
        self.keyboard.revert_key_focus();
    }

    pub fn has_key_focus(&self, focus_area: Area) -> bool {
        self.keyboard.has_key_focus(focus_area)
    }

    #[track_caller]
    pub fn new_next_frame(&mut self) -> NextFrame {
        if let Some(trace) = &self.frame_trace {
            trace.next_frame(std::panic::Location::caller());
        }
        let res = NextFrame(self.next_frame_id);
        self.next_frame_id += 1;
        self.new_next_frames.insert(res);
        res
    }

    pub fn send_trigger(&mut self, area: Area, trigger: Trigger) {
        if let Some(triggers) = self.triggers.get_mut(&area) {
            triggers.push(trigger);
        } else {
            let mut new_set = Vec::new();
            new_set.push(trigger);
            self.triggers.insert(area, new_set);
        }
    }

    pub fn set_global<T: 'static + Any + Sized>(&mut self, value: T) {
        if !self.globals.iter().any(|v| v.0 == TypeId::of::<T>()) {
            self.globals.push((TypeId::of::<T>(), Box::new(value)));
        }
    }

    pub fn get_global<T: 'static + Any>(&mut self) -> &mut T {
        let item = self
            .globals
            .iter_mut()
            .find(|v| v.0 == TypeId::of::<T>())
            .unwrap();
        item.1.downcast_mut().unwrap()
    }

    pub fn has_global<T: 'static + Any>(&mut self) -> bool {
        self.globals
            .iter_mut()
            .find(|v| v.0 == TypeId::of::<T>())
            .is_some()
    }

    pub fn global<T: 'static + Any + Default>(&mut self) -> &mut T {
        if !self.has_global::<T>() {
            self.set_global(T::default());
        }
        self.get_global::<T>()
    }

    pub fn spawner(&self) -> &Spawner {
        #[cfg(target_os = "ios")]
        self.ios_spawner_requested();
        #[cfg(target_os = "macos")]
        self.macos_spawner_requested();
        &self.spawner
    }

    pub fn http_request(&mut self, request_id: LiveId, request: HttpRequest) {
        self.platform_ops.push(CxOsOp::HttpRequest {
            request_id,
            request,
        });
    }
    
    pub fn cancel_http_request(&mut self, request_id: LiveId) {
        self.platform_ops.push(CxOsOp::CancelHttpRequest {
            request_id,
        });
    }
    /*
        pub fn web_socket_open(&mut self, request_id: LiveId, request: HttpRequest) {
            self.platform_ops.push(CxOsOp::WebSocketOpen{
                request,
                request_id,
            });
        }

        pub fn web_socket_send_binary(&mut self, request_id: LiveId, data: Vec<u8>) {
            self.platform_ops.push(CxOsOp::WebSocketSendBinary{
                request_id,
                data,
            });
        }
    */
    pub fn prepare_video_playback(
        &mut self,
        video_id: LiveId,
        source: VideoSource,
        external_texture_id: u32,
        autoplay: bool,
        should_loop: bool,
    ) {
        self.platform_ops.push(CxOsOp::PrepareVideoPlayback(
            video_id,
            source,
            external_texture_id,
            autoplay,
            should_loop,
        ));
    }

    pub fn begin_video_playback(&mut self, video_id: LiveId) {
        self.platform_ops.push(CxOsOp::BeginVideoPlayback(video_id));
    }

    pub fn pause_video_playback(&mut self, video_id: LiveId) {
        self.platform_ops.push(CxOsOp::PauseVideoPlayback(video_id));
    }

    pub fn resume_video_playback(&mut self, video_id: LiveId) {
        self.platform_ops
            .push(CxOsOp::ResumeVideoPlayback(video_id));
    }

    pub fn mute_video_playback(&mut self, video_id: LiveId) {
        self.platform_ops.push(CxOsOp::MuteVideoPlayback(video_id));
    }

    pub fn unmute_video_playback(&mut self, video_id: LiveId) {
        self.platform_ops
            .push(CxOsOp::UnmuteVideoPlayback(video_id));
    }

    pub fn cleanup_video_playback_resources(&mut self, video_id: LiveId) {
        self.platform_ops
            .push(CxOsOp::CleanupVideoPlaybackResources(video_id));
    }

    pub fn println_resources(&self) {
        println!("Num textures: {}", self.textures.0.pool.len());
    }

    pub fn open_system_savefile_dialog(&mut self) {
        self.platform_ops.push(CxOsOp::SaveFileDialog(FileDialog::new()));
    }

    pub fn open_system_openfile_dialog(&mut self) {
        self.platform_ops.push(CxOsOp::SelectFileDialog(FileDialog::new()));
    }

    pub fn open_system_savefolder_dialog(&mut self) {
        self.platform_ops.push(CxOsOp::SaveFolderDialog(FileDialog::new()));

    }

    pub fn open_system_openfolder_dialog(&mut self) {
        self.platform_ops.push(CxOsOp::SelectFolderDialog(FileDialog::new()));

    }

    pub fn event_id(&self) -> u64 {
        self.event_id
    }
}

#[macro_export]
macro_rules! register_component_factory {
    ( $ cx: ident, $ registry: ident, $ ty: ty, $ factory: ident) => {
        let module_id = LiveModuleId::from_str(&module_path!()).unwrap();
        if let Some((reg, _)) = $cx
            .live_registry
            .borrow()
            .components
            .get_or_create::<$registry>()
            .map
            .get(&LiveType::of::<$ty>())
        {
            if reg.module_id != module_id {
                panic!(
                    "Component already registered {} {}",
                    stringify!($ty),
                    reg.module_id
                );
            }
        }
        $cx.live_registry
            .borrow()
            .components
            .get_or_create::<$registry>()
            .map
            .insert(
                LiveType::of::<$ty>(),
                (
                    LiveComponentInfo {
                        name: LiveId::from_str_with_lut(stringify!($ty)).unwrap(),
                        module_id,
                    },
                    Box::new($factory()),
                ),
            );
    };
}
