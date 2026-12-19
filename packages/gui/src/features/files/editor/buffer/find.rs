//! Literal search in source bytes. A buffer owns at most one running scan; while
//! it winds down, only the newest query and revision are kept for the next one.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use makepad_widgets::ToUIReceiver;

use super::Selection;
use crate::common::background;

const INLINE_BYTES: usize = 32 * 1024;

#[derive(Default)]
pub(super) struct FindCache {
    needle: Arc<str>,
    revision: u64,
    match_case: bool,
    matches: Option<Matches>,
    running: Option<Scan>,
    #[cfg(test)]
    pub(super) scans: usize,
}

struct Scan {
    cancelled: Arc<AtomicBool>,
    reply: ToUIReceiver<Matches>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl FindCache {
    pub(super) fn cancel(&mut self) {
        self.running = None;
    }

    pub(super) fn matches(
        &mut self,
        text: &Arc<String>,
        revision: u64,
        needle: &str,
        match_case: bool,
    ) -> Option<&Matches> {
        let query_changed = &*self.needle != needle;
        if self.revision != revision || self.match_case != match_case || query_changed {
            if let Some(scan) = &self.running {
                scan.cancelled.store(true, Ordering::Relaxed);
            }
            self.revision = revision;
            self.match_case = match_case;
            if query_changed {
                self.needle = Arc::from(needle);
            }
            self.matches = None;
        }
        if let Some(scan) = &self.running
            && let Ok(matches) = scan.reply.try_recv()
        {
            self.finish(matches);
        }
        if self.matches.is_none() {
            let inline =
                needle.is_empty() || text.is_empty() || text.len() + needle.len() <= INLINE_BYTES;
            if !inline && self.running.is_some() {
                return None;
            }
            #[cfg(test)]
            {
                self.scans += 1;
            }
            if !inline && self.start(text) {
                return None;
            }
            // Small searches and systems unable to start a thread use the same matcher.
            self.running = None;
            self.matches = Some(find_matches(
                text,
                needle,
                match_case,
                &AtomicBool::new(false),
            ));
        }
        self.matches.as_ref()
    }

    fn start(&mut self, text: &Arc<String>) -> bool {
        let scan = Scan {
            cancelled: Arc::default(),
            reply: ToUIReceiver::with_signal(crate::common::wake::EDITOR),
        };
        let sender = scan.reply.sender();
        let cancelled = scan.cancelled.clone();
        let text = text.clone();
        let needle = self.needle.clone();
        let match_case = self.match_case;
        let job = background::spawn("psess-files-find", move || {
            let matches = find_matches(&text, &needle, match_case, &cancelled);
            drop(text);
            let _ = sender.send(matches);
        });
        self.running = job.ok().map(|()| scan);
        self.running.is_some()
    }

    fn finish(&mut self, matches: Matches) {
        let scan = self.running.take().unwrap();
        if !scan.cancelled.load(Ordering::Relaxed) {
            self.matches = Some(matches);
        }
    }
}

/// Non-overlapping ranges have strictly increasing starts *and* ends. Pair the
/// set bits in order, using separate bases so even a very long match fits.
struct Block {
    first: usize,
    start: usize,
    end: usize,
    starts: u64,
    ends: u64,
}

impl Block {
    fn ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let (mut starts, mut ends) = (self.starts, self.ends);
        std::iter::from_fn(move || {
            if starts == 0 {
                return None;
            }
            let start = self.start + starts.trailing_zeros() as usize;
            let end = self.end + ends.trailing_zeros() as usize;
            starts &= starts - 1;
            ends &= ends - 1;
            Some(start..end)
        })
    }
}

#[derive(Default)]
pub(in crate::features::files) struct Matches {
    blocks: Vec<Block>,
    len: usize,
    bytes: usize,
}

impl Matches {
    fn push(&mut self, start: usize, end: usize) {
        if let Some(block) = self.blocks.last_mut()
            && start - block.start < 64
            && end - block.end < 64
        {
            block.starts |= 1 << (start - block.start);
            block.ends |= 1 << (end - block.end);
        } else {
            self.blocks.push(Block {
                first: self.len,
                start,
                end,
                starts: 1,
                ends: 1,
            });
        }
        self.bytes += end - start;
        self.len += 1;
    }

    pub(in crate::features::files) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.blocks.iter().flat_map(Block::ranges)
    }

    pub(super) fn replaced(&self, text: &str, replacement: &str) -> Option<String> {
        if self.len == 0 {
            return None;
        }
        let mut out = String::with_capacity(text.len() - self.bytes + self.len * replacement.len());
        let mut last = 0;
        for matched in self.iter() {
            out.push_str(&text[last..matched.start]);
            out.push_str(replacement);
            last = matched.end;
        }
        out.push_str(&text[last..]);
        Some(out)
    }

    /// Seek by source position, then by ordinal, decoding at most two blocks.
    pub(in crate::features::files) fn navigate(
        &self,
        selection: Selection,
        previous: bool,
    ) -> Option<(usize, Range<usize>)> {
        if self.len == 0 {
            return None;
        }
        let offset = if previous {
            selection.start()
        } else {
            selection.end()
        };
        let after = self.blocks.partition_point(|block| block.start < offset);
        let block = &self.blocks[after.saturating_sub(1)];
        let before = block.first + block.ranges().take_while(|r| r.start < offset).count();
        let index = if previous {
            before.checked_sub(1).unwrap_or(self.len - 1)
        } else if before == self.len {
            0
        } else {
            before
        };
        let after = self.blocks.partition_point(|block| block.first <= index);
        let block = &self.blocks[after - 1];
        Some((index, block.ranges().nth(index - block.first).unwrap()))
    }
}

/// KMP on the lowercase stream. The ring maps just the last pattern's worth of
/// scalars back to original byte positions, marking interior expansion positions
/// as invalid. A rejected boundary still has a potentially useful suffix; only
/// accepted matches consume the entire candidate.
pub(super) fn find_matches(
    text: &str,
    needle: &str,
    match_case: bool,
    cancelled: &AtomicBool,
) -> Matches {
    let mut matches = Matches::default();
    if needle.is_empty() || text.is_empty() || cancelled.load(Ordering::Relaxed) {
        return matches;
    }
    if match_case {
        for (start, _) in text.match_indices(needle) {
            if matches.len.is_multiple_of(4096) && cancelled.load(Ordering::Relaxed) {
                return Matches::default();
            }
            matches.push(start, start + needle.len());
        }
        return matches;
    }

    let pattern: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    let mut prefix = vec![0; pattern.len()];
    let advance = |mut len: usize, ch: char, prefix: &[usize]| {
        while len > 0 && pattern[len] != ch {
            len = prefix[len - 1];
        }
        len + usize::from(pattern[len] == ch)
    };
    for i in 1..pattern.len() {
        if i.is_multiple_of(4096) && cancelled.load(Ordering::Relaxed) {
            return Matches::default();
        }
        prefix[i] = advance(prefix[i - 1], pattern[i], &prefix);
    }

    let mut starts = vec![0; pattern.len()];
    let (mut next, mut len) = (0, 0);
    let mut check_at = 4096;
    for (offset, ch) in text.char_indices() {
        if offset >= check_at {
            if cancelled.load(Ordering::Relaxed) {
                return Matches::default();
            }
            check_at = offset + 4096;
        }
        let mut lower = ch.to_lowercase().peekable();
        let mut start = offset;
        while let Some(scalar) = lower.next() {
            starts[next] = start;
            start = usize::MAX;
            next += 1;
            if next == pattern.len() {
                next = 0;
            }
            len = advance(len, scalar, &prefix);
            if len == pattern.len() {
                if starts[next] != usize::MAX && lower.peek().is_none() {
                    matches.push(starts[next], offset + ch.len_utf8());
                    len = 0;
                } else {
                    len = prefix[len - 1];
                }
            }
        }
    }
    matches
}
