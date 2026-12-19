//! One draw-armed clock for visible motion and content deadlines. Text/geometry
//! requests rearm on paint; retained shader instances rearm without a widget draw.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use makepad_widgets::makepad_draw::makepad_platform::makepad_shader_compiler::ShaderTy;
use makepad_widgets::*;

use super::transition::Loop;

const UNFOCUSED_PERIOD: Duration = Duration::from_millis(250);
pub const MOTION_PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 30);

#[derive(Clone, Copy, Debug)]
struct Deadline {
    when: Instant,
    area: Area,
    period: Option<Duration>,
    effect: Option<InstanceEffect>,
}

/// Only a surface that is guaranteed opaque may submit a cover. Use its
/// conservative interior (exclude rounded corners), in the list that paints it.
/// The returned area can track a retained cover's geometry without repainting.
pub fn occlude(cx: &mut Cx2d, rect: Rect) -> Area {
    if rect.size.x <= 0.0 || rect.size.y <= 0.0 {
        return Area::Empty;
    }
    let mut area = Area::Empty;
    cx.add_rect_area(&mut area, rect);
    CLOCK.with(|clock| {
        if let Some(list) = area.draw_list_id() {
            clock.borrow_mut().covers.insert(list, area);
        }
    });
    area
}

enum Visibility {
    Visible,
    Hidden,
    Stale,
}

#[derive(Default)]
struct PaintOrder {
    lists: HashMap<DrawListId, (DrawListId, usize)>,
    covers: Vec<(DrawListId, usize, Rect)>,
}

impl PaintOrder {
    fn gather(&mut self, cx: &Cx, covers: &HashMap<DrawListId, Area>) {
        self.lists.clear();
        self.covers.clear();
        for area in covers.values() {
            if !area.is_attached(cx) {
                continue;
            }
            let list = area.draw_list_id().unwrap();
            if !self.lists.contains_key(&list)
                && let Some(pass) = cx.draw_lists[list].pass_id
                && let Some(root) = cx
                    .passes
                    .checked_index(pass)
                    .and_then(|pass| pass.main_draw_list_id)
            {
                self.visit(cx, root, root);
            }
            if let Some(&(root, z)) = self.lists.get(&list) {
                self.covers.push((root, z, area.clipped_rect(cx)));
            }
        }
    }

    fn visit(&mut self, cx: &Cx, root: DrawListId, id: DrawListId) {
        if self.lists.contains_key(&id) {
            return;
        }
        let Some(list) = cx.draw_lists.checked_index(id) else {
            return;
        };
        let z = self.lists.len();
        self.lists.insert(id, (root, z));
        for index in 0..list.draw_items.len() {
            if let Some(child) = list.draw_items[index].sub_list() {
                self.visit(cx, root, child);
            }
        }
    }

    fn visibility(&self, cx: &Cx, area: Area) -> Visibility {
        if area.is_attached(cx) {
            if self.suppresses(cx, area) {
                Visibility::Hidden
            } else {
                Visibility::Visible
            }
        } else if area.is_valid(cx) {
            // A retained scene can reattach without painting its indicators again.
            Visibility::Hidden
        } else {
            Visibility::Stale
        }
    }

    fn suppresses(&self, cx: &Cx, area: Area) -> bool {
        let rect = area.clipped_rect(cx);
        if rect.size.x <= 0.0 || rect.size.y <= 0.0 {
            return true;
        }
        let Some(&(root, z)) = area.draw_list_id().and_then(|id| self.lists.get(&id)) else {
            return false;
        };
        self.covers.iter().any(|&(owner, cover_z, cover)| {
            owner == root
                && cover_z > z
                && rect.pos.x >= cover.pos.x
                && rect.pos.y >= cover.pos.y
                && rect.pos.x + rect.size.x <= cover.pos.x + cover.size.x
                && rect.pos.y + rect.size.y <= cover.pos.y + cover.size.y
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum InstanceEffect {
    Cycle {
        field: LiveId,
        token: Loop,
        offset: f64,
    },
    Caret {
        start: Instant,
    },
    Sample(fn(&mut Cx, Area, u128) -> bool),
}

impl InstanceEffect {
    fn next_step(self, clock: &Clock, now: Instant, cadence: Duration) -> Instant {
        match self {
            Self::Caret { start } => caret_next_step(start, now, cadence),
            _ => clock.next_step(now, cadence),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Target {
    Repaint(DrawListId, bool),
    Phase(Area),
}

impl Deadline {
    fn target(&self) -> Target {
        if self.effect.is_some() {
            Target::Phase(self.area)
        } else {
            Target::Repaint(self.area.draw_list_id().unwrap(), self.period.is_some())
        }
    }
}

#[derive(Default)]
struct Schedule {
    entries: HashMap<Target, Deadline>,
    ordered: BTreeSet<(Instant, Target)>,
}

impl Schedule {
    fn insert(&mut self, deadline: Deadline) {
        let target = deadline.target();
        if let Some(old) = self.entries.get(&target) {
            if old.area.redraw_id() == deadline.area.redraw_id() && old.when <= deadline.when {
                return;
            }
            self.ordered.remove(&(old.when, target));
        }
        self.entries.insert(target, deadline);
        self.ordered.insert((deadline.when, target));
    }

    fn remove(&mut self, target: Target) -> Option<Deadline> {
        let old = self.entries.remove(&target)?;
        self.ordered.remove(&(old.when, target));
        Some(old)
    }

    fn next(&self) -> Option<Instant> {
        self.ordered.first().map(|&(when, _)| when)
    }

    fn pop_due(&mut self, now: Instant) -> Option<Deadline> {
        let &(when, target) = self.ordered.first()?;
        if when > now {
            return None;
        }
        self.remove(target)
    }
}

struct Clock {
    parked: HashMap<Target, Deadline>,
    covers: HashMap<DrawListId, Area>,
    paint_order: PaintOrder,
    schedule: Schedule,
    timer: Timer,
    armed: Option<Instant>,
    epoch: Instant,
    min_period: Duration,
    focused: bool,
    hidden: bool,
}

impl Clock {
    fn new() -> Self {
        Self {
            schedule: Schedule::default(),
            timer: Timer::default(),
            parked: HashMap::new(),
            covers: HashMap::new(),
            paint_order: PaintOrder::default(),
            armed: None,
            epoch: Instant::now(),
            min_period: Duration::ZERO,
            focused: true,
            hidden: false,
        }
    }

    fn next_step(&self, now: Instant, period: Duration) -> Instant {
        let period = period.max(self.min_period);
        let period = if self.focused {
            period
        } else {
            period.max(UNFOCUSED_PERIOD)
        };
        // Align to a shared grid: indicators drawn at slightly different times
        // should not schedule a burst of independent timers for each animation step.
        let period = period.as_nanos() as u64;
        let offset =
            (now.saturating_duration_since(self.epoch).as_nanos() % u128::from(period)) as u64;
        now + Duration::from_nanos(period - offset)
    }

    fn arm(&mut self, cx: &mut Cx, now: Instant) {
        let next = if self.hidden {
            None
        } else {
            self.schedule.next()
        };
        if next == self.armed {
            return;
        }
        if self.armed.is_some() {
            cx.stop_timer(self.timer);
        }
        self.armed = next;
        self.timer = next.map_or_else(Timer::default, |when| {
            // Platform timers can truncate sub-ms intervals. Round up so a timer
            // for an exact visible boundary cannot fire on its old value.
            let delay = when
                .saturating_duration_since(now)
                .as_nanos()
                .div_ceil(1_000_000)
                .max(1);
            cx.with_timer_owner(super::APP_TIMERS, |cx| {
                cx.start_timeout(delay as f64 / 1000.0)
            })
        });
    }

    fn set_focus(&mut self, focused: bool, now: Instant) {
        if self.focused == focused {
            return;
        }
        self.focused = focused;
        self.retime_motion(now);
    }

    fn retime_motion(&mut self, now: Instant) {
        // Rebucket only continuous motion, never exact content/expiry deadlines.
        let mut schedule = std::mem::take(&mut self.schedule);
        schedule.ordered.clear();
        for (&target, entry) in &mut schedule.entries {
            if let Some(period) = entry.period {
                entry.when = entry.effect.map_or_else(
                    || self.next_step(now, period),
                    |effect| effect.next_step(self, now, period),
                );
            }
            schedule.ordered.insert((entry.when, target));
        }
        self.schedule = schedule;
    }

    fn fire(&mut self, cx: &mut Cx, mut entry: Deadline, now: Instant, wall_ms: u128) {
        match self.paint_order.visibility(cx, entry.area) {
            Visibility::Visible => {}
            Visibility::Hidden => {
                self.parked.insert(entry.target(), entry);
                return;
            }
            Visibility::Stale => return,
        }
        if let Some(effect) = entry.effect {
            let updated = match effect {
                InstanceEffect::Cycle {
                    field,
                    token,
                    offset,
                } => write_instance(
                    cx,
                    entry.area,
                    field,
                    (token.resolve().phase(wall_ms as f64) + offset).rem_euclid(1.0) as f32,
                ),
                InstanceEffect::Caret { start } => {
                    write_instance(cx, entry.area, live_id!(opacity), caret_opacity(start, now))
                }
                InstanceEffect::Sample(sample) => sample(cx, entry.area, wall_ms),
            };
            if !updated {
                return;
            }
            // Writing the GPU instance sets pass.paint_dirty, not a widget Draw.
            // This registration survives retained replay until the instance detaches.
            entry.when = effect.next_step(self, now, entry.period.unwrap());
            self.schedule.insert(entry);
        } else {
            cx.redraw_area(entry.area);
        }
    }

    fn finish_draw(&mut self, cx: &mut Cx, now: Instant) {
        self.covers.retain(|_, area| area.is_valid(cx));
        if self.parked.is_empty() && self.schedule.entries.is_empty() {
            self.arm(cx, now);
            return;
        }
        self.paint_order.gather(cx, &self.covers);
        self.parked.retain(|&target, entry| {
            match self.paint_order.visibility(cx, entry.area) {
                Visibility::Visible => {}
                Visibility::Hidden => return true,
                Visibility::Stale => return false,
            }
            // On reattachment or uncover, sample wall time before the next period.
            entry.when = now;
            self.schedule.ordered.insert((now, target));
            self.schedule.entries.insert(target, *entry);
            false
        });
        self.schedule.entries.retain(|&target, entry| {
            match self.paint_order.visibility(cx, entry.area) {
                Visibility::Visible => true,
                visibility => {
                    self.schedule.ordered.remove(&(entry.when, target));
                    if matches!(visibility, Visibility::Hidden) {
                        self.parked.insert(target, *entry);
                    }
                    false
                }
            }
        });
        self.arm(cx, now);
    }
}

thread_local! {
    static CLOCK: RefCell<Clock> = RefCell::new(Clock::new());
}

/// Throttle the visual timers as well as the renderer. A retained area may
/// keep its old timer even when a change of graphics mode forces a redraw.
pub(crate) fn set_frame_rate(cx: &mut Cx, hz: u32) {
    cx.set_max_frame_rate(hz);
    let period = cx.min_frame_interval().unwrap_or_default();
    CLOCK.with(|clock| {
        let mut clock = clock.borrow_mut();
        if clock.min_period != period {
            clock.min_period = period;
            let now = Instant::now();
            clock.retime_motion(now);
            clock.arm(cx, now);
        }
    });
}

/// Register where an indicator was painted, not during measurement or on idle.
pub fn register_every(cx: &mut Cx, area: Area, period: Duration) {
    assert!(!period.is_zero() && period.as_nanos() <= u128::from(u64::MAX));
    schedule(cx, area, Some(period), None, None);
}

/// A one-shot repaint at the next actual content change (e.g. copy expiry).
pub fn register_until(cx: &mut Cx, area: Area, when: Instant) {
    schedule(cx, area, None, Some(when), None);
}

/// Drive a normalized phase on a retained float instance property.
pub fn animate(cx: &mut Cx, area: Area, field: LiveId, token: Loop) {
    animate_offset(cx, area, field, token, 0.0);
}

pub fn animate_offset(cx: &mut Cx, area: Area, field: LiveId, token: Loop, offset: f64) {
    let effect = InstanceEffect::Cycle {
        field,
        token,
        offset,
    };
    schedule(cx, area, Some(token.resolve().cadence), None, Some(effect));
}

/// A caret's phase is relative to the last edit/focus, not wall time.
pub fn blink_caret(cx: &mut Cx, area: Area, start: Instant) {
    let cadence = Loop::CaretBlink.resolve().cadence;
    let effect = InstanceEffect::Caret { start };
    let next = caret_next_step(start, Instant::now(), cadence);
    schedule(cx, area, Some(cadence), Some(next), Some(effect));
}

pub fn stop_caret_blink(cx: &mut Cx, area: Area) {
    if !area.is_empty() {
        CLOCK.with(|clock| {
            let mut clock = clock.borrow_mut();
            let target = Target::Phase(area);
            clock.schedule.remove(target);
            clock.parked.remove(&target);
            if !cx.in_draw_event() {
                clock.arm(cx, Instant::now());
            }
        });
    }
}

fn caret_next_step(start: Instant, now: Instant, cadence: Duration) -> Instant {
    let elapsed = now.saturating_duration_since(start);
    let remainder = elapsed.as_nanos() % cadence.as_nanos();
    now + (cadence - Duration::from_nanos(remainder as u64))
}

/// Sample several animated properties without a widget draw (e.g. arc ends).
pub fn sample(cx: &mut Cx, area: Area, period: Duration, update: fn(&mut Cx, Area, u128) -> bool) {
    schedule(
        cx,
        area,
        Some(period),
        None,
        Some(InstanceEffect::Sample(update)),
    );
}

pub fn write_instance(cx: &mut Cx, area: Area, field: LiveId, value: f32) -> bool {
    area.set_shader_field(cx, field, ShaderTy::Float, &[value])
}

pub fn loop_phase(token: Loop) -> f64 {
    token.resolve().phase(now_ms() as f64)
}

pub fn caret_opacity(start: Instant, now: Instant) -> f32 {
    let style = Loop::CaretBlink.resolve();
    let elapsed = now.saturating_duration_since(start).as_nanos();
    if elapsed % style.period.as_nanos() < style.cadence.as_nanos() {
        1.0
    } else {
        0.0
    }
}

/// Minute/hour/day boundaries for relative age labels that become dates after a week.
pub(crate) fn relative_time_delay(at: Option<i64>, now_ms: i64) -> Option<Duration> {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    const WEEK: i64 = 7 * DAY;
    let elapsed = now_ms.saturating_sub(at?);
    let next = match elapsed {
        ..MINUTE => MINUTE.saturating_sub(elapsed),
        MINUTE..HOUR => MINUTE - elapsed % MINUTE,
        HOUR..DAY => HOUR - elapsed % HOUR,
        DAY..WEEK => DAY - elapsed % DAY,
        _ => return None,
    };
    Some(Duration::from_millis(next as u64))
}

pub(crate) fn register_relative_time(cx: &mut Cx2d, rect: Rect, at: Option<i64>, now_ms: i64) {
    if let Some(delay) = relative_time_delay(at, now_ms) {
        let mut area = Area::Empty;
        cx.add_rect_area(&mut area, rect);
        register_until(cx, area, Instant::now() + delay);
    }
}

fn schedule(
    cx: &mut Cx,
    area: Area,
    period: Option<Duration>,
    when: Option<Instant>,
    effect: Option<InstanceEffect>,
) {
    if area.is_empty() {
        return;
    }
    CLOCK.with(|clock| {
        let mut clock = clock.borrow_mut();
        let now = Instant::now();
        let when = when.unwrap_or_else(|| clock.next_step(now, period.unwrap()));
        let entry = Deadline {
            when,
            area,
            period,
            effect,
        };
        clock.parked.remove(&entry.target());
        clock.schedule.insert(entry);
        if !cx.in_draw_event() {
            clock.arm(cx, now);
        }
    });
}

/// Remove a registration when its retained paint detaches before the deadline.
pub fn cancel(cx: &mut Cx, area: Area) {
    if let Some(list) = area.draw_list_id() {
        CLOCK.with(|clock| {
            let mut clock = clock.borrow_mut();
            for target in [
                Target::Repaint(list, false),
                Target::Repaint(list, true),
                Target::Phase(area),
            ] {
                if clock
                    .schedule
                    .entries
                    .get(&target)
                    .is_some_and(|entry| entry.area.redraw_id() == area.redraw_id())
                {
                    clock.schedule.remove(target);
                }
                if clock
                    .parked
                    .get(&target)
                    .is_some_and(|entry| entry.area.redraw_id() == area.redraw_id())
                {
                    clock.parked.remove(&target);
                }
            }
            if !cx.in_draw_event() {
                clock.arm(cx, Instant::now());
            }
        });
    }
}

/// Milliseconds since the Unix epoch; indicators reading wall time stay in phase.
pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// The displayed state and `register_every` share the same step grid.
pub fn step(period: Duration, states: u128) -> usize {
    CLOCK.with(|clock| {
        let elapsed = clock.borrow().epoch.elapsed().as_nanos();
        ((elapsed / period.as_nanos()) % states) as usize
    })
}

/// Run after the final per-window overlay composition. Covered indicators keep
/// their retained state but do not arm the timer until the cover moves away.
pub fn finish_draw(cx: &mut Cx) {
    CLOCK.with(|clock| clock.borrow_mut().finish_draw(cx, Instant::now()));
}

/// Shell: forwards timer and lifecycle events.
pub fn handle_event(cx: &mut Cx, event: &Event) {
    if !matches!(
        event,
        Event::Timer(_)
            | Event::AppGotFocus
            | Event::AppLostFocus
            | Event::Background
            | Event::Pause
            | Event::Foreground
            | Event::Resume
    ) {
        return;
    }
    CLOCK.with(|clock| {
        let mut clock = clock.borrow_mut();
        if matches!(event, Event::Timer(_)) && clock.timer.is_event(event).is_none() {
            return;
        }
        let now = Instant::now();
        match event {
            Event::AppGotFocus => clock.set_focus(true, now),
            Event::AppLostFocus => clock.set_focus(false, now),
            Event::Background | Event::Pause => clock.hidden = true,
            Event::Foreground | Event::Resume => {
                if clock.hidden {
                    clock.hidden = false;
                    // Wall time advanced while hidden. Refresh live retained paint,
                    // then let visible redraws arm their next content deadline.
                    let mut schedule = std::mem::take(&mut clock.schedule);
                    let wall_ms = now_ms();
                    for (_, entry) in schedule.entries.drain() {
                        clock.fire(cx, entry, now, wall_ms);
                    }
                    schedule.entries.extend(clock.schedule.entries.drain());
                    std::mem::swap(&mut schedule.ordered, &mut clock.schedule.ordered);
                    clock.schedule = schedule;
                }
            }
            Event::Timer(_) => {
                clock.armed = None;
                clock.timer = Timer::default();
                let wall_ms = now_ms();
                while let Some(entry) = clock.schedule.pop_due(now) {
                    clock.fire(cx, entry, now, wall_ms);
                }
            }
            _ => unreachable!(),
        }
        clock.arm(cx, now);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(list: DrawListId, redraw_id: u64) -> Area {
        Area::Rect(RectArea {
            draw_list_id: list,
            rect_id: 0,
            redraw_id,
        })
    }

    #[test]
    fn indicator_clock_arms_only_the_earliest_due_areas() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let first = DrawList2d::new(&mut cx);
        let second = DrawList2d::new(&mut cx);
        let now = Instant::now();
        let early = now + Duration::from_secs(1);
        let late = now + Duration::from_secs(2);
        let mut clock = Clock::new();
        clock.arm(&mut cx, now);
        assert_eq!(clock.armed, None);
        for (when, list) in [(late, second.id()), (early, first.id())] {
            clock.schedule.insert(Deadline {
                when,
                area: area(list, 1),
                period: None,
                effect: None,
            });
            clock.arm(&mut cx, now);
            assert_eq!(clock.armed, Some(when));
        }
        assert!(clock.schedule.pop_due(now).is_none());
        assert_eq!(
            clock.schedule.pop_due(early).map(|entry| entry.area),
            Some(area(first.id(), 1))
        );
        assert!(clock.schedule.pop_due(early).is_none());
        clock.arm(&mut cx, early);
        assert_eq!(clock.armed, Some(late));
        assert_eq!(
            clock.schedule.pop_due(late).map(|entry| entry.area),
            Some(area(second.id(), 1))
        );
        clock.arm(&mut cx, late);
        assert_eq!(clock.armed, None);
    }

    #[test]
    fn graphics_change_retimes_motion_without_delaying_content_or_unfocused_throttle() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList2d::new(&mut cx);
        let mut clock = Clock::new();
        let now = clock.epoch;
        let expiry = now + Duration::from_millis(45);
        let motion = Deadline {
            when: now + MOTION_PERIOD,
            area: area(list.id(), 1),
            period: Some(MOTION_PERIOD),
            effect: None,
        };
        clock.schedule.insert(motion);
        clock.schedule.insert(Deadline {
            when: expiry,
            period: None,
            ..motion
        });
        clock.min_period = Duration::from_millis(100);
        clock.retime_motion(now);
        assert_eq!(clock.schedule.next(), Some(expiry));
        let _ = clock.schedule.pop_due(expiry);
        assert_eq!(
            clock.schedule.next(),
            Some(now + Duration::from_millis(100))
        );
        clock.set_focus(false, now);
        assert_eq!(clock.schedule.next(), Some(now + UNFOCUSED_PERIOD));
        clock.min_period = MOTION_PERIOD;
        clock.set_focus(true, now);
        assert_eq!(clock.schedule.next(), Some(now + MOTION_PERIOD));
    }

    #[test]
    fn indicator_clock_replaces_old_paint_and_keeps_one_wakeup() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let list = DrawList2d::new(&mut cx);
        let now = Instant::now();
        let expiry = now + Duration::from_millis(1500);
        let mut schedule = Schedule::default();
        for redraw_id in [1, 1, 2] {
            schedule.insert(Deadline {
                when: expiry,
                area: area(list.id(), redraw_id),
                period: None,
                effect: None,
            });
        }
        assert_eq!(schedule.next(), Some(expiry));
        assert_eq!(
            schedule.pop_due(expiry).map(|entry| entry.area),
            Some(area(list.id(), 2))
        );
        assert!(schedule.pop_due(expiry).is_none());
        assert_eq!(schedule.next(), None);
    }
}

#[cfg(test)]
mod paint_tests {
    use super::*;

    #[test]
    fn retained_elapsed_deadline_wakes_on_return_without_input() {
        use makepad_widgets::makepad_draw::CxDraw;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        makepad_widgets::makepad_draw::live_design(&mut cx);
        crate::theme::live_design(&mut cx);
        crate::theme::DrawBox::register_main_module(&mut cx);
        cx.live_expand();
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(100.0, 80.0));
        let mut root = DrawList2d::new(&mut cx);
        let mut scene = DrawList2d::new(&mut cx);
        let mut label = DrawList2d::new(&mut cx);
        let mut area = Area::Empty;
        let event = DrawEvent::default();
        {
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            root.begin_always(&mut draw);
            scene.begin_always(&mut draw);
            label.begin_always(&mut draw);
            let mut draw = Cx2d::new(&mut draw);
            draw.begin_pass_sized_turtle(Layout::default());
            draw.add_rect_area(
                &mut area,
                Rect {
                    pos: DVec2::default(),
                    size: dvec2(40.0, 16.0),
                },
            );
            draw.end_pass_sized_turtle();
            label.end(&mut draw);
            scene.end(&mut draw);
            root.end(&mut draw);
            draw.end_pass(&pass);
        }
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let mut clock = Clock::new();
        clock.schedule.insert(Deadline {
            when: deadline,
            area,
            period: None,
            effect: None,
        });
        clock.finish_draw(&mut cx, now);
        assert_eq!(clock.armed, Some(deadline));

        let mut show_scene = |cx: &mut Cx, show| {
            let mut draw = CxDraw::new(cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            root.begin_always(&mut draw);
            if show {
                assert!(scene.begin_maybe(&mut draw, false).is_err()); // retained replay
            }
            root.end(&mut draw);
            draw.end_pass(&pass);
        };
        show_scene(&mut cx, false);
        clock.finish_draw(&mut cx, now);
        assert_eq!(clock.armed, None);

        show_scene(&mut cx, true);
        let returned = now + Duration::from_secs(4);
        clock.finish_draw(&mut cx, returned);
        let due = clock.schedule.pop_due(returned).expect("overdue label");
        cx.new_draw_event = DrawEvent::default();
        clock.fire(&mut cx, due, returned, 0);
        assert!(cx.new_draw_event.draw_lists().contains(&label.id()));

        // A due wake racing the hide must park too; a replaced label must not revive.
        show_scene(&mut cx, false);
        clock.fire(&mut cx, due, returned, 0);
        assert!(clock.parked.contains_key(&due.target()));
        label.release(&mut CxDraw::new(&mut cx, &event));
        clock.finish_draw(&mut cx, returned);
        assert!(clock.parked.is_empty());
        assert_eq!(clock.armed, None);
    }

    #[test]
    fn indicator_clock_caret_follows_its_token_without_redrawing() {
        use makepad_widgets::makepad_draw::CxDraw;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        makepad_widgets::makepad_draw::live_design(&mut cx);
        crate::theme::live_design(&mut cx);
        crate::theme::DrawBox::register_main_module(&mut cx);
        cx.live_expand();
        let mut caret = crate::theme::DrawBox::new_local(&mut cx);
        let pass = Pass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(50.0, 50.0));
        let mut host = DrawList2d::new(&mut cx);
        {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            host.begin_always(&mut draw);
            let mut draw = Cx2d::new(&mut draw);
            draw.begin_pass_sized_turtle(Layout::default());
            caret.paint(
                &mut draw,
                Rect {
                    pos: dvec2(10.0, 10.0),
                    size: dvec2(2.0, 12.0),
                },
                Vec4 {
                    x: 1.0,
                    y: 1.0,
                    z: 1.0,
                    w: 1.0,
                },
                0.0,
            );
            draw.end_pass_sized_turtle();
            host.end(&mut draw);
            draw.end_pass(&pass);
        }

        let area = caret.area();
        let start = Instant::now();
        let style = Loop::CaretBlink.resolve();
        let opacity = |cx: &Cx| {
            area.get_read_ref(cx, live_id!(opacity), ShaderTy::Float)
                .unwrap()
                .buffer[0]
        };
        assert_eq!(opacity(&cx), 1.0);
        let mut clock = Clock::new();
        let hidden_at = start + style.cadence;
        clock.schedule.insert(Deadline {
            when: hidden_at,
            area,
            period: Some(style.cadence),
            effect: Some(InstanceEffect::Caret { start }),
        });
        cx.new_draw_event = DrawEvent::default();
        for (when, alpha) in [(hidden_at, 0.0), (start + style.period, 1.0)] {
            let entry = clock.schedule.pop_due(when).unwrap();
            assert_eq!(entry.when, when);
            clock.fire(&mut cx, entry, when, 0);
            assert_eq!(opacity(&cx), alpha);
            assert!(!cx.new_draw_event.will_redraw());
        }
    }

    #[test]
    fn indicator_clock_cycle_does_not_invalidate_host_and_stops_under_opaque_cover() {
        use makepad_widgets::makepad_draw::CxDraw;

        let mut cx = Cx::new(Box::new(|_, _| {}));
        makepad_widgets::makepad_draw::live_design(&mut cx);
        crate::theme::live_design(&mut cx);
        crate::theme::DrawRing::register_main_module(&mut cx);
        cx.live_expand();
        let mut ring = crate::theme::DrawRing::new_local(&mut cx);
        let pass = Pass::new(&mut cx);
        let bounds = Rect {
            pos: dvec2(0.0, 0.0),
            size: dvec2(160.0, 210.0),
        };
        pass.set_size(&mut cx, bounds.size);
        let mut root = DrawList2d::new(&mut cx);
        let mut host = DrawList2d::new(&mut cx);
        let mut cover = DrawList2d::new(&mut cx);
        let mut cover_area = Area::Empty;
        let event = DrawEvent::default();
        {
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            root.begin_always(&mut draw);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass_sized_turtle(Layout::default());
            host.begin_always(&mut cx);
            ring.rotation = -1.0;
            ring.draw_abs(
                &mut cx,
                Rect {
                    pos: dvec2(30.0, 60.0),
                    size: dvec2(12.0, 12.0),
                },
            );
            host.end(&mut cx);
            cover.begin_always(&mut cx);
            cx.add_rect_area(&mut cover_area, bounds);
            cover.end(&mut cx);
            cx.end_pass_sized_turtle();
            root.end(&mut cx);
            cx.end_pass(&pass);
        }

        let area = ring.area();
        let now = Instant::now();
        let entry = Deadline {
            when: now,
            area,
            period: Some(Loop::Spinner.resolve().cadence),
            effect: Some(InstanceEffect::Cycle {
                field: live_id!(rotation),
                token: Loop::Spinner,
                offset: 0.0,
            }),
        };
        let mut clock = Clock::new();
        cx.new_draw_event = DrawEvent::default();
        clock.fire(&mut cx, entry, now, 900);
        let phase = area
            .get_read_ref(&cx, live_id!(rotation), ShaderTy::Float)
            .unwrap();
        assert!((0.0..1.0).contains(&phase.buffer[0]));
        assert!(
            !cx.new_draw_event.will_redraw(),
            "phase update invalidated the host"
        );
        assert!(clock.schedule.next().is_some());

        clock.covers.insert(cover.id(), cover_area);
        clock.finish_draw(&mut cx, now);
        assert_eq!(clock.armed, None);
        assert_eq!(clock.parked.len(), 1);

        // Moving a retained cover away at the start of a close resumes the
        // covered indicator without any host or cover layout.
        cover_area.set_rect(&mut cx, &Rect::default());
        clock.finish_draw(&mut cx, now);
        assert_eq!(clock.armed, Some(now));
        assert!(clock.parked.is_empty());

        // Once the opening motion settles on the host again, park its loop.
        cover_area.set_rect(&mut cx, &bounds);
        clock.finish_draw(&mut cx, now);
        assert_eq!(clock.armed, None);
        assert_eq!(clock.parked.len(), 1);

        // Exposing the retained host (no new host paint) makes it eligible again.
        {
            let mut draw = CxDraw::new(&mut cx, &event);
            cover.release(&mut draw);
        }
        clock.finish_draw(&mut cx, now);
        assert_eq!(clock.armed, Some(now));
        assert!(clock.parked.is_empty());
        clock.hidden = true;
        clock.arm(&mut cx, now);
        assert_eq!(clock.armed, None);
    }
}
