//! Sparse concept vectors plus one round of local relevance feedback. A concept
//! can cross languages; distinctive terms shared by strong matches can pull in
//! related project-specific vocabulary even when it isn't in the dictionary.
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

static CONCEPTS: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    let groups = [
        "login signin authentication authenticate authenticated auth oauth 로그인 인증",
        "logout signout 로그아웃",
        "permission permissions access authorize authorization 권한 인가 접근 허용",
        "session sessions conversation conversations chat chats history 대화 세션 기록 채팅",
        "restore restored restoring recovery recover recovered resume resuming replay 복구 복원 재개 되돌리기",
        "crash crashes crashed crashing panic segfault hang hangs freeze freezes frozen 충돌 크래시 멈춤 먹통 강제종료",
        "error errors failed fails failing failure failures bug bugs broken regression exception 문제 버그 오류 에러 실패 회귀",
        "fix fixes fixed fixing repair repaired resolve resolved solution 수정 해결 고치 고쳤 고친 바로잡",
        "slow slower sluggish latency performance speed optimize optimized optimization lag 성능 느림 느린 느려 속도 지연 최적화",
        "memory heap ram 메모리",
        "leak leaks leaking leaked 누수",
        "cache caching cached 캐시",
        "timeout overdue timedout 시간초과 타임아웃",
        "database storage store persisted persistence sql sqlite db 저장소 데이터베이스 저장 영속성",
        "connection connections disconnect disconnected reconnect reconnecting network socket websocket offline 연결 재연결 네트워크 끊김 끊어 끊긴",
        "retry retries retrying backoff 재시도 재시작",
        "sync synchronize synchronization syncing 동기화",
        "build builds compile compiler compilation compiled building 빌드 컴파일",
        "test tests testing check checks verify verification validate validation 테스트 검증 검사",
        "deploy deployment publish release rollout ship shipping 배포 릴리스 출시 게시",
        "commit commits committed 커밋",
        "revert rollback undo reverted 롤백 취소 원복",
        "design architecture decision decisions decided choose chose chosen prefer preferred rationale why because instead tradeoff 결정 설계 선택 합의 이유 왜 채택 때문 대안",
        "model models llm 모델",
        "agent agents worker workers 에이전트 작업자",
        "mobile phone smartphone 모바일 휴대폰 스마트폰 기기",
        "android 안드로이드",
        "ios iphone 아이폰",
        "notifications notification alert alerts push 알림 푸시",
        "update upgrade migration migrate migrated 변경 이전 마이그레이션 업데이트",
        "ui interface screen view display layout 화면 표시 레이아웃 인터페이스",
        "search find retrieval lookup query 검색 조회 탐색",
        "delete remove removed deleted 삭제 제거",
        "upload uploads uploaded attachment 첨부 업로드",
        "download downloads downloaded 다운로드 내려받기",
        "config configuration settings preferences setup 환경설정 설정 구성",
        "security secure safety vulnerability vulnerabilities 보안 안전 취약점",
        "concurrency concurrent race deadlock lock locking parallel 동시성 교착 경쟁 병렬 잠금",
        "cost costs price pricing budget usage spend billing 비용 사용량 예산 요금",
        "background 백그라운드",
        "startup initialization boot launch start 시작 실행 초기화",
        "keyboard input typing ime 키보드 입력",
        "scroll scrolling 스크롤",
        "translate translation language localization i18n 번역 언어 다국어 현지화",
        "cancel cancelled canceled stop abort interruption 중지 중단 정지",
        "plan planning task tasks mission missions 작업 계획 미션",
    ];
    let mut map = HashMap::new();
    for group in groups {
        let key = group.split_whitespace().next().unwrap();
        for word in group.split_whitespace() {
            map.insert(word, key);
        }
    }
    map
});

fn term(word: &str) -> Option<&str> {
    if let Some(key) = CONCEPTS.get(word) {
        return Some(key);
    }
    if word.chars().nth(1).is_none() || word.len() > 72 {
        return None;
    }
    let mut base = word;
    if word.ends_with(|ch: char| ('가'..='힣').contains(&ch)) {
        for (i, _) in word.char_indices().rev().take_while(|(i, _)| *i >= 6) {
            if let Some(key) = CONCEPTS.get(&word[..i]) {
                return Some(key);
            }
        }
        for suffix in [
            "에서",
            "으로",
            "에는",
            "하고",
            "하는",
            "했던",
            "했던가",
            "은",
            "는",
            "이",
            "가",
            "을",
            "를",
            "에",
            "와",
            "과",
            "도",
            "의",
        ] {
            if let Some(stem) = word.strip_suffix(suffix)
                && stem.chars().count() >= 2
            {
                base = stem;
                break;
            }
        }
    }
    (!matches!(
        base,
        "the"
            | "that"
            | "this"
            | "and"
            | "for"
            | "from"
            | "what"
            | "was"
            | "were"
            | "are"
            | "did"
            | "does"
            | "our"
            | "how"
            | "when"
            | "where"
            | "with"
            | "you"
            | "can"
            | "to"
            | "is"
            | "in"
            | "of"
            | "we"
            | "on"
            | "it"
            | "at"
            | "me"
            | "please"
            | "show"
            | "어떻게"
            | "했던"
            | "언제"
            | "알려줘"
            | "찾아줘"
            | "관련"
            | "대한"
            | "지난"
            | "예전"
            | "그때"
            | "했어"
            | "했던가"
            | "합니다"
            | "했습니다"
    ))
    .then_some(base)
}

// Keep original byte offsets for snippets; never index the source by a
// normalized string's byte offset (lowercasing may change UTF-8 length).
fn terms(text: &str, mut add: impl FnMut(&str, usize)) {
    static WORD: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)\b(?:log|sign)\s+in\b|\b(?:log|sign)\s+out\b|[가-힣]+|[a-z0-9]+|[\p{L}\p{N}]+",
        )
        .unwrap()
    });
    for token in WORD.find_iter(text).take(1200) {
        let raw = token.as_str();
        if raw.len() > 72 {
            continue;
        }
        if raw.contains(char::is_whitespace) {
            add(
                if raw.to_ascii_lowercase().ends_with("in") {
                    "login"
                } else {
                    "logout"
                },
                token.start(),
            );
            continue;
        }
        let mut start = 0;
        for (i, ch) in raw.char_indices().skip(1) {
            if ch.is_ascii_uppercase() && raw.as_bytes()[i - 1].is_ascii_lowercase() {
                if let Some(key) = term(&raw[start..i].to_lowercase()) {
                    add(key, token.start() + start);
                }
                start = i;
            }
        }
        if let Some(key) = term(&raw[start..].to_lowercase()) {
            add(key, token.start() + start);
        }
    }
}

#[derive(Default)]
pub(super) struct Hit {
    pub score: f32,
    pub offset: usize,
    pub evidence: Vec<String>,
    pub related: bool,
}

struct Posting {
    doc: usize,
    offset: usize,
    count: u16,
}

pub(super) fn rank(query: &str, texts: &[&str]) -> Vec<Hit> {
    let mut hits: Vec<_> = texts.iter().map(|_| Hit::default()).collect();
    if query.is_empty() {
        return hits;
    }
    let mut wanted = HashSet::new();
    terms(query, |word, _| {
        wanted.insert(word.to_owned());
    });
    let mut index: HashMap<String, Vec<Posting>> = HashMap::new();
    let mut lengths = vec![0usize; texts.len()];
    for (doc, text) in texts.iter().enumerate() {
        terms(text, |key, offset| {
            let posting = Posting {
                doc,
                offset,
                count: 1,
            };
            if let Some(postings) = index.get_mut(key) {
                if let Some(last) = postings.last_mut()
                    && last.doc == doc
                {
                    last.count += 1;
                    return;
                }
                postings.push(posting);
            } else if index.len() < 32_768 || wanted.contains(key) {
                index.insert(key.to_owned(), vec![posting]);
            } else {
                return;
            }
            lengths[doc] += 1;
        });
    }
    let weight = |n: usize| (1.0 + (texts.len() as f32 + 1.0) / (1.0 + n as f32)).ln();
    let mut keys: Vec<_> = wanted
        .iter()
        .filter_map(|s| index.get(s).map(|p| (s, p)))
        .collect();
    keys.sort_unstable_by_key(|(word, postings)| (postings.len(), *word));
    for (word, postings) in keys {
        for p in postings {
            let hit = &mut hits[p.doc];
            let frequency = f32::from(p.count);
            hit.score += weight(postings.len())
                * (2.2 * frequency / (frequency + 1.0 + (lengths[p.doc] as f32 / 50.).sqrt()));
            if hit.evidence.is_empty() {
                hit.offset = p.offset;
            }
            if hit.evidence.len() < 4 {
                hit.evidence.push(word.clone());
            }
        }
    }
    // Expand through terms concentrated in multiple direct matches, not every
    // term in one long, possibly untrusted message. No iterative propagation.
    let peak = hits.iter().map(|h| h.score).fold(0.0, f32::max);
    if peak > 0.0 {
        let mut bridges = Vec::new();
        for (word, postings) in &index {
            if wanted.contains(word) || postings.len() < 3 || postings.len() > 40 {
                continue;
            }
            let count = postings
                .iter()
                .filter(|p| hits[p.doc].score >= peak * 0.5)
                .count();
            if count >= 2 && count * 2 >= postings.len() {
                bridges.push((
                    weight(postings.len()) * count as f32 / postings.len() as f32,
                    word,
                    postings,
                ));
            }
        }
        bridges.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(b.1)));
        for (strength, word, postings) in bridges.into_iter().take(6) {
            for p in postings {
                let hit = &mut hits[p.doc];
                if hit.evidence.is_empty() || hit.related {
                    if hit.evidence.is_empty() {
                        hit.offset = p.offset;
                    }
                    hit.related = true;
                    hit.score = (hit.score + strength * 0.15).min(peak * 0.35);
                    hit.evidence.push(word.clone());
                }
            }
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilingual_intent_outranks_incidental_overlap() {
        let hits = rank(
            "로그인 실패를 어떻게 고쳤어?",
            &["Fixed sign in errors", "compile error", "login banner"],
        );
        assert!(hits[0].score > hits[1].score && hits[0].score > hits[2].score);
        let hits = rank(
            "why was startup slow",
            &["초기화가 느려진 이유", "프로젝트 설정"],
        );
        assert!(hits[0].score > 0. && hits[1].score == 0.);
    }

    #[test]
    fn vocabulary_is_learned_only_from_corroborated_matches() {
        let hits = rank(
            "latency",
            &[
                "slow flywheel rendering",
                "optimized flywheel",
                "flywheel scheduler",
                "rendering queue",
                "irrelevant",
            ],
        );
        assert!(hits[2].related && hits[2].evidence == ["flywheel"]);
        assert_eq!(hits[3].score, 0.);
        assert!(hits[0].score > hits[2].score);
    }
}
