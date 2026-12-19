//! Bounded discovery handoff shared by UI and background text layout.
use super::font_family::FontFamilyId;
use std::{
    collections::VecDeque,
    sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex, Weak},
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MissingGlyph {
    pub family: FontFamilyId,
    pub character: char,
}

#[derive(Debug, Default)]
struct Pending {
    queue: VecDeque<MissingGlyph>,
    // One Unicode bitmap per participating family, allocated on its first miss.
    // Unlike an LRU, this cannot retry negative discoveries forever on a
    // document containing more distinct missing characters than the cache fits.
    seen: Vec<Vec<u64>>,
    overflow: bool,
}

#[derive(Debug)]
pub struct FallbackRequests {
    families: Vec<FontFamilyId>,
    pending: Mutex<Pending>,
    drain_epoch: AtomicUsize,
}

// A shape can be shared by different family IDs with identical font lists.
// A weak handle identifies a discovery epoch without keeping its bitmap alive.
#[derive(Clone, Debug)]
pub(super) struct Discovery {
    family: FontFamilyId,
    requests: Weak<FallbackRequests>,
    retry_after: Option<usize>,
}

impl Discovery {
    pub(super) fn current(&self, family: FontFamilyId, requests: &Arc<FallbackRequests>) -> bool {
        self.family == family && self.requests.as_ptr() == Arc::as_ptr(requests)
            && self.retry_after.is_none_or(|epoch| epoch == requests.drain_epoch.load(Ordering::Acquire))
    }
}

impl FallbackRequests {
    pub fn new(families: Vec<FontFamilyId>) -> Self {
        let seen = vec![Vec::new(); families.len()];
        Self {
            families, pending: Mutex::new(Pending { seen, ..Pending::default() }),
            drain_epoch: AtomicUsize::new(0),
        }
    }

    pub fn request(&self, missing: MissingGlyph) {
        self.enqueue(missing.family, &[missing.character]);
    }

    pub(super) fn discover(
        self: &Arc<Self>, family: FontFamilyId, characters: impl Iterator<Item = char>,
    ) -> Discovery {
        let mut discovery = Discovery { family, requests: Arc::downgrade(self), retry_after: None };
        // Don't hold the shared lock while segmenting an arbitrary grapheme.
        let mut batch = ['\0'; 128];
        let mut count = 0;
        for character in characters {
            if count > 0 && batch[count - 1] == character { continue; }
            batch[count] = character;
            count += 1;
            if count == batch.len() {
                discovery.retry_after = self.enqueue(family, &batch);
                if discovery.retry_after.is_some() { return discovery; }
                count = 0;
            }
        }
        if count != 0 { discovery.retry_after = self.enqueue(family, &batch[..count]); }
        discovery
    }

    fn enqueue(&self, id: FontFamilyId, characters: &[char]) -> Option<usize> {
        let family = self.families.iter().position(|family| *family == id)?;
        let mut pending = self.pending.lock().unwrap();
        let was_empty = pending.queue.is_empty();
        let mut retry_after = None;
        for &character in characters {
            if character.is_control() { continue; }
            let codepoint = character as usize;
            let (word, mask) = (codepoint / 64, 1u64 << (codepoint % 64));
            if pending.seen[family].is_empty() {
                pending.seen[family].resize(0x110000 / 64, 0);
            }
            if pending.seen[family][word] & mask != 0 { continue; }
            if pending.queue.len() == 4096 {
                pending.overflow = true;
                retry_after = Some(self.drain_epoch.load(Ordering::Relaxed));
                break;
            }
            pending.seen[family][word] |= mask;
            pending.queue.push_back(MissingGlyph { family: id, character });
        }
        if was_empty && !pending.queue.is_empty() {
            drop(pending);
            makepad_platform::SignalToUI::set_ui_signal();
        }
        retry_after
    }

    /// At most 128 OS probes per worker batch. Overflow requires a fresh layout
    /// after the batch, even if all probes were negative: omitted misses must be
    /// discovered again rather than stranded in a cached missing-glyph layout.
    pub fn drain(&self) -> (Vec<MissingGlyph>, bool) {
        let mut pending = self.pending.lock().unwrap();
        let count = pending.queue.len().min(128);
        let requests = pending.queue.drain(..count).collect();
        let overflow = std::mem::take(&mut pending.overflow);
        if overflow { self.drain_epoch.fetch_add(1, Ordering::Release); }
        (requests, overflow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misses_are_deduplicated_and_new_epochs_retry_negatives() {
        let family = FontFamilyId::from(1);
        let requests = FallbackRequests::new(vec![family]);
        let missing = MissingGlyph { family, character: '𐐀' };
        requests.request(missing);
        requests.request(missing);
        assert_eq!(requests.drain(), (vec![missing], false));
        requests.request(missing);
        assert!(requests.drain().0.is_empty());
        let refreshed = FallbackRequests::new(vec![family]);
        refreshed.request(missing);
        assert_eq!(refreshed.drain().0, vec![missing]);
    }

    #[test]
    fn cached_discovery_retries_only_an_overflow_after_space_opens() {
        let family = FontFamilyId::from(1);
        let other = FontFamilyId::from(2);
        let requests = Arc::new(FallbackRequests::new(vec![family, other]));
        let covered = requests.discover(family, (0x4000..0x5000).map(|n| char::from_u32(n).unwrap()));
        let omitted = requests.discover(family, "𐐀".chars());
        assert!(omitted.current(family, &requests));
        assert!(!covered.current(other, &requests));
        assert!(requests.drain().1);
        assert!(covered.current(family, &requests));
        assert!(!omitted.current(family, &requests));
        requests.discover(family, "𐐀".chars());
        assert_eq!(requests.pending.lock().unwrap().queue.back().unwrap().character, '𐐀');
    }

    #[test]
    fn queue_overflow_does_not_mark_omitted_characters_resolved() {
        let family = FontFamilyId::from(2);
        let requests = FallbackRequests::new(vec![family]);
        for codepoint in 0x4000..0x5000 {
            requests.request(MissingGlyph { family, character: char::from_u32(codepoint).unwrap() });
        }
        let omitted = MissingGlyph { family, character: '𐐀' };
        requests.request(omitted);
        let (batch, overflow) = requests.drain();
        assert_eq!(batch.len(), 128);
        assert!(overflow);
        requests.request(omitted);
        let mut found = false;
        loop {
            let (batch, _) = requests.drain();
            if batch.is_empty() { break; }
            found |= batch.contains(&omitted);
        }
        assert!(found);
    }

    #[test]
    fn unavailable_glyphs_beyond_queue_capacity_eventually_quiesce() {
        let family = FontFamilyId::from(3);
        let requests = FallbackRequests::new(vec![family]);
        let mut discovered = 0;
        let mut quiescent = false;
        // Simulate entirely negative OS results and a fresh layout after each
        // batch. More than both the queue and the former 8192-entry LRU fit.
        for _ in 0..100 {
            for codepoint in 0x10000..0x10000 + 9000 {
                requests.request(MissingGlyph { family, character: char::from_u32(codepoint).unwrap() });
            }
            let (batch, overflow) = requests.drain();
            discovered += batch.len();
            if batch.is_empty() {
                assert!(!overflow);
                quiescent = true;
                break;
            }
        }
        assert!(quiescent, "negative results must stop requesting redraws");
        assert_eq!(discovered, 9000, "every scalar is discovered exactly once");
    }
}
