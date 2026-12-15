#![allow(dead_code)]
use {
    std::cell::Cell,
    std::collections::HashMap,
    crate::{
        cx::Cx,
        cursor::MouseCursor,
        makepad_micro_serde::*,
        makepad_math::{dvec2,DVec2},
        window::WindowId,
        area::Area,
        event::{
            KeyModifiers,
            Event,
            TextInputEvent,
            TimerEvent,
            KeyEvent,
            ScrollEvent,
            MouseButton,
            MouseDownEvent,
            MouseUpEvent,
            MouseMoveEvent,
        }
    }
};

// HACK(eddyb) more or less `<[T; N]>::each_ref`, which is still unstable.
fn ref_array_to_array_of_refs<T, const N: usize>(ref_array: &[T; N]) -> [&T; N] {
    let mut out_refs = std::mem::MaybeUninit::<[&T; N]>::uninit();
    for (i, ref_elem) in ref_array.iter().enumerate() {
        unsafe { *out_refs.as_mut_ptr().cast::<&T>().add(i) = ref_elem; }
    }
    unsafe { out_refs.assume_init() }
}

pub const SWAPCHAIN_IMAGE_COUNT: usize = match () {
    // HACK(eddyb) done like this so that we can override each target easily.
    _ if cfg!(target_os = "linux")   => 3,
    _ if cfg!(target_os = "macos")   => 1,
    _ if cfg!(target_os = "windows") => 2,
    _ => 2,
};

/// "Swapchains" group together some number (i.e. `SWAPCHAIN_IMAGE_COUNT` here)
/// of "presentable images", to form a queue of render targets which can be
/// "presented" (to a surface, like a display, window, etc.) independently of
/// rendering being done onto *other* "presentable images" in the "swapchain".
///
/// Certain configurations of swapchains often have older/more specific names,
/// e.g. "double buffering" for `SWAPCHAIN_IMAGE_COUNT == 2` (or "triple" etc.).
#[derive(Copy, Clone, Debug, PartialEq, SerBin, DeBin, SerJson, DeJson)]
pub struct Swapchain<I>
    // HACK(eddyb) hint `{Ser,De}{Bin,Json}` derivers to add their own bounds.
    where I: Sized
{
    pub window_id: usize,
    pub alloc_width: u32,
    pub alloc_height: u32,
    pub presentable_images: [PresentableImage<I>; SWAPCHAIN_IMAGE_COUNT],
}

impl Swapchain<()> {
    pub fn new(window_id: usize, alloc_width: u32, alloc_height: u32) -> Self {
        let presentable_images = [(); SWAPCHAIN_IMAGE_COUNT].map(|()| PresentableImage {
            id: PresentableImageId::alloc(),
            image: (),
        });
        Self { window_id, alloc_width, alloc_height, presentable_images }
    }
}

impl<I> Swapchain<I> {
    pub fn get_image(&self, id: PresentableImageId) -> Option<&PresentableImage<I>> {
        self.presentable_images.iter().find(|pi| pi.id == id)
    }
    pub fn images_as_ref(&self) -> Swapchain<&I> {
        let Swapchain { window_id, alloc_width, alloc_height, ref presentable_images } = *self;
        let presentable_images = ref_array_to_array_of_refs(presentable_images)
            .map(|&PresentableImage { id, ref image }| PresentableImage { id, image });
        Swapchain { window_id, alloc_width, alloc_height, presentable_images }
    }
    pub fn images_map<I2>(self, mut f: impl FnMut(PresentableImage<I>) -> I2) -> Swapchain<I2> {
        let Swapchain { window_id, alloc_width, alloc_height, presentable_images } = self;
        let presentable_images = presentable_images
            .map(|pi| PresentableImage { id: pi.id, image: f(pi) });
        Swapchain { window_id, alloc_width, alloc_height, presentable_images }
    }
}

/// One of the "presentable images" of a [`SharedSwapchain`].
#[derive(Copy, Clone, Debug, PartialEq, SerBin, DeBin, SerJson, DeJson)]
pub struct PresentableImage<I>
    // HACK(eddyb) hint `{Ser,De}{Bin,Json}` derivers to add their own bounds.
    where I: Sized
{
    pub id: PresentableImageId,
    pub image: I,
}

/// Cross-process-unique (on best-effort) ID of a [`SharedPresentableImage`],
/// such that multiple processes on the same system should be able to share
/// swapchains with each-other and (effectively) never observe collisions.
#[derive(Copy, Clone, Debug, PartialEq, SerBin, DeBin, SerJson, DeJson)]
pub struct PresentableImageId {
    /// PID of the originating process (which allocated this ID).
    origin_pid: u32,

    /// The atomically-acquired value of a (private) counter, during allocation,
    /// in the originating process, which will guarantee that the same process
    /// continuously generating new swapchains will not overlap with itself,
    /// unless it generates billions of swapchains, mixing old and new ones.
    per_origin_counter: u32,
}

impl PresentableImageId {
    pub fn alloc() -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};

        static COUNTER: AtomicU32 = AtomicU32::new(0);

        Self {
            origin_pid: std::process::id(),
            per_origin_counter: COUNTER.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn as_u64(self) -> u64 {
        let Self { origin_pid, per_origin_counter } = self;
        (u64::from(origin_pid) << 32) | u64::from(per_origin_counter)
    }

    // NOT public intentionally! (while not too dangerous, this could be misused)
    fn from_u64(pid_and_counter: u64) -> Self {
        Self {
            origin_pid: (pid_and_counter >> 32) as u32,
            per_origin_counter: pid_and_counter as u32,
        }
    }
}

pub type SharedSwapchain = Swapchain<SharedPresentableImageOsHandle>;

// FIXME(eddyb) move these type aliases into `os::{linux,apple,windows}`.

/// [DMA-BUF](crate::os::linux::dma_buf)-backed image from `eglExportDMABUFImageMESA`.
#[cfg(all(target_os = "linux", not(target_env="ohos")))]
pub type SharedPresentableImageOsHandle =
    crate::os::linux::dma_buf::Image<aux_chan::AuxChannedImageFd>;

// HACK(eddyb) the macOS helper XPC service (in `os/apple/metal_xpc.{m,rs}`)
// doesn't need/want any form of "handle passing", as the `id` field contains
// all the disambiguating information it may need (however, long-term it'd
// probably be better to use something like `IOSurface` + mach ports).
#[cfg(target_os = "macos")]
#[derive(Copy, Clone, Debug, PartialEq, SerBin, DeBin, SerJson, DeJson)]
pub struct SharedPresentableImageOsHandle {
    // HACK(eddyb) non-`()` field working around deriving limitations.
    pub _dummy_for_macos: Option<u32>,
}

/// DirectX 11 `HANDLE` from `IDXGIResource::GetSharedHandle`.
#[cfg(target_os = "windows")]
// FIXME(eddyb) actually use a newtype of `HANDLE` with manual trait impls.
pub type SharedPresentableImageOsHandle = u64;

// FIXME(eddyb) use `enum Foo {}` here ideally, when the derives are fixed.
#[cfg(not(any(all(target_os = "linux", not(target_env="ohos")), target_os = "macos", target_os = "windows")))]
#[derive(Copy, Clone, Debug, PartialEq, SerBin, DeBin, SerJson, DeJson)]
pub struct SharedPresentableImageOsHandle {
    // HACK(eddyb) non-`()` field working around deriving limitations.
    pub _dummy_for_unsupported: Option<u32>,
}

/// Auxiliary communication channel, besides stdin (only on Linux).
#[cfg(all(target_os = "linux", not(target_env="ohos")))]
pub mod aux_chan {
    use super::*;
    use crate::os::linux::ipc::{self as linux_ipc, FixedSizeEncoding};
    use std::{io, os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd}};

    // HACK(eddyb) `io::Error::other` stabilization is too recent.
    fn io_error_other(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
        io::Error::new(io::ErrorKind::Other, error)
    }

    // Host->Client and Client->Host message types.
    pub type H2C = (PresentableImageId, OwnedFd);
    pub type C2H = linux_ipc::Never;

    impl FixedSizeEncoding<{u64::BYTE_LEN}, 0> for PresentableImageId {
        fn encode(&self) -> ([u8; Self::BYTE_LEN], [std::os::fd::BorrowedFd<'_>; 0]) {
            let (bytes, []) = self.as_u64().encode();
            (bytes, [])
        }
        fn decode(bytes: [u8; Self::BYTE_LEN], fds: [OwnedFd; 0]) -> Self {
            Self::from_u64(u64::decode(bytes, fds))
        }
    }

    pub type HostEndpoint = linux_ipc::Channel<H2C, C2H>;
    pub type ClientEndpoint = linux_ipc::Channel<C2H, H2C>;
    pub fn make_host_and_client_endpoint_pair() -> io::Result<(HostEndpoint, ClientEndpoint)> {
        linux_ipc::channel()
    }

    pub type InheritableClientEndpoint = linux_ipc::InheritableChannel<C2H, H2C>;
    impl InheritableClientEndpoint {
        pub fn extra_args_for_client_spawning(&self) -> [String; 1] {
            [format!("--stdin-loop-aux-chan-fd={}", self.as_fd().as_raw_fd())]
        }
        pub fn from_process_args_in_client() -> io::Result<Self> {
            for arg in std::env::args() {
                if let Some(fd) = arg.strip_prefix("--stdin-loop-aux-chan-fd=") {
                    let raw_fd = fd.parse().map_err(io_error_other)?;
                    let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                    return Ok(Self::from(owned_fd));
                }
            }
            Err(io_error_other("missing --stdin-loop-aux-chan-fd argument"))
        }
    }

    // HACK(eddyb) this type being serialized/deserialized doesn't really ensure
    // anything in and of itself, it's only used here to guide correct usage
    // through types - ideally host<->client (de)serialization itself would
    // handle all the file descriptors passing necessary, but for now this helps.
    #[derive(Copy, Clone, Debug, PartialEq, SerBin, DeBin, SerJson, DeJson)]
    pub struct AuxChannedImageFd {
        // HACK(eddyb) non-`()` field working around deriving limitations.
        _private: Option<u32>,
    }
    type PrDmaBufImg<FD> = PresentableImage<crate::os::linux::dma_buf::Image<FD>>;
    impl PrDmaBufImg<OwnedFd> {
        pub fn send_fds_to_aux_chan(self, host_endpoint: &HostEndpoint)
            -> io::Result<PrDmaBufImg<AuxChannedImageFd>>
        {
            let Self { id, image } = self;
            let mut plane_idx = 0;
            let mut success = Ok(());
            let image = image.planes_fd_map(|fd| {
                assert_eq!(plane_idx, 0, "only images with one DMA-BUF plane are supported");
                plane_idx += 1;
                if success.is_ok() {
                    success = host_endpoint.send((self.id, fd));
                }
                AuxChannedImageFd { _private: None }
            });
            success?;
            Ok(PresentableImage { id, image })
        }
    }
    impl PrDmaBufImg<AuxChannedImageFd> {
        pub fn recv_fds_from_aux_chan(self, client_endpoint: &ClientEndpoint)
            -> io::Result<PrDmaBufImg<OwnedFd>>
        {
            let Self { id, image } = self;
            let mut plane_idx = 0;
            let mut success = Ok(());
            let image = image.planes_fd_map(|_| {
                assert_eq!(plane_idx, 0, "only images with one DMA-BUF plane are supported");
                plane_idx += 1;

                client_endpoint.recv().and_then(|(recv_id, recv_fd)|
                if recv_id != id {
                    Err(io_error_other(format!(
                        "recv_fds_from_aux_chan: ID mismatch \
                         (expected {id:?}, got {recv_id:?}",
                    )))
                } else {
                    Ok(recv_fd)
                }).map_err(|err| if success.is_ok() { success = Err(err); })
            });
            success?;
            Ok(PresentableImage {
                id,
                image: image.planes_fd_map(Result::unwrap)
            })
        }
    }
}
#[cfg(not(all(target_os = "linux", not(target_env="ohos"))))]
pub mod aux_chan {
    use std::io;

    #[derive(Clone)]
    pub struct HostEndpoint { _private: () }
    pub struct ClientEndpoint { _private: () }
    pub fn make_host_and_client_endpoint_pair() -> io::Result<(HostEndpoint, ClientEndpoint)> {
        Ok((HostEndpoint { _private: () }, ClientEndpoint { _private: () }))
    }

    pub struct InheritableClientEndpoint(ClientEndpoint);
    impl ClientEndpoint {
        pub fn into_child_process_inheritable(
            self,
        ) -> io::Result<InheritableClientEndpoint> {
            Ok(InheritableClientEndpoint(self))
        }
    }
    impl InheritableClientEndpoint {
        pub fn into_uninheritable(self) -> io::Result<ClientEndpoint> {
            Ok(self.0)
        }
        pub fn extra_args_for_client_spawning(&self) -> [String; 0] {
            []
        }
    }
}


#[derive(Clone, Copy, Debug, Default, SerBin, DeBin, SerJson, DeJson, PartialEq)]
pub struct StdinKeyModifiers{
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub logo: bool
}

impl StdinKeyModifiers{
    pub fn into_key_modifiers(&self)->KeyModifiers{
        KeyModifiers{
            shift: self.shift,
            control: self.control,
            alt: self.alt,
            logo: self.logo,
        }
    }
    pub fn from_key_modifiers(km:&KeyModifiers)->Self{
        Self{
            shift: km.shift,
            control: km.control,
            alt: km.alt,
            logo: km.logo,
        }
    }
}


#[derive(Clone, Copy, Debug, Default, SerBin, DeBin, SerJson, DeJson, PartialEq)]
pub struct StdinMouseDown {
   pub button_raw_bits: u32,
   pub x: f64,
   pub y: f64,
   pub time: f64,
   pub modifiers: StdinKeyModifiers
}

impl StdinMouseDown {
    pub fn into_event(self, window_id: WindowId, pos: DVec2) -> MouseDownEvent {
        MouseDownEvent {
            abs: dvec2(self.x - pos.x, self.y - pos.y),
            button: MouseButton::from_bits_retain(self.button_raw_bits),
            window_id,
            modifiers: self.modifiers.into_key_modifiers(),
            time: self.time,
            handled: Cell::new(Area::Empty),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, SerBin, DeBin, SerJson, DeJson, PartialEq)]
pub struct StdinMouseMove{
   pub time: f64,
   pub x: f64,
   pub y: f64,
   pub modifiers: StdinKeyModifiers
}

impl StdinMouseMove {
    pub fn into_event(self, window_id: WindowId, pos: DVec2) -> MouseMoveEvent {
        MouseMoveEvent{
            abs: dvec2(self.x - pos.x, self.y - pos.y),
            window_id,
            modifiers: self.modifiers.into_key_modifiers(),
            time: self.time,
            handled: Cell::new(Area::Empty),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, SerBin, DeBin, SerJson, DeJson, PartialEq)]
pub struct StdinMouseUp {
   pub time: f64,
   pub button_raw_bits: u32,
   pub x: f64,
   pub y: f64,
   pub modifiers: StdinKeyModifiers
}

#[derive(Clone, Copy, Debug, Default, SerBin, DeBin, SerJson, DeJson, PartialEq)]
pub struct StdinTextInput{
    pub time: f64,
    pub window_id: usize,
    pub raw_button: usize,
    pub x: f64,
    pub y: f64
}

impl StdinMouseUp {
   pub fn into_event(self, window_id: WindowId, pos: DVec2) -> MouseUpEvent {
        MouseUpEvent {
            abs: dvec2(self.x - pos.x, self.y - pos.y),
            button: MouseButton::from_bits_retain(self.button_raw_bits),
            window_id,
            modifiers: self.modifiers.into_key_modifiers(),
            time: self.time,
        }
    }
}


#[derive(Clone, Copy, Debug, Default, SerBin, DeBin, SerJson, DeJson, PartialEq)]
pub struct StdinScroll{
   pub time: f64,
   pub sx: f64,
   pub sy: f64,
   pub x: f64,
   pub y: f64,
   pub is_mouse: bool,
   pub modifiers: StdinKeyModifiers
}

impl StdinScroll {
    pub fn into_event(self, window_id: WindowId, pos: DVec2) -> ScrollEvent {
        ScrollEvent{
            abs: dvec2(self.x - pos.x, self.y - pos.y),
            scroll: dvec2(self.sx, self.sy),
            window_id,
            modifiers: self.modifiers.into_key_modifiers(),
            handled_x: Cell::new(false),
            handled_y: Cell::new(false),
            is_mouse: self.is_mouse,
            time: self.time,
        }
    }
}

#[derive(Clone, Debug, SerBin, DeBin, SerJson, DeJson)]
pub enum HostToStdin{
    Swapchain(SharedSwapchain),
    WindowGeomChange {
        dpi_factor: f64,
        window_id: usize,
        // HACK(eddyb) `DVec` (like `WindowGeom`'s `inner_size` field) can't
        // be used here due to it not implementing (de)serialization traits.
        left: f64,
        top: f64,
        width: f64,
        height: f64,
    },
    Tick,
    /*
    Tick{
        buffer_id: u64,
        frame: u64,
        time: f64,
    },
    */
    
    MouseDown(StdinMouseDown),
    MouseUp(StdinMouseUp),
    MouseMove(StdinMouseMove),
    KeyDown(KeyEvent),
    KeyUp(KeyEvent),
    TextInput(TextInputEvent),
    Scroll(StdinScroll),
    /*ReloadFile{
        file:String,
        contents:String
    },*/
}

/// After a successful client-side draw, all the host needs to know, so it can
/// present the result, is the swapchain image used, and the sub-area within
/// that image that was being used to draw the entire client window (with the
/// whole allocated area rarely used, except just before needing a new swapchain).
#[derive(Copy, Clone, Debug, SerBin, DeBin, SerJson, DeJson)]
pub struct PresentableDraw {
    pub window_id: usize,
    pub target_id: PresentableImageId,
    pub width: u32,
    pub height: u32,
}

#[repr(usize)]
pub enum WindowKindId{
    Main = 0,
    Design = 1,
    Outline = 2
}

impl WindowKindId{
    pub fn from_usize(d:usize)->Self{
        match d{
            0=>Self::Main,
            1=>Self::Design,
            2=>Self::Outline,
            _=>panic!()
        }
    }
}

#[derive(Clone, Debug, SerBin, DeBin, SerJson, DeJson)]
pub enum StdinToHost {
    CreateWindow{window_id: usize, kind_id:usize},
    ReadyToStart,
    SetCursor(MouseCursor),
    // the client is done drawing, and the texture is completely updated
    DrawCompleteAndFlip(PresentableDraw)
}

impl StdinToHost{
    pub fn to_json(&self)->String{
        let mut json = self.serialize_json();
        json.push('\n');
        json
    }
}

impl HostToStdin{
    pub fn to_json(&self)->String{
        let mut json = self.serialize_json();
        json.push('\n');
        json
    }
}

impl Cx {
    
}


use std::time::Instant;
use std::time::Duration;

pub struct PollTimer {
    pub start_time: Instant,
    pub interval: Duration,
    pub repeats: bool,
    pub step: u64,
}

impl PollTimer {
    fn remaining(&self, now: Instant) -> Duration {
        let due = self.interval.as_nanos() * (self.step as u128 + 1);
        Duration::from_nanos(due.min(u64::MAX as u128) as u64)
            .saturating_sub(now.duration_since(self.start_time))
    }

    pub fn new(interval_s: f64, repeats: bool) -> Self {
        Self {
            start_time: Instant::now(),
            interval: Duration::from_secs_f64(interval_s),
            repeats,
            step: 0,
        }
    }
}

pub struct PollTimers{
    pub timers: HashMap<u64, PollTimer>,
    pub time_start: Instant,
    pub last_time: Instant,
}
impl Default for PollTimers{
    fn default()->Self{
        Self{
            time_start: Instant::now(),
            last_time: Instant::now(),
            timers: Default::default()
        }
    }
}
impl PollTimers{
   
    pub fn time_now(&self) -> f64 {
        let time_now = Instant::now(); //unsafe {mach_absolute_time()};
        (time_now.duration_since(self.time_start)).as_secs_f64()
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn next_delay(&self, now: Instant, zero_repeat_delay: Duration) -> Option<Duration> {
        // Floor only continuous polling, not a one-shot or another timer
        // sharing the same queue with a zero-interval repeater.
        self.timers.values().map(|timer| {
            if timer.repeats && timer.interval.is_zero() {
                zero_repeat_delay
            } else {
                timer.remaining(now)
            }
        }).min()
    }

    // Android pops platform operations from the back. Apply timer commands in
    // issue order, or an interval started and stopped in one batch runs forever.
    #[cfg(any(target_os = "android", test))]
    pub(crate) fn apply_android_ops(&mut self, ops: &mut Vec<crate::cx_api::CxOsOp>) {
        use crate::cx_api::CxOsOp;
        ops.retain(|op| {
            match *op {
                CxOsOp::StartTimer { timer_id, interval, repeats } => {
                    self.timers.insert(timer_id, PollTimer::new(interval, repeats));
                }
                CxOsOp::StopTimer(id) => {
                    self.timers.remove(&id);
                }
                _ => return true,
            }
            false
        });
    }

    pub fn get_dispatch(&mut self) -> Vec<Event> {
        self.dispatch_at(Instant::now())
    }

    fn dispatch_at(&mut self, now: Instant) -> Vec<Event> {
        let mut events = Vec::new();
        let time = now.duration_since(self.time_start).as_secs_f64();
        self.timers.retain(|id, timer| {
            if !timer.remaining(now).is_zero() {
                return true;
            }
            events.push(Event::Timer(TimerEvent { timer_id: *id, time: Some(time) }));
            if !timer.repeats {
                return false;
            }
            // A suspended client should observe one current tick, not replay
            // each missed interval on successive frames after resuming.
            if !timer.interval.is_zero() {
                timer.step = (now.duration_since(timer.start_time).as_nanos()
                    / timer.interval.as_nanos()) as u64;
            }
            true
        });
        self.last_time = now;
        events
    }
}

#[cfg(test)]
mod poll_timer_tests {
    use super::*;

    #[test]
    fn android_cancelled_intervals_leave_no_wake_after_resume() {
        use crate::cx_api::CxOsOp;
        let mut timers = PollTimers::default();
        let mut ops = vec![
            CxOsOp::StartTimer { timer_id: 1, interval: 0.016, repeats: true },
            CxOsOp::HideTextIME,
            CxOsOp::StopTimer(1),
            CxOsOp::StartTimer { timer_id: 2, interval: 0.0, repeats: false },
        ];
        timers.apply_android_ops(&mut ops);
        assert_eq!(ops, [CxOsOp::HideTextIME]);
        let now = Instant::now() + Duration::from_secs(60);
        assert!(matches!(timers.dispatch_at(now).as_slice(), [Event::Timer(event)] if event.timer_id == 2));
        assert_eq!(timers.next_delay(now, Duration::ZERO), None);
    }

    #[test]
    fn android_zero_repeater_cannot_mask_a_shorter_timer_or_spin_after_it() {
        let mut timers = PollTimers::default();
        let start = timers.time_start;
        let poll = Duration::from_millis(16);
        let urgent = Duration::from_millis(3);
        for (id, repeats, interval) in [(1, true, Duration::ZERO), (2, false, urgent)] {
            timers.timers.insert(id, PollTimer { start_time: start, interval, repeats, step: 0 });
        }
        assert_eq!(timers.next_delay(start, poll), Some(urgent));
        let due = start + urgent;
        assert_eq!(timers.next_delay(due, poll - urgent), Some(Duration::ZERO));
        let events = timers.dispatch_at(due);
        assert!(events.iter().any(|event| matches!(event, Event::Timer(t) if t.timer_id == 2)));
        assert_eq!(timers.next_delay(due, poll), Some(poll));
        timers.timers.insert(3, PollTimer {
            start_time: due, interval: Duration::ZERO, repeats: false, step: 0,
        });
        assert_eq!(timers.next_delay(due, poll), Some(Duration::ZERO));
    }

    #[test]
    fn resume_coalesces_intervals_but_preserves_one_shots_and_phase() {
        let mut timers = PollTimers::default();
        let start = timers.time_start;
        for (id, repeats, ms) in [(1, true, 100), (2, false, 30000), (3, false, 3600100)] {
            timers.timers.insert(id, PollTimer {
                start_time: start, interval: Duration::from_millis(ms), repeats, step: 0,
            });
        }
        let now = start + Duration::from_millis(3600050);
        let mut ids: Vec<_> = timers.dispatch_at(now).into_iter().map(|event| match event {
            Event::Timer(e) => e.timer_id,
            _ => unreachable!(),
        }).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        assert_eq!(timers.next_delay(now, Duration::ZERO), Some(Duration::from_millis(50)));
        assert!(timers.dispatch_at(now + Duration::from_millis(49)).is_empty());
        let due = now + Duration::from_millis(50);
        assert_eq!(timers.dispatch_at(due).len(), 2);
        assert_eq!(timers.next_delay(due, Duration::ZERO), Some(Duration::from_millis(100)));
    }
}
