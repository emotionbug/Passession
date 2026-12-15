use std::{collections::VecDeque, mem, os::raw::c_int, ptr, time::Instant};


use self::super::libc_sys;


#[derive(Clone, Copy)]
pub struct SelectTimer {
    id: u64,
    timeout: f64,
    repeats: bool,
    delta_timeout: f64,
}

pub struct SelectTimers {
    pub timers: VecDeque<SelectTimer>,
    pub time_start: Instant,
    pub select_time: f64,
}

impl SelectTimers {
    pub fn new() -> Self {
        Self {
            timers: Default::default(),
            time_start: Instant::now(),
            select_time: 0.0
        }
    }
    
    pub fn select(&mut self, read_fds: &[c_int]) {
        self.select_until(read_fds, None);
    }

    pub fn select_until(&mut self, read_fds: &[c_int], deadline: Option<f64>) {
        let mut fds = mem::MaybeUninit::uninit();
        unsafe {
            libc_sys::FD_ZERO(fds.as_mut_ptr());
            // PSESS: upstream also selected fd 0. A GUI launched with stdin at EOF or
            // /dev/null (desktop launchers, systemd, xvfb-run) finds it readable forever, so
            // `select` never blocks and the GUI thread spins. Only explicit sources wake us.
            for &fd in read_fds {
                assert!(fd >= 0 && (fd as usize) < libc_sys::FD_SETSIZE);
                libc_sys::FD_SET(fd, fds.as_mut_ptr());
            }
        }
        let now = self.time_now();
        let timer_delay = self.timers.front().map(|timer| timer.delta_timeout - (now - self.select_time));
        let delay = match (timer_delay, deadline.map(|deadline| deadline - now)) {
            (Some(timer), Some(frame)) => Some(timer.min(frame)),
            (timer, frame) => timer.or(frame),
        };
        let mut timeout = delay.map(|delay| {
            let micros = (delay.max(0.0) * 1_000_000.0).ceil() as u64;
            libc_sys::timeval {
                tv_sec: (micros / 1_000_000) as libc_sys::time_t,
                tv_usec: (micros % 1_000_000) as libc_sys::suseconds_t,
            }
        });
        let _nfds = unsafe {libc_sys::select(
            read_fds.iter().copied().max().map_or(0, |fd| fd + 1),
            fds.as_mut_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            timeout.as_mut().map(|t| t as *mut _).unwrap_or(ptr::null_mut())
        )};  
    }
    
    #[cfg(not(any(linux_direct, target_env = "ohos", target_os = "android")))]
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let next = self.timers.front()?;
        self.time_start.checked_add(std::time::Duration::from_secs_f64(
            (self.select_time + next.delta_timeout).max(0.0),
        ))
    }

    pub fn time_now(&self) -> f64 {
        let time_now = Instant::now(); //unsafe {mach_absolute_time()};
        (time_now.duration_since(self.time_start)).as_secs_f64() 
    }
    
    pub fn update_timers(&mut self, out: &mut Vec<u64>) {
        let last_select_time = self.select_time;
        self.select_time = self.time_now();
        self.advance(self.select_time - last_select_time, out);
    }

    fn advance(&mut self, mut select_time_used: f64, out: &mut Vec<u64>) {
        out.clear();
        while let Some(timer) = self.timers.front_mut() {
            // If the amount of time that elapsed is less than `delta_timeout` for the
            // next timer, then no more timers need to be fired.
            //  println!("TIMER COMPARE {} {}", select_time_used, timer.delta_timeout);
            if select_time_used < timer.delta_timeout {
                timer.delta_timeout -= select_time_used;
                break;
            }
            
            let timer = self.timers.pop_front().unwrap();
            // The fired head's delay is consumed; its successor's delta already counts from it.
            select_time_used -= timer.delta_timeout;
            if timer.repeats {
                // Collapse missed ticks after suspend or a slow frame. Deadlines
                // in this list are still relative to the head we just popped.
                let delay = if select_time_used < timer.timeout {
                    timer.timeout
                } else {
                    // Rounding just below a whole interval must not put a
                    // second tick at the current time (e.g. 10.0 % 0.1).
                    let next = timer.timeout - select_time_used % timer.timeout;
                    select_time_used + if next < 1e-9 { timer.timeout } else { next }
                };
                self.insert_timer(timer.id, timer.timeout, true, delay);
            }
            out.push(timer.id);
        }
    }
    
    
    pub fn start_timer(&mut self, id: u64, timeout: f64, repeats: bool) {
        let timeout = if repeats { timeout.max(0.001) } else { timeout };
        self.insert_timer(id, timeout, repeats, timeout);
    }

    // Each delay counts from the preceding timer. The first firing may
    // have a different delay than the subsequent repeat interval.
    fn insert_timer(&mut self, id: u64, timeout: f64, repeats: bool, mut delta_timeout: f64) {
        let index = self.timers.iter().position( | timer | {
            if delta_timeout < timer.delta_timeout {
                return true;
            }
            delta_timeout -= timer.delta_timeout;
            false
        }).unwrap_or(self.timers.len());
        
        // Insert the timer in the list.
        //
        // We also store the original `timeout` with each timer. This is necessary if the timer is
        // repeatable and we want to restart it later on.
        self.timers.insert(
            index,
            SelectTimer {
                id,
                timeout,
                repeats,
                delta_timeout,
            },
        );
        
        // The timer succeeding the newly inserted timer now has a new timer preceding it, so we
        // need to adjust its `delta_timeout`.
        //
        // Note that by construction, `timer.delta_timeout < delta_timeout`. Otherwise, the newly
        // inserted timer would have been inserted *after* the timer succeeding it, not before it.
        if index < self.timers.len() - 1 {
            let timer = &mut self.timers[index + 1];
            // This computation should never underflow (see above)
            timer.delta_timeout -= delta_timeout;
        }
    }
    
    pub fn stop_timer(&mut self, id: u64) {
        let Some(index) = self.timers.iter().position(|timer| timer.id == id) else {
            return;
        };
        // PSESS: upstream assumed only the head is ever stopped and dropped the timer. A
        // pending timer stopped anywhere else took its delay with it, so every later timer
        // fired early (a replaced toast vanished at once). Its successor inherits the delay.
        let removed = self.timers.remove(index).unwrap();
        if let Some(next) = self.timers.get_mut(index) {
            next.delta_timeout += removed.delta_timeout;
        }
    }
    
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(id, absolute due time in µs)` for every pending timer.
    fn due(timers: &SelectTimers) -> Vec<(u64, i64)> {
        let mut at = 0.0;
        timers.timers.iter().map(|timer| {
            at += timer.delta_timeout;
            (timer.id, (at * 1_000_000.0).round() as i64)
        }).collect()
    }

    #[test]
    fn resume_delivers_each_interval_once_and_keeps_phase_and_one_shots() {
        let mut timers = SelectTimers::new();
        timers.start_timer(1, 0.125, true);
        timers.start_timer(2, 2.0, true);
        timers.start_timer(3, 10.0, false);
        timers.start_timer(4, 601.0, false);
        let mut fired = Vec::new();
        timers.advance(600.0625, &mut fired);
        assert_eq!(fired, [1, 2, 3]);
        assert_eq!(due(&timers), [(1, 62_500), (4, 937_500), (2, 1_937_500)]);
        timers.advance(0.0625, &mut fired);
        assert_eq!(fired, [1]);
        assert_eq!(due(&timers), [(1, 125_000), (4, 875_000), (2, 1_875_000)]);
    }

    #[test]
    fn decimal_interval_does_not_replay_the_tick_at_resume() {
        let mut timers = SelectTimers::new();
        timers.start_timer(1, 0.1, true);
        let mut fired = Vec::new();
        timers.advance(10.1, &mut fired);
        assert_eq!(fired, [1]);
        assert_eq!(due(&timers), [(1, 100_000)]);
    }

    #[test]
    fn zero_length_interval_yields_and_can_be_stopped() {
        let mut timers = SelectTimers::new();
        timers.start_timer(1, 0.0, true);
        timers.start_timer(2, 0.0, false);
        let mut fired = Vec::new();
        timers.advance(0.0025, &mut fired);
        assert_eq!(fired, [2, 1]);
        timers.stop_timer(1);
        assert!(timers.timers.is_empty());
    }

    #[test]
    fn stopping_a_pending_timer_keeps_every_other_deadline() {
        let mut timers = SelectTimers::new();
        timers.start_timer(1, 1.0, false);
        timers.start_timer(2, 2.2, false);
        timers.start_timer(3, 3.0, false);
        timers.stop_timer(2);
        assert_eq!(due(&timers), vec![(1, 1_000_000), (3, 3_000_000)]);
        timers.stop_timer(1);
        assert_eq!(due(&timers), vec![(3, 3_000_000)]);
        timers.start_timer(4, 2.2, false);
        assert_eq!(due(&timers), vec![(4, 2_200_000), (3, 3_000_000)]);
    }
}
