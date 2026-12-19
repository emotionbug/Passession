//! Syntax highlighting of source views in background jobs (`psess-highlight`), replacing the
//! Flutter `SourceController` highlight pass. A document is parsed whole (never line by line);
//! results carry each line's fingerprint so a row edited since the parse draws plain until the
//! next result lands. One job per document runs at a time; the newest text is parsed next.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use makepad_widgets::*;
use psess_highlight::{ColorScheme, HighlightStyle, SyntaxThemeId, resolve_syntax_colors};

use super::kit::hex_color;

/// Exclusive byte ends let a viewport seek directly to its first intersecting run.
type LineTokens = Vec<(usize, Option<HighlightStyle>)>;

pub struct Highlighted {
    pub revision: u64,
    lines: Vec<(u64, LineTokens)>,
    checked: Cell<Option<(u64, usize, bool)>>,
}

impl Highlighted {
    /// The last parse may still be useful while an edit is being highlighted.
    /// Validate a stale physical line once, not once per wrapped row.
    pub(super) fn runs(
        &self,
        index: usize,
        text: &str,
        revision: u64,
        from: usize,
    ) -> &[(usize, Option<HighlightStyle>)] {
        let Some((fingerprint, tokens)) = self.lines.get(index) else {
            return &[];
        };
        if revision != self.revision {
            let matches = match self.checked.get() {
                Some((r, line, valid)) if (r, line) == (revision, index) => valid,
                _ => {
                    let valid = *fingerprint == line_fingerprint(text);
                    self.checked.set(Some((revision, index, valid)));
                    valid
                }
            };
            if !matches {
                return &[];
            }
        }
        &tokens[tokens.partition_point(|&(end, _)| end <= from)..]
    }
}

pub fn line_fingerprint(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[test]
fn reopening_a_file_ignores_a_late_parse_with_the_same_revision() {
    let key = "reopened";
    WORKER.with(|worker| {
        let mut worker = worker.borrow_mut();
        worker.docs.insert(
            key.into(),
            Doc {
                running: Some(LiveId::unique()),
                result: None,
            },
        );
        worker
            .receiver
            .sender()
            .send(Done {
                key: key.into(),
                ticket: LiveId::unique(),
                revision: 0,
                result: Ok(vec![(line_fingerprint("old text"), vec![(8, None)])]),
            })
            .unwrap();
    });
    poll();
    assert!(result(key).is_none());
    forget(key);
}

#[test]
fn runs_seek_to_intersecting_tokens_and_reject_stale_source() {
    let text = "한\txy";
    let h = Highlighted {
        revision: 1,
        lines: vec![(
            line_fingerprint(text),
            vec![(3, None), (4, None), (6, None)],
        )],
        checked: Cell::new(None),
    };
    assert_eq!(h.runs(0, text, 1, 3)[0].0, 4);
    assert_eq!(h.runs(0, text, 2, 5)[0].0, 6);
    assert!(h.runs(0, text, 2, 6).is_empty());
    assert!(h.runs(0, "abc", 3, 0).is_empty());
}

struct Done {
    key: String,
    ticket: LiveId,
    revision: u64,
    result: Result<Vec<(u64, LineTokens)>, String>,
}

#[derive(Default)]
struct Doc {
    running: Option<LiveId>,
    result: Option<Rc<Highlighted>>,
}

struct Worker {
    receiver: ToUIReceiver<Done>,
    docs: HashMap<String, Doc>,
}

thread_local! {
    static WORKER: RefCell<Worker> = RefCell::new(Worker {
        receiver: ToUIReceiver::with_signal(crate::common::wake::FILES),
        docs: HashMap::new(),
    });
}

fn spawn(
    sender: ToUISender<Done>,
    ticket: LiveId,
    key: String,
    revision: u64,
    text: Arc<String>,
    filename: String,
) -> std::io::Result<()> {
    crate::common::background::spawn("psess-files-highlight", move || {
        let result = psess_highlight::highlight_code(&text, &filename)
            .map(|lines| {
                let mut raw = text.split('\n');
                lines
                    .into_iter()
                    .map(|tokens| {
                        let line = raw.next().unwrap_or("");
                        let mut end = 0;
                        let runs = tokens
                            .iter()
                            .map(|token| {
                                end += token.text.len();
                                (end, token.style)
                            })
                            .collect();
                        (line_fingerprint(line), runs)
                    })
                    .collect()
            })
            .map_err(|error| error.to_string());
        let _ = sender.send(Done {
            key,
            ticket,
            revision,
            result,
        });
    })
}

/// A completion wakes the editor. Wait for that draw to take the latest
/// snapshot: retaining a pending Arc would force a full copy on every edit.
pub(super) fn request(key: &str, revision: u64, text: &Arc<String>, filename: &str) -> bool {
    WORKER.with(|worker| {
        let mut worker = worker.borrow_mut();
        if let Some(doc) = worker.docs.get(key) {
            if doc.result.as_ref().is_some_and(|r| r.revision == revision) {
                return true;
            }
            if doc.running.is_some() {
                return false;
            }
        }
        let ticket = LiveId::unique();
        if spawn(
            worker.receiver.sender(),
            ticket,
            key.to_owned(),
            revision,
            Arc::clone(text),
            filename.to_owned(),
        )
        .is_err()
        {
            return false;
        }
        worker.docs.entry(key.to_owned()).or_default().running = Some(ticket);
        true
    })
}

pub fn result(key: &str) -> Option<Rc<Highlighted>> {
    WORKER.with(|worker| {
        worker
            .borrow()
            .docs
            .get(key)
            .and_then(|doc| doc.result.clone())
    })
}

pub fn forget(key: &str) {
    WORKER.with(|worker| {
        worker.borrow_mut().docs.remove(key);
    });
}

/// Collects finished parses; returns whether any arrived.
pub fn poll() -> bool {
    WORKER.with(|worker| {
        let mut worker = worker.borrow_mut();
        let mut any = false;
        while let Ok(done) = worker.receiver.try_recv() {
            let Some(doc) = worker.docs.get_mut(&done.key) else {
                continue;
            };
            // A closed and reopened tab can have the same key and revision.
            if doc.running != Some(done.ticket) {
                continue;
            }
            any = true;
            doc.running = None;
            if let Ok(lines) = done.result {
                doc.result = Some(Rc::new(Highlighted {
                    revision: done.revision,
                    lines,
                    checked: Cell::new(None),
                }));
            }
        }
        any
    })
}

/// The role colours of the `syntaxTheme` preference (default `one`) for the app brightness.
pub fn colors(theme: &str, dark: bool) -> [Vec4; 20] {
    let id = SyntaxThemeId::from_name(theme).unwrap_or(SyntaxThemeId::One);
    let scheme = if dark {
        ColorScheme::Dark
    } else {
        ColorScheme::Light
    };
    let palette = resolve_syntax_colors(id, scheme);
    let mut out = [Vec4::default(); 20];
    for role in HighlightStyle::ALL {
        out[role as usize] = hex_color(palette.color(role));
    }
    out
}
