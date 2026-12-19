//! PSESS's opt-in main-loop diagnostic. The reporter sleeps off the UI thread so
//! even a completely idle event loop produces samples without being woken.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    fmt::Display,
    panic::Location,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{cx::Cx, event::Event};

pub(crate) type Owner = &'static Location<'static>;

#[derive(Default)]
struct Cost {
    count: usize,
    time: Duration,
}

impl Cost {
    fn add(&mut self, time: Duration) {
        self.count += 1;
        self.time += time;
    }
}

impl Display for Cost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{:.3}ms", self.count, ms(self.time))
    }
}

#[derive(Default)]
struct Sample {
    events: BTreeMap<&'static str, Cost>,
    timers: BTreeMap<Option<Owner>, Cost>,
    next_frame_requests: BTreeMap<Owner, usize>,
    redraws: BTreeMap<Owner, usize>,
    layers: BTreeMap<Owner, (usize, usize)>,
    actions: usize,
    render_passes: usize,
    render_frames: usize,
    render_time: Duration,
    max_draw: Duration,
    max_render: Duration,
    draw_calls: usize,
    instances: usize,
    new_glyphs: usize,
    instance_upload_bytes: usize,
    instance_cpu_peak: usize,
    instance_gpu_peak: usize,
    idle_pool_peak: usize,
    projected: usize,
    staged_bytes: usize,
    checked_lists: usize,
    reused_lists: usize,
    skipped_passes: usize,
    synthetic_hover: usize,
    shaped_rows: usize,
    reused_rows: usize,
    layout_quanta: usize,
    layout_cancelled: usize,
    layout_wait_us: u64,
    layout_cancelled_us: u64,
    surface_wait: Cost,
    text_cache_peak: usize,
    texture_cpu_peak: usize,
    split_repairs: usize,
    repair_pixels_saved: u64,
    texture_uploads: usize,
    texture_upload_bytes: u64,
    core_queue_peak: usize,
    core_queue_oldest: Duration,
    surface_presents: usize,
    surface_repair_pct_sum: f64,
    surface_reuse_waits: usize,
    surface_deferred: usize,
    surface_publish_time: Duration,
}

pub(crate) struct FrameTrace {
    // Accumulate on the render thread; do not take a mutex for each batch.
    draw_calls: Cell<usize>,
    instances: Cell<usize>,
    upload_bytes: Cell<usize>,
    sample: Arc<Mutex<Sample>>,
    timers: HashMap<u64, (Owner, bool)>,
}

impl FrameTrace {
    pub(crate) fn new() -> Option<Box<Self>> {
        if std::env::var_os("PSESS_FRAME_TRACE").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return None;
        }
        let sample = Arc::new(Mutex::new(Sample::default()));
        let reporter = Arc::downgrade(&sample);
        if let Err(error) = std::thread::Builder::new().name("psess-frame-trace".into()).spawn(move || {
            let started = Instant::now();
            let mut previous = started;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let Some(sample) = reporter.upgrade() else { break };
                let now = Instant::now();
                let sample = std::mem::take(&mut *sample.lock().unwrap());
                sample.report(now.duration_since(started), now.duration_since(previous));
                previous = now;
            }
        }) {
            eprintln!("PSESS_FRAME_TRACE: could not start reporter: {error}");
            return None;
        }
        Some(Box::new(Self {
            sample, timers: HashMap::new(), draw_calls: Cell::new(0), instances: Cell::new(0),
            upload_bytes: Cell::new(0),
        }))
    }

    pub(crate) fn timer_owner(&mut self, event: &Event) -> Option<Owner> {
        let Event::Timer(event) = event else { return None };
        let (owner, repeats) = self.timers.get(&event.timer_id).copied()?;
        if !repeats {
            self.timers.remove(&event.timer_id);
        }
        Some(owner)
    }

    pub(crate) fn event(&self, event: &Event, owner: Option<Owner>, elapsed: Duration) {
        let mut sample = self.sample.lock().unwrap();
        sample.events.entry(event.name()).or_default().add(elapsed);
        match event {
            Event::Timer(_) => sample.timers.entry(owner).or_default().add(elapsed),
            Event::Actions(actions) => sample.actions += actions.len(),
            Event::Draw(_) => sample.max_draw = sample.max_draw.max(elapsed),
            _ => (),
        }
    }

    pub(crate) fn start_timer(&mut self, id: u64, owner: Owner, repeats: bool) {
        self.timers.insert(id, (owner, repeats));
    }

    pub(crate) fn stop_timer(&mut self, id: u64) {
        self.timers.remove(&id);
    }

    pub(crate) fn redraw(&self, owner: Owner) {
        *self.sample.lock().unwrap().redraws.entry(owner).or_default() += 1;
    }

    pub(crate) fn next_frame(&self, owner: Owner) {
        *self.sample.lock().unwrap().next_frame_requests.entry(owner).or_default() += 1;
    }

    pub(crate) fn instance_upload(&self, bytes: usize) {
        self.upload_bytes.set(self.upload_bytes.get() + bytes);
    }

    pub(crate) fn damage(&self, projected: usize, staged: usize, headers: usize, reused: usize) {
        let mut sample = self.sample.lock().unwrap();
        sample.projected += projected;
        sample.staged_bytes += staged;
        sample.checked_lists += headers;
        sample.reused_lists += reused;
    }

    pub(crate) fn skipped_pass(&self) {
        self.sample.lock().unwrap().skipped_passes += 1;
    }

    pub(crate) fn synthetic_hover(&self) {
        self.sample.lock().unwrap().synthetic_hover += 1;
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub(crate) fn surface_sync_wait(&self, elapsed: Duration) {
        self.sample.lock().unwrap().surface_wait.add(elapsed);
    }

    fn drain_submissions(&self, sample: &mut Sample) {
        sample.draw_calls += self.draw_calls.take();
        sample.instances += self.instances.take();
        sample.instance_upload_bytes += self.upload_bytes.take();
    }

    pub(crate) fn draw_call(&self, instances: usize) {
        self.draw_calls.set(self.draw_calls.get() + 1);
        self.instances.set(self.instances.get() + instances);
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios", target_os = "windows"))]
    pub(crate) fn repair(&self, repair: crate::damage::DamageRegion) {
        if repair.rects().len() > 1 {
            let mut sample = self.sample.lock().unwrap();
            sample.split_repairs += 1;
            sample.repair_pixels_saved += repair.bounds().area() - repair.area();
        }
    }

    /// Includes native presentation where synchronous. Not a GPU timestamp.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios", target_os = "android", target_os = "windows"))]
    pub(crate) fn render(&self, passes: usize, elapsed: Duration) {
        let mut sample = self.sample.lock().unwrap();
        sample.render_passes += passes;
        sample.render_frames += usize::from(passes != 0);
        sample.render_time += elapsed;
        sample.max_render = sample.max_render.max(elapsed);
        self.drain_submissions(&mut sample);
    }

    pub(crate) fn texture_upload(&self, width: usize, height: usize, bytes_per_pixel: usize) {
        let mut sample = self.sample.lock().unwrap();
        sample.texture_uploads += 1;
        sample.texture_upload_bytes += width as u64 * height as u64 * bytes_per_pixel as u64;
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub(crate) fn surface_deferred(&self, reuse_wait: bool) {
        let mut sample = self.sample.lock().unwrap();
        sample.surface_deferred += 1;
        sample.surface_reuse_waits += usize::from(reuse_wait);
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub(crate) fn surface_presented(
        &self, [width, height]: [i32; 2], repair: crate::damage::DamageRegion, elapsed: Duration,
    ) {
        self.repair(repair);
        let mut sample = self.sample.lock().unwrap();
        sample.surface_presents += 1;
        sample.surface_repair_pct_sum += 100.0 * repair.area() as f64 / (f64::from(width) * f64::from(height));
        sample.surface_publish_time += elapsed;
    }
}

impl Cx {
    #[doc(hidden)]
    pub fn frame_trace_enabled(&self) -> bool { self.frame_trace.is_some() }

    #[doc(hidden)]
    pub fn frame_trace_layout(&self, read: impl FnOnce() -> (usize, usize, usize, usize, u64, u64)) {
        if let Some(trace) = &self.frame_trace {
            let (shaped, reused, quanta, cancelled, wait_us, cancelled_us) = read();
            let mut sample = trace.sample.lock().unwrap();
            sample.shaped_rows += shaped;
            sample.reused_rows += reused;
            sample.layout_quanta += quanta;
            sample.layout_cancelled += cancelled;
            sample.layout_wait_us += wait_us;
            sample.layout_cancelled_us += cancelled_us;
        }
    }

    #[doc(hidden)]
    pub fn frame_trace_text(&self, stats: impl FnOnce() -> (usize, usize)) {
        if let Some(trace) = &self.frame_trace {
            let (new_glyphs, cache_bytes) = stats();
            let mut sample = trace.sample.lock().unwrap();
            sample.new_glyphs += new_glyphs;
            sample.text_cache_peak = sample.text_cache_peak.max(cache_bytes);
        }
    }

    pub(crate) fn frame_trace_texture_memory(&self) {
        if let Some(trace) = &self.frame_trace {
            use crate::texture::TextureFormat::*;
            let bytes = self.textures.0.pool.iter().map(|texture| match &texture.format {
                VecBGRAu8_32 { data, .. } | VecMipBGRAu8_32 { data, .. } =>
                    data.as_ref().map_or(0, |pixels| pixels.capacity() * 4),
                VecRf32 { data, .. } | VecRGBAf32 { data, .. } =>
                    data.as_ref().map_or(0, |pixels| pixels.capacity() * 4),
                VecRu8 { data, .. } | VecRGu8 { data, .. } =>
                    data.as_ref().map_or(0, Vec::capacity),
                _ => 0,
            }).sum();
            let (cpu, gpu, idle) = self.draw_lists.instance_memory();
            let mut sample = trace.sample.lock().unwrap();
            sample.texture_cpu_peak = sample.texture_cpu_peak.max(bytes);
            sample.instance_cpu_peak = sample.instance_cpu_peak.max(cpu);
            sample.instance_gpu_peak = sample.instance_gpu_peak.max(gpu);
            sample.idle_pool_peak = sample.idle_pool_peak.max(idle);
            #[cfg(target_arch = "wasm32")]
            trace.drain_submissions(&mut sample);
        }
    }

    #[doc(hidden)]
    pub fn frame_trace_layer(&self, kind: &'static Location<'static>, repaint: bool) {
        if let Some(trace) = &self.frame_trace {
            let mut sample = trace.sample.lock().unwrap();
            let counts = sample.layers.entry(kind).or_default();
            if repaint {
                counts.0 += 1;
            } else {
                counts.1 += 1;
            }
        }
    }

    #[doc(hidden)]
    pub fn frame_trace_core_queue(&self, backlog: impl FnOnce() -> (usize, Duration)) {
        if let Some(trace) = &self.frame_trace {
            let (count, oldest) = backlog();
            let mut sample = trace.sample.lock().unwrap();
            sample.core_queue_peak = sample.core_queue_peak.max(count);
            sample.core_queue_oldest = sample.core_queue_oldest.max(oldest);
        }
    }
}

fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

fn series(rows: impl Iterator<Item = impl Display>) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for row in rows {
        if !text.is_empty() {
            text.push(',');
        }
        write!(text, "{row}").unwrap();
    }
    text
}

impl Sample {
    fn report(self, since_start: Duration, interval: Duration) {
        let event = |name| self.events.get(name).map_or(0, |cost| cost.count);
        let draw_time = self.events.get("Draw").map_or(Duration::ZERO, |cost| cost.time);
        let all_event_time: Duration = self.events.values().map(|cost| cost.time).sum();
        eprintln!(
            concat!(
                "PSESS_FRAME_TRACE t={:.3}s interval={:.3}s draw={} render_passes={} render_frames={} next_frame={} timer={} signal={} actions={}/{} ",
                "event_ms={:.3} draw_ms={:.3} render_ms={:.3} max_draw_ms={:.3} max_render_ms={:.3} draw_calls={} instances={} new_glyphs={} ",
                "text_cache_peak_bytes={} texture_cpu_peak_bytes={} split_repairs={} repair_pixels_saved={} texture_uploads={} texture_upload_bytes={} ",
                "surface_presents={} surface_repair_pct={:.2} surface_reuse_waits={} surface_deferred={} surface_publish_ms={:.3} core_queue_peak={} core_queue_oldest_ms={:.3} ",
                "instance_upload_bytes={} instance_cpu_peak_bytes={} instance_gpu_peak_bytes={} idle_pool_peak_bytes={} ",
                "damage_projected={} damage_staged_bytes={} checked_lists={} reused_lists={} skipped_passes={} synthetic_hover={} ",
                "editor_shaped_rows={} editor_reused_rows={} layout_quanta={} layout_cancelled={} layout_wait_us={} layout_cancelled_us={} ",
                "surface_sync_waits={} surface_sync_wait_ms={:.3} events=[{}] timers=[{}] next_frame_requests=[{}] layers=[{}] redraw=[{}]"
            ),
            since_start.as_secs_f64(), interval.as_secs_f64(), event("Draw"), self.render_passes, self.render_frames,
            event("NextFrame"), event("Timer"), event("Signal"), event("Actions"), self.actions,
            ms(all_event_time - draw_time), ms(draw_time), ms(self.render_time),
            ms(self.max_draw), ms(self.max_render), self.draw_calls, self.instances, self.new_glyphs,
            self.text_cache_peak, self.texture_cpu_peak, self.split_repairs, self.repair_pixels_saved,
            self.texture_uploads, self.texture_upload_bytes,
            self.surface_presents, self.surface_repair_pct_sum / self.surface_presents.max(1) as f64,
            self.surface_reuse_waits, self.surface_deferred, ms(self.surface_publish_time),
            self.core_queue_peak, ms(self.core_queue_oldest),
            self.instance_upload_bytes, self.instance_cpu_peak, self.instance_gpu_peak, self.idle_pool_peak,
            self.projected, self.staged_bytes, self.checked_lists, self.reused_lists, self.skipped_passes, self.synthetic_hover,
            self.shaped_rows, self.reused_rows, self.layout_quanta, self.layout_cancelled, self.layout_wait_us, self.layout_cancelled_us,
            self.surface_wait.count, ms(self.surface_wait.time),
            series(self.events.iter().map(|(name, cost)| format!("{name}={cost}"))),
            series(self.timers.iter().map(|(owner, cost)| {
                owner.map_or_else(|| format!("unknown={cost}"), |owner| format!("{owner}={cost}"))
            })),
            series(self.next_frame_requests.iter().map(|(owner, n)| format!("{owner}={n}"))),
            series(self.layers.iter().map(|(kind, (repaint, replay))| format!("{kind}={repaint}/{replay}"))),
            series(self.redraws.iter().map(|(owner, n)| format!("{owner}={n}"))),
        );
    }
}
