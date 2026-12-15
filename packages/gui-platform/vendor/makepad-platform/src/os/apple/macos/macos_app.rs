use crate::file_dialogs::FileDialog;
use crate::os::window_state::{PendingWindowState, WindowStateChange};
use super::wake::{self, WakeGate};

// CVDisplayLink supports the macOS 13 deployment target. Its callback runs on
// a CoreVideo thread and only posts an event; all UI work stays on AppKit.
type DisplayLinkRef = *mut c_void;
type DisplayLinkCallback = extern "C" fn(
    DisplayLinkRef, *const c_void, *const c_void, u64, *mut u64, *mut c_void,
) -> CVReturn;

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVDisplayLinkCreateWithCGDisplay(display_id: u32, link: *mut DisplayLinkRef) -> CVReturn;
    fn CVDisplayLinkSetOutputCallback(link: DisplayLinkRef, callback: DisplayLinkCallback, data: *mut c_void) -> CVReturn;
    fn CVDisplayLinkStart(link: DisplayLinkRef) -> CVReturn;
    fn CVDisplayLinkStop(link: DisplayLinkRef) -> CVReturn;
    fn CVDisplayLinkRelease(link: DisplayLinkRef);
}

// The main queue is serviced in AppKit's common run-loop modes. An NSEvent
// can instead be consumed by a nested tracking/modal loop before we see it.
#[link(name = "System")]
extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_async_f(queue: *const c_void, context: *mut c_void, callback: extern "C" fn(*mut c_void));
}

static WAKE: WakeGate = WakeGate::new();

fn dispatch_wake() {
    extern "C" fn drain(_: *mut c_void) {
        let work = WAKE.take();
        if work != 0 {
            MacosApp::async_callback(MacosEvent::Wake(work));
        }
    }
    // No pointers into Cx, a window or the Metal completion are captured.
    unsafe { dispatch_async_f(std::ptr::addr_of!(_dispatch_main_q).cast(), std::ptr::null_mut(), drain) };
}

fn post_wake(work: u8) {
    if WAKE.request(work) { dispatch_wake(); }
}

pub(crate) fn post_ui_wake() {
    post_wake(wake::UI);
}

pub(in crate::os::apple) fn post_surface_ready() {
    post_wake(wake::RENDER);
}

pub(super) fn post_surface_wake() {
    post_wake(wake::RESUME);
}

extern "C" fn display_link_tick(
    _: DisplayLinkRef, _: *const c_void, _: *const c_void, _: u64, _: *mut u64, _: *mut c_void,
) -> CVReturn {
    post_wake(wake::DISPLAY);
    0
}

use {
    std::{
        rc::Rc,
        cell::{Cell, RefCell},
        time::Instant,
        collections::{HashMap, VecDeque},
        os::raw::c_void,
    },
    crate::{
        makepad_live_id::*,
        makepad_math::DVec2,
        os::{
            apple::apple_sys::*,
            macos::{
                macos_delegates::*,
                macos_event::*,
                macos_window::MacosWindow,
            },
            apple_util::{
                nsstring_to_string,
                str_to_nsstring,
                keycode_to_menu_key,
                get_event_keycode,
                get_event_key_modifier
            },
            cx_native::EventFlow,
        },
        //macos_menu::{
        //    CxCommandSetting
        //},
        //turtle::{
        //    Rect
        //},
        event::{
            KeyCode,
            KeyEvent,
            TextInputEvent,
            TextClipboardEvent,
            TimerEvent,
            KeyModifiers,
        },
        cursor::MouseCursor,
        macos_menu::MacosMenu,
        window::WindowId,
    }
};

// this is unsafe, however we don't have much choice since the system calls into
// the objective C entrypoints we need to enter our eventloop
// So wherever we put this boundary, it will be unsafe

pub static mut MACOS_CLASSES: *const MacosClasses = 0 as *const _;

thread_local! {
    pub static MACOS_APP: RefCell<Option<MacosApp>> = RefCell::new(None);
}

pub fn with_macos_app<R>(f: impl FnOnce(&mut MacosApp) -> R) -> R {
    MACOS_APP.with_borrow_mut(|app| {
        f(app.as_mut().unwrap())
    })
}

/// The borrowed AppKit content view for a live Makepad window, on the UI thread.
pub fn webview_host(window: WindowId) -> ObjcId {
    MACOS_APP.with_borrow(|app| {
        app.as_ref()
            .and_then(|app| app.cocoa_windows.iter().find(|entry| entry.0 == window))
            .map_or(nil, |entry| entry.2)
    })
}

pub fn init_macos_app_global(event_callback: Box<dyn FnMut(MacosEvent) -> EventFlow>) {
    unsafe {
        MACOS_CLASSES = Box::into_raw(Box::new(MacosClasses::new()));
    }
    MACOS_APP.with(|app| {
        *app.borrow_mut() = Some(MacosApp::new(event_callback));
    })
}

pub fn get_macos_class_global() -> &'static MacosClasses {
    unsafe {
        &*(MACOS_CLASSES)
    }
}

/// PSESS: the native title bars, menus and system panels follow the app's light/dark theme
/// rather than only the system setting (`Cx::set_window_dark_appearance`).
pub fn set_dark_appearance(dark: bool) {
    unsafe {
        let name = str_to_nsstring(if dark {"NSAppearanceNameDarkAqua"} else {"NSAppearanceNameAqua"});
        let appearance: ObjcId = msg_send![class!(NSAppearance), appearanceNamed: name];
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![ns_app, setAppearance: appearance];
    }
}

#[derive(Clone)]
pub struct CocoaTimer {
    timer_id: u64,
    nstimer: ObjcId,
    repeats: bool
}

pub struct MacosClasses {
    pub window: *const Class,
    pub window_delegate: *const Class,
    pub menu_delegate: *const Class,
    pub app_delegate: *const Class,
    pub menu_target: *const Class,
    pub view: *const Class,
    pub timer_delegate: *const Class,
}

impl MacosClasses {
    pub fn new() -> Self {
        /*let const_attributes = vec![
            RcObjcId::from_unowned(NonNull::new(str_to_nsstring("NSMarkedClauseSegment")).unwrap()).forget(),
            RcObjcId::from_unowned(NonNull::new(str_to_nsstring("NSGlyphInfo")).unwrap()).forget(),
        ];*/
        Self {
            timer_delegate: define_macos_timer_delegate(),
            window: define_macos_window_class(),
            window_delegate: define_macos_window_delegate(),
            menu_delegate: define_menu_delegate(),
            app_delegate: define_app_delegate(),
            menu_target: define_menu_target_class(),
            view: define_cocoa_view_class(),
        }
    }
}

pub struct MacosApp {
    menu_delegate_instance: ObjcId,
    //app_delegate_instance: ObjcId,
    pub time_start: Instant,
    timer_delegate_instance: ObjcId,
    timers: Vec<CocoaTimer>,
    executor_timer: ObjcId,
    fallback_frame_timer: ObjcId,
    paced_frame: Option<(Instant, ObjcId)>,
    pub cocoa_windows: Vec<(WindowId, ObjcId, ObjcId)>,
    last_key_mod: KeyModifiers,
    #[allow(unused)]
    pasteboard: ObjcId,
    startup_focus_hack_ran: bool,
    event_callback: Option<Box<dyn FnMut(MacosEvent) -> EventFlow >>,
    pending_window_state: PendingWindowState,
    pending_events: VecDeque<MacosEvent>,
    exiting: bool,
    animation_screen: Option<ObjcId>,
    display_link: DisplayLinkRef,
    
    pub cursors: HashMap<MouseCursor, ObjcId>,
    pub current_cursor: MouseCursor,
    //current_ns_event: Option<ObjcId>,
}

impl MacosApp {
    pub fn new(event_callback: Box<dyn FnMut(MacosEvent) -> EventFlow>) -> MacosApp {
        unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let app_delegate_instance: ObjcId = msg_send![get_macos_class_global().app_delegate, new];
            
            let () = msg_send![ns_app, setDelegate: app_delegate_instance];
            let () = msg_send![ns_app, setActivationPolicy: NSApplicationActivationPolicy::NSApplicationActivationPolicyRegular as i64];
            let workspace: ObjcId = msg_send![class!(NSWorkspace), sharedWorkspace];
            let center: ObjcId = msg_send![workspace, notificationCenter];
            let () = msg_send![center, addObserver: app_delegate_instance
                selector: sel!(surfaceWorkspaceDidWake:)
                name: str_to_nsstring("NSWorkspaceDidWakeNotification") object: nil];
            
            
            // Construct the bits that are shared between windows
            MacosApp {
                startup_focus_hack_ran: false,
                pasteboard: msg_send![class!(NSPasteboard), generalPasteboard],
                time_start: Instant::now(),
                timer_delegate_instance: msg_send![get_macos_class_global().timer_delegate, new],
                menu_delegate_instance: msg_send![get_macos_class_global().menu_delegate, new],
                //app_delegate_instance,
                timers: Vec::new(),
                executor_timer: nil,
                fallback_frame_timer: nil,
                paced_frame: None,
                cocoa_windows: Vec::new(),
                pending_events: VecDeque::new(),
                exiting: false,
                animation_screen: None,
                display_link: std::ptr::null_mut(),
                last_key_mod: KeyModifiers {..Default::default()},
                event_callback: Some(event_callback),
                pending_window_state: PendingWindowState::default(),
                cursors: HashMap::new(),
                current_cursor: MouseCursor::Default,
                //current_ns_event: None,
            }
        }
    }

    pub(super) fn paced_frame_pending(&self) -> bool {
        self.paced_frame.is_some()
    }

    pub(super) fn set_animation_screen(&mut self, screen: Option<ObjcId>, deadline: Option<Instant>) {
        // CVDisplayLink on macOS 13 has no rate control. For capped work use
        // one common-mode timer, never a full-rate stream of rejected ticks.
        let deadline = screen.and(deadline);
        if self.paced_frame.map(|(due, _)| due) != deadline {
            if let Some((_, timer)) = self.paced_frame.take() {
                unsafe { let () = msg_send![timer, invalidate]; }
            }
            self.paced_frame = deadline.map(|due| {
                let delay = due.saturating_duration_since(Instant::now()).as_secs_f64();
                (due, unsafe { self.add_timer(delay, false) })
            });
        }
        let screen = screen.filter(|_| deadline.is_none());
        if self.animation_screen == screen {
            return;
        }
        unsafe {
            if !self.display_link.is_null() {
                CVDisplayLinkStop(self.display_link);
                CVDisplayLinkRelease(self.display_link);
                self.display_link = std::ptr::null_mut();
            }
            if self.fallback_frame_timer != nil {
                let () = msg_send![self.fallback_frame_timer, invalidate];
                self.fallback_frame_timer = nil;
            }
            // Retain cached identity across display changes; never dereference a
            // stale NSScreen or allocate its deviceDescription on every frame.
            if let Some(previous) = self.animation_screen.filter(|screen| *screen != nil) {
                let () = msg_send![previous, release];
            }
            self.animation_screen = screen;
            let Some(screen) = screen else { return };
            let mut display = CGMainDisplayID();
            if screen != nil {
                let _: ObjcId = msg_send![screen, retain];
                let description: ObjcId = msg_send![screen, deviceDescription];
                let key = str_to_nsstring("NSScreenNumber");
                let number: ObjcId = msg_send![description, objectForKey: key];
                if number != nil {
                    display = msg_send![number, unsignedIntValue];
                }
            }
            let mut link = std::ptr::null_mut();
            if CVDisplayLinkCreateWithCGDisplay(display, &mut link) != 0
                || CVDisplayLinkSetOutputCallback(link, display_link_tick, std::ptr::null_mut()) != 0
                || CVDisplayLinkStart(link) != 0
            {
                if !link.is_null() {
                    CVDisplayLinkRelease(link);
                }
                self.fallback_frame_timer = self.add_timer(1.0 / 60.0, true);
                crate::warning!("Could not start CVDisplayLink for display {display}; using paced timer");
                return;
            }
            self.display_link = link;
        }
    }

    pub(super) fn animation_active(&self) -> bool {
        self.animation_screen.is_some()
    }

    // makepad-futures has no task-ready callback. PSESS doesn't obtain the
    // optional spawner, so it never installs this compatibility timer.
    pub(super) fn start_executor_timer(&mut self) {
        if self.executor_timer == nil {
            self.executor_timer = unsafe { self.add_timer(0.250, true) };
        }
    }

    pub fn init_quit_menu(&mut self){
        self.update_macos_menu(
            &MacosMenu::Main{items:vec![MacosMenu::Sub{
                name:"Makepad".to_string(),
                items:vec![MacosMenu::Item{
                    command:live_id!(quit),
                    key:KeyCode::KeyQ,
                    shift: false,
                    enabled: true,
                    name:"Quit Example".to_string()
                }]
            }]}
        );
    }
    
    // Determines whether to show your application in the dock when it runs. The default value is true. 
    pub fn show_in_dock(&mut self, show: bool)  {
        unsafe{
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            if show {
                let () = msg_send![ns_app, setActivationPolicy: NSApplicationActivationPolicy::NSApplicationActivationPolicyRegular as i64];
            } else {
                let () = msg_send![ns_app, setActivationPolicy: NSApplicationActivationPolicy::NSApplicationActivationPolicyAccessory as i64]; 
            }
        }
    }
    pub fn update_macos_menu(&mut self, menu: &MacosMenu) {
        unsafe fn make_menu(
            parent_menu: ObjcId,
            delegate: ObjcId,
            menu_target_class: *const Class,
            menu: &MacosMenu,
        ) {
            
            match menu {
                MacosMenu::Main {items} => {
                    let main_menu: ObjcId = msg_send![class!(NSMenu), new];
                    let () = msg_send![main_menu, setTitle: str_to_nsstring("MainMenu")];
                    let () = msg_send![main_menu, setAutoenablesItems: NO];
                    let () = msg_send![main_menu, setDelegate: delegate];
                    
                    for item in items {
                        make_menu(main_menu, delegate, menu_target_class, item);
                    }
                    let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
                    let () = msg_send![
                        ns_app,
                        setMainMenu: main_menu
                    ];
                },
                MacosMenu::Sub {name, items} => {
                    let sub_menu: ObjcId = msg_send![class!(NSMenu), new];
                    let () = msg_send![sub_menu, setTitle: str_to_nsstring(name)];
                    let () = msg_send![sub_menu, setAutoenablesItems: NO];
                    let () = msg_send![sub_menu, setDelegate: delegate];
                    // append item to parebt
                    let sub_item: ObjcId = msg_send![
                        parent_menu,
                        addItemWithTitle: str_to_nsstring(name)
                        action: nil
                        keyEquivalent: str_to_nsstring("")
                    ];
                    // connect submenu
                    let () = msg_send![parent_menu, setSubmenu: sub_menu forItem: sub_item];
                    for item in items {
                        make_menu(sub_menu, delegate, menu_target_class, item);
                    }
                },
                MacosMenu::Item {name, command, shift, key, enabled} => {
                    
                    let sub_item: ObjcId = msg_send![
                        parent_menu,
                        addItemWithTitle: str_to_nsstring(name)
                        action: sel!(menuAction:)
                        keyEquivalent: str_to_nsstring(keycode_to_menu_key(*key, *shift))
                    ];
                    let target: ObjcId = msg_send![menu_target_class, new];
                    let () = msg_send![sub_item, setTarget: target];
                    let () = msg_send![sub_item, setEnabled: if *enabled {YES}else {NO}];
                    /*
                    let command_usize = if let Ok(mut status_map) = status_map.lock() {
                        if let Some(id) = status_map.command_to_usize.get(&command) {
                            *id
                        }
                        else {
                            let id = status_map.status_to_usize.len();
                            status_map.command_to_usize.insert(*command, id);
                            status_map.usize_to_command.insert(id, *command);
                            id
                        }
                    }
                    else {
                        panic!("cannot lock cmd_map");
                    };*/
                    
                    //(*target).set_ivar("macos_app_ptr", GLOBAL_COCOA_APP as *mut _ as *mut c_void);
                    (*target).set_ivar("command_u64", command.0);
                },
                MacosMenu::Line => {
                    let sep_item: ObjcId = msg_send![class!(NSMenuItem), separatorItem];
                    let () = msg_send![
                        parent_menu,
                        addItem: sep_item
                    ];
                }
            }
        }
        unsafe {
            make_menu(nil, self.menu_delegate_instance, get_macos_class_global().menu_target, menu);
        }
    }
    /*
    pub fn startup_focus_hack(&mut self) {
        
        unsafe {
            self.startup_focus_hack_ran = true;
            if !self.startup_focus_hack_ran {
                self.startup_focus_hack_ran = true;
                
                //let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
                //let active: bool = msg_send![ns_app, isActive];
                //if !active {
                let dock_bundle_id = str_to_nsstring("com.apple.dock");
                let dock_array: ObjcId = msg_send![
                    class!(NSRunningApplication),
                    runningApplicationsWithBundleIdentifier: dock_bundle_id
                ];
                let my_app: ObjcId = msg_send![
                    class!(NSRunningApplication),
                    runningApplicationWithProcessIdentifier: std::process::id()
                ];
                let dock_array_len: u64 = msg_send![dock_array, count];
                if dock_array_len == 0 {
                    panic!("Dock not running"); 
                } else {
                    let dock: ObjcId = msg_send![dock_array, objectAtIndex: 0];
                        let _status: BOOL = msg_send![
                            dock, 
                            activateWithOptions: NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps
                        ];
                        //let ns_running_app: ObjcId = msg_send![class!(NSRunningApplication), currentApplication];
                    
                    let () = msg_send![
                        my_app,
                        activateWithOptions: NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps
                    ];
                    let () = msg_send![self.cocoa_windows[0].0, makeKeyAndOrderFront: nil];
                }
                //}
            }
        }
    }*/
    pub fn startup_focus_hack(&mut self) {
        return
        unsafe {
            if !self.startup_focus_hack_ran {
                self.startup_focus_hack_ran = true;
                let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
                let active: bool = msg_send![ns_app, isActive];
                if !active {
                    let dock_bundle_id: ObjcId = str_to_nsstring("com.apple.dock");
                    let dock_array: ObjcId = msg_send![
                        class!(NSRunningApplication),
                        runningApplicationsWithBundleIdentifier: dock_bundle_id
                    ];
                    let dock_array_len: u64 = msg_send![dock_array, count];
                    if dock_array_len == 0 {
                        panic!("Dock not running");
                    } else {
                        let dock: ObjcId = msg_send![dock_array, objectAtIndex: 0];
                        let _status: BOOL = msg_send![
                            dock,
                            activateWithOptions: NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps
                        ];
                        let ns_running_app: ObjcId = msg_send![class!(NSRunningApplication), currentApplication];
                        let () = msg_send![
                            ns_running_app,
                            activateWithOptions: NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps
                        ];
                    }
                }
            }
        }
    }
    
    pub fn time_now(&self) -> f64 {
        let time_now = Instant::now(); //unsafe {mach_absolute_time()};
        (time_now.duration_since(self.time_start)).as_secs_f64() 
    }
    
    unsafe fn event_window_input(ns_event: ObjcId) -> Option<(WindowId, Rc<Cell<bool>>)> {
        let window: ObjcId = msg_send![ns_event, window];
        if window == nil {
            return None;
        }
        let delegate: ObjcId = msg_send![window, delegate];
        if delegate == nil {
            return None;
        }
        let is_macos_delegate: BOOL = msg_send![delegate, isKindOfClass: get_macos_class_global().window_delegate];
        if is_macos_delegate != YES {
            return None;
        }
        let ptr: *mut c_void = *(*delegate).get_ivar("macos_window_ptr");
        if ptr.is_null() {
            return None;
        }
        let window = &*(ptr as *const MacosWindow);
        Some((window.window_id, window.ime_key_consumed.clone()))
    }

    unsafe fn is_webview_responder(mut view: ObjcId) -> bool {
        let Some(webview) = Class::get("WKWebView") else { return false };
        while view != nil {
            let is_webview: BOOL = msg_send![view, isKindOfClass: webview];
            if is_webview == YES {
                return true;
            }
            let is_view: BOOL = msg_send![view, isKindOfClass: class!(NSView)];
            if is_view != YES {
                return false;
            }
            view = msg_send![view, superview];
        }
        false
    }

    unsafe fn event_targets_webview(ns_event: ObjcId, ev_type: NSEventType) -> bool {
        match ev_type {
            NSEventType::NSKeyDown | NSEventType::NSKeyUp | NSEventType::NSFlagsChanged => {
                let window: ObjcId = msg_send![ns_event, window];
                if window == nil {
                    return false;
                }
                let is_key: BOOL = msg_send![window, isKeyWindow];
                let responder: ObjcId = msg_send![window, firstResponder];
                is_key == YES && Self::is_webview_responder(responder)
            }
            NSEventType::NSScrollWheel => {
                let window: ObjcId = msg_send![ns_event, window];
                if window == nil {
                    return false;
                }
                let content: ObjcId = msg_send![window, contentView];
                if content == nil {
                    return false;
                }
                // hitTest: expects coordinates in the receiver's superview.
                let point: NSPoint = msg_send![ns_event, locationInWindow];
                let parent: ObjcId = msg_send![content, superview];
                let point = if parent == nil {
                    point
                } else {
                    msg_send![parent, convertPoint: point fromView: nil]
                };
                Self::is_webview_responder(msg_send![content, hitTest: point])
            }
            _ => false,
        }
    }

    unsafe fn process_ns_event(ns_event: ObjcId) {
        let ev_type: NSEventType = msg_send![ns_event, type];
        // WebKit handles these through AppKit (wheel turns are forwarded by the form bridge).
        if Self::event_targets_webview(ns_event, ev_type) {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let () = msg_send![ns_app, sendEvent: ns_event];
            return;
        }
        // sendEvent can invoke responder/IME callbacks or change/close the key window.
        // Preserve the event's own source, never a later key window or widget focus.
        let source = match ev_type {
            NSEventType::NSKeyDown | NSEventType::NSKeyUp | NSEventType::NSFlagsChanged => {
                Self::event_window_input(ns_event)
            }
            _ => None,
        };
        let window_id = source.as_ref().map(|(window, _)| *window);
        if let Some((_, consumed)) = &source { consumed.set(false); }
        // Let the native menu consume a shortcut once, before the text input
        // context or the app's raw-key handlers can interpret the same key.
        if ev_type == NSEventType::NSKeyDown && source.is_some() && super::key_equivalent::perform(ns_event) {
            return;
        }
        
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![ns_app, sendEvent: ns_event];
        
        if ev_type as u64 == 21 { // some missing event from cocoa-rs crate
            return;
        }
        
        match ev_type {
            NSEventType::NSKeyUp => {
                let Some(window_id) = window_id else { return };
                if let Some(key_code) = get_event_keycode(ns_event) {
                    let modifiers = get_event_key_modifier(ns_event);
                    //let key_char = get_event_char(ns_event);
                    let is_repeat: bool = msg_send![ns_event, isARepeat];
                    let time = with_macos_app(|app| app.time_now());
                    MacosApp::do_callback(
                        MacosEvent::KeyUp(window_id, KeyEvent {
                            key_code: key_code,
                            //key_char: key_char,
                            is_repeat: is_repeat,
                            modifiers: modifiers,
                            time
                        })
                    );
                }
            },
            NSEventType::NSKeyDown => {
                if source.as_ref().is_some_and(|(_, consumed)| consumed.get()) { return; }
                let Some(window_id) = window_id else { return };
                if let Some(key_code) = get_event_keycode(ns_event) {
                    let modifiers = get_event_key_modifier(ns_event);
                    //let key_char = get_event_char(ns_event);
                    let is_repeat: bool = msg_send![ns_event, isARepeat];
                    //let is_return = if let KeyCode::Return = key_code{true} else{false};
                    
                    
                    #[cfg(target_os = "macos")]
                    match key_code {
                        KeyCode::KeyV => if modifiers.logo || modifiers.control {
                            let request = crate::event::TextPasteShortcutEvent::new(modifiers);
                            MacosApp::do_callback(MacosEvent::TextPasteShortcut(window_id, request.clone()));
                            if request.allowed.get() {
                                let pasteboard: ObjcId = with_macos_app(|app| app.pasteboard);
                                let nsstring: ObjcId = msg_send![pasteboard, stringForType: NSStringPboardType];
                                if nsstring != std::ptr::null_mut() {
                                    let string = nsstring_to_string(nsstring);
                                    MacosApp::do_callback(
                                        MacosEvent::TextInput(window_id, TextInputEvent {
                                            input: string,
                                            was_paste: true,
                                            replace_last: false
                                        })
                                    );
                                }
                            }
                        },
                        KeyCode::KeyC => if modifiers.logo || modifiers.control {
                            let pasteboard: ObjcId = with_macos_app(|app| app.pasteboard);
                            let response = Rc::new(RefCell::new(None));
                            MacosApp::do_callback(
                                MacosEvent::TextCopy(window_id, TextClipboardEvent {
                                    response: response.clone()
                                })
                            );
                            let response = response.borrow();
                            if let Some(response) = response.as_ref() {
                                let nsstring = str_to_nsstring(&response);
                                let array: ObjcId = msg_send![class!(NSArray), arrayWithObject: NSStringPboardType];
                                let () = msg_send![pasteboard, declareTypes: array owner: nil];
                                let () = msg_send![pasteboard, setString: nsstring forType: NSStringPboardType];
                            }
                        },
                        KeyCode::KeyX => if modifiers.logo || modifiers.control {
                            let pasteboard: ObjcId = with_macos_app(|app| app.pasteboard);
                            let response = Rc::new(RefCell::new(None));
                            MacosApp::do_callback(
                                MacosEvent::TextCut(window_id, TextClipboardEvent {
                                    response: response.clone()
                                })
                            );
                            let response = response.borrow();
                            if let Some(response) = response.as_ref() {
                                let nsstring = str_to_nsstring(&response);
                                let array: ObjcId = msg_send![class!(NSArray), arrayWithObject: NSStringPboardType];
                                let () = msg_send![pasteboard, declareTypes: array owner: nil];
                                let () = msg_send![pasteboard, setString: nsstring forType: NSStringPboardType];
                            }
                        },
                        _ => {}
                    }
                    let time = with_macos_app(|app: &mut MacosApp| app.time_now());
                    MacosApp::do_callback(
                        MacosEvent::KeyDown(window_id, KeyEvent {
                            key_code: key_code,
                            is_repeat: is_repeat,
                            modifiers: modifiers,
                            time
                        })
                    );
                    /*
                    if is_return{
                        self.do_callback(&mut vec![
                            Event::TextInput(TextInputEvent{
                                input:"\n".to_string(),
                                was_paste:false,
                                replace_last:false
                            })
                        ]);
                    }*/
                    
                    
                    
                }
            },
            NSEventType::NSFlagsChanged => {
                let modifiers = get_event_key_modifier(ns_event);
                let last_key_mod = with_macos_app(|app| app.last_key_mod.clone());
                with_macos_app(|app| app.last_key_mod = modifiers.clone());
                let Some(window_id) = window_id else { return };
                let mut events = Vec::new();
                fn add_event(window_id: WindowId, time: f64, old: bool, new: bool, modifiers: KeyModifiers, events: &mut Vec<MacosEvent>, key_code: KeyCode) {
                    if old != new {
                        let event = KeyEvent {
                            key_code: key_code,
                            //key_char: '\0',
                            is_repeat: false,
                            modifiers: modifiers,
                            time: time
                        };
                        if new {
                            events.push(MacosEvent::KeyDown(window_id, event));
                        }
                        else {
                            events.push(MacosEvent::KeyUp(window_id, event));
                        }
                    }
                }
                let time = with_macos_app(|app| app.time_now());
                add_event(window_id, time, last_key_mod.shift, modifiers.shift, modifiers.clone(), &mut events, KeyCode::Shift);
                add_event(window_id, time, last_key_mod.alt, modifiers.alt, modifiers.clone(), &mut events, KeyCode::Alt);
                add_event(window_id, time, last_key_mod.logo, modifiers.logo, modifiers.clone(), &mut events, KeyCode::Logo);
                add_event(window_id, time, last_key_mod.control, modifiers.control, modifiers.clone(), &mut events, KeyCode::Control);
                if events.len() >0 {
                    for event in events {
                        MacosApp::do_callback(event);
                    }
                }
            },
            NSEventType::NSMouseEntered => {},
            NSEventType::NSMouseExited => {},
            NSEventType::NSScrollWheel => {
                let window: ObjcId = msg_send![ns_event, window];
                if window == nil {
                    return
                }
                let window_delegate: ObjcId = msg_send![window, delegate];
                if window_delegate == nil {
                    return
                }
                let ptr: *mut c_void = *(*window_delegate).get_ivar("macos_window_ptr");
                let cocoa_window = &mut *(ptr as *mut MacosWindow);
                let dx: f64 = msg_send![ns_event, scrollingDeltaX];
                let dy: f64 = msg_send![ns_event, scrollingDeltaY];
                let has_prec: BOOL = msg_send![ns_event, hasPreciseScrollingDeltas];
                return if has_prec == YES {
                    cocoa_window.send_scroll(DVec2 {x: -dx, y: -dy}, get_event_key_modifier(ns_event), false);
                } else {
                    cocoa_window.send_scroll(DVec2 {x: -dx * 32., y: -dy * 32.}, get_event_key_modifier(ns_event), true);
                }
            },
            NSEventType::NSEventTypePressure => {
            },
            _ => (),
        }
    }
    
    pub fn event_loop() {
        unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let () = msg_send![ns_app, finishLaunching];
            WAKE.start();
            dispatch_wake();
            while !with_macos_app(|app| app.exiting) {
                let pool: ObjcId = msg_send![class!(NSAutoreleasePool), new];
                let ns_until: ObjcId = msg_send![class!(NSDate), distantFuture];
                let ns_event: ObjcId = msg_send![
                    ns_app,
                    nextEventMatchingMask: NSEventMask::NSAnyEventMask as u64 | NSEventMask::NSEventMaskPressure as u64
                    untilDate: ns_until
                    inMode: NSDefaultRunLoopMode
                    dequeue: YES
                ];
                if ns_event != nil {
                    Self::process_ns_event(ns_event);
                }
                let () = msg_send![pool, release];
            }
        }
    }

    fn shutdown(&mut self) {
        self.exiting = true;
        WAKE.stop();
        self.set_animation_screen(None, None);
        unsafe {
            for timer in self.timers.drain(..) {
                let () = msg_send![timer.nstimer, invalidate];
            }
            if self.executor_timer != nil {
                let () = msg_send![self.executor_timer, invalidate];
                self.executor_timer = nil;
            }
        }
    }

    fn defer(&mut self, event: MacosEvent) {
        // AppKit can notify synchronously, or run a modal loop while Cx is
        // borrowed. Keep async work, but never replay synchronous queries.
        match event {
            MacosEvent::AppGotFocus(id) => self.pending_window_state.focus(id, true),
            MacosEvent::AppLostFocus(id) => self.pending_window_state.focus(id, false),
            MacosEvent::WindowGeomChange(change) => self.pending_window_state.geometry(change),
            MacosEvent::Wake(work) => {
                for pending in &mut self.pending_events {
                    if let MacosEvent::Wake(previous) = pending {
                        *previous |= work;
                        return;
                    }
                }
                self.pending_events.push_back(event);
            }
            MacosEvent::Timer(timer) => {
                for pending in &mut self.pending_events {
                    if let MacosEvent::Timer(previous) = pending {
                        if previous.timer_id == timer.timer_id {
                            previous.time = timer.time;
                            return;
                        }
                    }
                }
                self.pending_events.push_back(MacosEvent::Timer(timer));
            }
            MacosEvent::WindowClosed(_) | MacosEvent::MacosMenuCommand(_) => self.pending_events.push_back(event),
            _ => (),
        }
    }

    fn next_pending(&mut self) -> Option<MacosEvent> {
        Some(match self.pending_window_state.pop_front() {
            Some(WindowStateChange::Focus(id, true)) => MacosEvent::AppGotFocus(id),
            Some(WindowStateChange::Focus(id, false)) => MacosEvent::AppLostFocus(id),
            Some(WindowStateChange::Geometry(change)) => MacosEvent::WindowGeomChange(change),
            None => return self.pending_events.pop_front(),
        })
    }

    // Timers and dispatch callbacks may run many times without returning
    // from nextEventMatchingMask:. Bound their autoreleases independently.
    fn async_callback(event: MacosEvent) {
        let pool: ObjcId = unsafe { msg_send![class!(NSAutoreleasePool), new] };
        Self::do_callback(event);
        unsafe { let () = msg_send![pool, release]; }
    }

    pub fn do_callback(mut event: MacosEvent) {
        let Some(mut callback) = with_macos_app(|app| app.event_callback.take()) else {
            with_macos_app(|app| if !app.exiting { app.defer(event); });
            return;
        };
        loop {
            match callback(event) {
                EventFlow::Exit => {
                    with_macos_app(Self::shutdown);
                    unsafe {
                        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
                        let () = msg_send![ns_app, terminate: nil];
                    }
                    break;
                }
                EventFlow::Poll => post_wake(wake::RENDER),
                EventFlow::Wait => (),
            }
            let Some(pending) = with_macos_app(Self::next_pending) else {
                with_macos_app(|app| app.event_callback = Some(callback));
                break;
            };
            event = pending;
        }
    }

    pub fn set_mouse_cursor(&mut self, cursor: MouseCursor) {
        if self.current_cursor != cursor {
            self.current_cursor = cursor;
            // todo set it on all windows
            unsafe {
                for (_, window, view) in &self.cocoa_windows {
                    let _: () = msg_send![
                        *window,
                        invalidateCursorRectsForView: *view
                    ];
                }
            }
        }
    }
    
    unsafe fn add_timer(&self, interval: f64, repeats: bool) -> ObjcId {
        let timer: ObjcId = msg_send![
            class!(NSTimer),
            timerWithTimeInterval: interval
            target: self.timer_delegate_instance
            selector: sel!(receivedTimer:)
            userInfo: nil
            repeats: if repeats { YES } else { NO }
        ];
        let run_loop: ObjcId = msg_send![class!(NSRunLoop), mainRunLoop];
        let () = msg_send![run_loop, addTimer: timer forMode: NSRunLoopCommonModes];
        timer
    }

    pub fn start_timer(&mut self, timer_id: u64, interval: f64, repeats: bool) {
        let nstimer = unsafe { self.add_timer(interval, repeats) };
        self.timers.push(CocoaTimer { timer_id, nstimer, repeats });
    }

    pub fn stop_timer(&mut self, timer_id: u64) {
        if let Some(index) = self.timers.iter().position(|timer| timer.timer_id == timer_id) {
            let timer = self.timers.swap_remove(index);
            unsafe { let () = msg_send![timer.nstimer, invalidate]; }
        }
        self.pending_events.retain(|event| !matches!(event, MacosEvent::Timer(timer) if timer.timer_id == timer_id));
    }

    pub fn send_timer_received(nstimer: ObjcId) {
        let event = with_macos_app(|app| {
            if app.paced_frame.is_some_and(|(_, timer)| timer == nstimer) {
                app.paced_frame = None;
                post_wake(wake::DISPLAY);
                return None;
            }
            if nstimer == app.fallback_frame_timer {
                post_wake(wake::DISPLAY);
                return None;
            }
            if nstimer == app.executor_timer {
                post_wake(wake::RENDER);
                return None;
            }
            let index = app.timers.iter().position(|timer| timer.nstimer == nstimer)?;
            let timer_id = app.timers[index].timer_id;
            if !app.timers[index].repeats { app.timers.swap_remove(index); }
            Some(TimerEvent { time: Some(app.time_now()), timer_id })
        });
        if let Some(event) = event { Self::async_callback(MacosEvent::Timer(event)); }
    }

    pub fn send_command_event(command: LiveId) {
        Self::do_callback(MacosEvent::MacosMenuCommand(command));
    }
    /*
    #[cfg(target_os = "macos")]
    pub fn start_dragging(&mut self, items: Vec<DragItem>) {
       unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let ns_event: ObjcId = msg_send![ns_app, currentEvent];
            
            let window: ObjcId = msg_send![ns_event, window];
            let window_delegate: ObjcId = msg_send![window, delegate];
            if window == nil {
                crate::error!("start_dragging: Cocoa window nil on event");
                return
            }
            let cocoa_window: *mut c_void = *(*window_delegate).get_ivar("macos_window_ptr");
            let cocoa_window = &mut *(cocoa_window as *mut MacosWindow);
            cocoa_window.start_dragging(ns_event, items);
        };
    }*/

    pub fn copy_to_clipboard(&mut self, content: &str) {
        unsafe {
            let pasteboard: ObjcId = self.pasteboard;
            let nsstring = str_to_nsstring(content);
            let array: ObjcId = msg_send![class!(NSArray), arrayWithObject: NSStringPboardType];
            let () = msg_send![pasteboard, declareTypes: array owner: nil];
            let () = msg_send![pasteboard, setString: nsstring forType: NSStringPboardType];
        }
    }

    pub fn open_save_file_dialog(&mut self, _settings: FileDialog)
    {
        println!("open save file dialog!");
    }

    pub fn open_select_file_dialog(&mut self, _settings: FileDialog )
    {
        println!("open select file dialog!");
    }

    pub fn open_save_folder_dialog(&mut self,  _settings: FileDialog)
    {
        println!("open save folder dialog!");
    }

    pub fn open_select_folder_dialog(&mut self, _settings: FileDialog)
    {
        println!("open select folder dialog!");
    }

}
