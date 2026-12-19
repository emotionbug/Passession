use {
    std::sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{
            channel,
            Sender,
            Receiver,
            RecvError,
            TryRecvError,
            SendError,
        },
        Arc, Condvar, Mutex,
    },
    crate::{
        cx::Cx,
        cx_api::*,
    }
};

#[derive(Clone, Debug, Default)]
pub struct SignalToUI(Arc<AtomicBool>);

pub(crate) static UI_SIGNAL: AtomicU32 = AtomicU32::new(0);
pub(crate) static ACTION_SIGNAL: AtomicU32 = AtomicU32::new(0);

/// Independent mailboxes share one OS wake. Take the reasons in the same
/// atomic operation that clears the wake so producers racing dispatch always
/// belong to either this turn or the next one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UiSignal(u32);

impl std::ops::BitOr for UiSignal {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

thread_local! {
    static CURRENT_SIGNAL: std::cell::Cell<UiSignal> = const { std::cell::Cell::new(UiSignal::BROADCAST) };
}

impl UiSignal {
    pub const BROADCAST: Self = Self(1);
    pub const GLYPHS: Self = Self(2);
    pub const RETIRED_LAYOUTS: Self = Self(4);
    pub const FONTS: Self = Self(8);

    /// Application channel numbers are independent of the framework channels.
    pub const fn application(channel: u8) -> Self {
        assert!(channel < 28);
        Self(16 << channel)
    }

    pub fn raise(self) {
        SignalToUI::raise(&UI_SIGNAL, self.0);
    }

    /// Snapshot for the current Event::Signal, unchanged by new worker arrivals.
    pub fn current() -> Self {
        CURRENT_SIGNAL.get()
    }

    pub fn includes(self, interest: Self) -> bool {
        self.0 & (Self::BROADCAST.0 | interest.0) != 0
    }

    fn claim(pending: &AtomicU32) -> Option<Self> {
        let reasons = pending.swap(0, Ordering::SeqCst);
        (reasons != 0).then_some(Self(reasons))
    }
}

impl SignalToUI {
    pub fn set_ui_signal() {
        UiSignal::BROADCAST.raise();
    }

    pub fn set_action_signal() {
        Self::raise(&ACTION_SIGNAL, 1);
    }

    fn raise(signal: &AtomicU32, reasons: u32) {
        if signal.fetch_or(reasons, Ordering::SeqCst) != 0 { return; }
        #[cfg(target_os = "android")]
        {
            use crate::os::linux::android::android_jni::{send_from_java_message, FromJavaMessage};
            send_from_java_message(FromJavaMessage::Wake);
        }
        #[cfg(target_os = "wasi")]
        {
            // The page queues a task; never re-enter the GUI during a Rust call.
            unsafe { crate::os::web::web::_post_signal() };
        }
        #[cfg(all(target_os = "linux", not(any(linux_direct, target_env = "ohos"))))]
        crate::os::linux::x11::ui_wake::wake_ui();
        #[cfg(target_os = "windows")]
        crate::os::windows::win32_app::post_ui_wake();
        #[cfg(target_os = "macos")]
        crate::os::apple::macos::macos_app::post_ui_wake();
        #[cfg(target_os = "ios")]
        crate::os::apple::ios::ios_wake::post();
    }
    
    pub (crate) fn check_and_clear_ui_signal() -> bool {
        let Some(signal) = UiSignal::claim(&UI_SIGNAL) else { return false };
        CURRENT_SIGNAL.set(signal);
        true
    }
    
    pub (crate) fn check_and_clear_action_signal() -> bool {
        ACTION_SIGNAL.swap(0, Ordering::SeqCst) != 0
    }
    
    pub fn new() -> Self {
        Self (Arc::new(AtomicBool::new(false)))
    }
    
    pub fn check_and_clear(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }
    
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
        Self::set_ui_signal();
    }
}


#[derive(Clone, Debug, Default)]
pub struct SignalFromUI(Arc<AtomicBool>);

impl SignalFromUI {
    pub fn new() -> Self {
        Self (Arc::new(AtomicBool::new(false)))
    }
        
    pub fn check_and_clear(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }
        
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub struct ToUIReceiver<T> {
    sender: Sender<T>,
    signal: UiSignal,
    pub receiver: Receiver<T>,
}

pub struct ToUISender<T> {
    sender: Sender<T>,
    signal: UiSignal,
}

impl<T> Clone for ToUISender<T> {
    fn clone(&self) -> Self {
        Self { sender: self.sender.clone(), signal: self.signal }
    }
}

unsafe impl<T: Send> Send for ToUISender<T> {}

impl<T> Default for ToUIReceiver<T> {
    fn default() -> Self {
        Self::with_signal(UiSignal::BROADCAST)
    }
}

impl<T> ToUIReceiver<T> {
    pub fn with_signal(signal: UiSignal) -> Self {
        let (sender, receiver) = channel();
        Self { sender, receiver, signal }
    }

    pub fn sender(&self) -> ToUISender<T> {
        ToUISender {
            sender: self.sender.clone(),
            signal: self.signal,
        }
    }
    
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn try_recv_flush(&self) -> Result<T, TryRecvError> {
        let mut store_last = None;
        loop {
            match self.receiver.try_recv() {
                Ok(last) => {
                    store_last = Some(last);
                },
                Err(TryRecvError::Empty) => {
                    if let Some(last) = store_last {
                        return Ok(last)
                    }
                    else {
                        return Err(TryRecvError::Empty)
                    }
                },
                Err(TryRecvError::Disconnected) => {
                    return Err(TryRecvError::Disconnected)
                }
            }
        }
    }
}

impl<T> ToUISender<T> {
    pub fn send(&self, t: T) -> Result<(), SendError<T >> {
        self.sender.send(t)?;
        self.signal.raise();
        Ok(())
    }
}

#[test]
fn coalesced_ui_signals_do_not_steal_later_arrivals_or_lose_broadcasts() {
    let channel = UiSignal::application(0);
    let pending = AtomicU32::new(channel.0);
    pending.fetch_or(UiSignal::GLYPHS.0, Ordering::SeqCst);
    let first = UiSignal::claim(&pending).unwrap();
    pending.fetch_or(UiSignal::FONTS.0, Ordering::SeqCst);
    assert!(first.includes(channel) && first.includes(UiSignal::GLYPHS));
    assert!(!first.includes(UiSignal::FONTS));
    let next = UiSignal::claim(&pending).unwrap();
    assert!(next.includes(UiSignal::FONTS) && !next.includes(channel));
    pending.fetch_or(UiSignal::BROADCAST.0 | channel.0, Ordering::SeqCst);
    assert!(UiSignal::claim(&pending).unwrap().includes(UiSignal::RETIRED_LAYOUTS));
    assert_eq!(UiSignal::claim(&pending), None);
}

pub struct FromUIReceiver<T> {
    receiver: Receiver<T>,
}

pub struct FromUISender<T> {
    receiver: Option<Receiver<T >>,
    sender: Sender<T>,
}

unsafe impl<T: Send> Send for FromUIReceiver<T> {}

impl<T> Default for FromUISender<T> {
    fn default() -> Self {
        let (sender, receiver) = channel();
        Self {
            sender,
            receiver: Some(receiver),
        }
    }
}

impl<T> FromUISender<T> {
    pub fn new_channel(&mut self) {
        let (sender, receiver) = channel();
        self.sender = sender;
        self.receiver = Some(receiver)
    }
    
    pub fn send(&self, t: T) -> Result<(), SendError<T >> {
        self.sender.send(t)
    }
    
    pub fn sender(&self) -> FromUISender<T> {
        FromUISender {
            sender: self.sender.clone(),
            receiver: None
        }
    }
    
    pub fn receiver(&mut self) -> FromUIReceiver<T> {
        FromUIReceiver {
            receiver: self.receiver.take().unwrap()
        }
    }
}

impl<T> FromUIReceiver<T> {
    pub fn recv(&self) -> Result<T, RecvError> {
        self.receiver.recv()
    }
    
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.receiver.try_recv()
    }
    
}

impl<T> std::ops::Deref for FromUIReceiver<T> {
    type Target = Receiver<T>;
    fn deref(&self) -> &Receiver<T>{
        &self.receiver
    }
}

type Job<T> = (T, Box<dyn FnOnce(T) + Send>);
struct Jobs<T> {
    waiting: std::collections::VecDeque<Job<T>>,
    closed: bool,
}

struct WorkQueue<T> {
    jobs: Mutex<Jobs<T>>,
    ready: Condvar,
}

impl<T> WorkQueue<T> {
    fn new() -> Self {
        Self {
            jobs: Mutex::new(Jobs { waiting: Default::default(), closed: false }),
            ready: Condvar::new(),
        }
    }

    fn next(&self) -> Option<Job<T>> {
        let jobs = self.jobs.lock().unwrap();
        let mut jobs = self.ready.wait_while(jobs, |jobs| {
            jobs.waiting.is_empty() && !jobs.closed
        }).unwrap();
        jobs.waiting.pop_front()
    }

    fn close(&self) {
        self.jobs.lock().unwrap().closed = true;
        self.ready.notify_all();
    }
}

struct Workers<T>(Arc<WorkQueue<T>>);

impl<T: PartialEq + Send + 'static> Workers<T> {
    fn new(cx: &mut Cx, count: usize) -> Self {
        let queue = Arc::new(WorkQueue::<T>::new());
        for _ in 0..count {
            let queue = queue.clone();
            cx.spawn_thread(move || {
                while let Some((tag, task)) = queue.next() {
                    task(tag);
                }
            });
        }
        Self(queue)
    }

    fn submit(&self, tag: T, task: impl FnOnce(T) + Send + 'static, urgent: bool, replace: bool) {
        let job: Job<T> = (tag, Box::new(task));
        let mut jobs = self.0.jobs.lock().unwrap();
        let replaced = if replace {
            jobs.waiting.iter().position(|v| v.0 == job.0)
                .and_then(|index| jobs.waiting.remove(index))
        } else {
            None
        };
        if urgent {
            jobs.waiting.push_front(job);
        } else {
            jobs.waiting.push_back(job);
        }
        drop(jobs);
        self.0.ready.notify_one();
        // A superseded closure may own a large image or another queue handle.
        drop(replaced);
    }
}

impl<T> Drop for Workers<T> {
    fn drop(&mut self) { self.0.close(); }
}

pub struct RevThreadPool(Workers<()>);

impl RevThreadPool {
    pub fn new(cx: &mut Cx, num_threads: usize) -> Self {
        Self(Workers::new(cx, num_threads))
    }

    pub fn execute(&self, task: impl FnOnce() + Send + 'static) {
        self.0.submit((), move |()| task(), false, false);
    }

    pub fn execute_rev(&self, task: impl FnOnce() + Send + 'static) {
        self.0.submit((), move |()| task(), true, false);
    }
}

pub struct TagThreadPool<T>(Workers<T>);

impl<T: Send + PartialEq + 'static> TagThreadPool<T> {
    pub fn new(cx: &mut Cx, num_threads: usize) -> Self {
        Self(Workers::new(cx, num_threads))
    }

    pub fn execute(&self, tag: T, task: impl FnOnce(T) + Send + 'static) {
        self.0.submit(tag, task, false, true);
    }

    pub fn execute_rev(&self, tag: T, task: impl FnOnce(T) + Send + 'static) {
        self.0.submit(tag, task, true, true);
    }
}

#[test]
fn queued_work_preserves_priority_replaces_stale_images_and_drains_on_close() {
    let queue = Arc::new(WorkQueue::new());
    let pool = TagThreadPool(Workers(queue.clone()));
    pool.execute("stale", |_| panic!("obsolete image ran"));
    pool.execute("first", |_| {});
    pool.execute("stale", |_| {});
    pool.execute_rev("urgent", |_| {});
    drop(pool);
    for expected in ["urgent", "first", "stale"] {
        let (tag, task) = queue.next().unwrap();
        assert_eq!(tag, expected);
        task(tag);
    }
    assert!(queue.next().is_none());

    let queue = Arc::new(WorkQueue::new());
    let pool = RevThreadPool(Workers(queue.clone()));
    let (tx, rx) = channel();
    for index in 0..3 {
        let tx = tx.clone();
        pool.execute(move || tx.send(index).unwrap());
    }
    pool.execute_rev(move || tx.send(9).unwrap());
    drop(pool);
    while let Some(((), task)) = queue.next() {
        task(());
    }
    assert_eq!(rx.try_iter().collect::<Vec<_>>(), [9, 0, 1, 2]);
}

pub struct MessageThreadPool<T: Clone + Send + 'static> {
    sender: Sender<Box<dyn FnOnce(Option<T>) + Send + 'static >>,
    msg_senders: Vec<Sender<T >>
}

impl<T> MessageThreadPool<T> where T: Clone + Send + 'static {
    pub fn new(cx: &mut Cx, num_threads: usize) -> Self {
        let (sender, receiver) = channel::<Box<dyn FnOnce(Option<T>) + Send + 'static >> ();
        let receiver = Arc::new(Mutex::new(receiver));
        let mut msg_senders = Vec::new();
        for _ in 0..num_threads {
            let receiver = receiver.clone();
            let (msg_send, msg_recv) = channel::<T>();
            msg_senders.push(msg_send);
            cx.spawn_thread(move || loop {
                let task = if let Ok(receiver) = receiver.lock() {
                    match receiver.recv() {
                        Ok(task) => task,
                        Err(_) => return
                    }
                }
                else {
                    panic!();
                };
                let mut msg_out = None;
                while let Ok(msg) = msg_recv.try_recv() {
                    msg_out = Some(msg);
                }
                task(msg_out);
            })
        }
        Self {
            sender,
            msg_senders
        }
    }
    
    pub fn send_msg(&self, msg: T) {
        for sender in &self.msg_senders {
            sender.send(msg.clone()).unwrap();
        }
    }
    
    pub fn execute<F>(&self, task: F) where F: FnOnce(Option<T>) + Send + 'static {
        self.sender.send(Box::new(task)).unwrap();
    }
}
