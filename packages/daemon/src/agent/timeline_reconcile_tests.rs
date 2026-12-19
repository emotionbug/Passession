use super::*;

fn item(marker: &str, ty: &str, text: &str) -> Value {
    json!({"type":ty,"text":text,"metadata":{"ompStreamMessageId":marker}})
}
fn authority(marker: &str, items: Vec<Value>) -> Value {
    json!({"type":"timeline_reconcile","provider":"omp","turnId":"turn","messageId":marker,"items":items})
}
fn options() -> Value {
    json!({"turnId":"turn","timestamp":"2026-11-14T01:02:03.000Z"})
}
fn page(timeline: &Timeline) -> Value {
    timeline.fetch(&json!({"limit":0}))
}

#[test]
fn omp_message_reconcile_shortens_rewrites_unicode_and_invalidates_pages() {
    for (before, after) in [
        ("long answer", "long"),
        ("wrong answer", "right answer"),
        ("안녕하세요🙂", "안녕🌍"),
    ] {
        let mut timeline = Timeline::new();
        let mut original = item("message", "assistant_message", before);
        original["messageId"] = json!("durable-answer");
        timeline.append(original, &options());
        let previous = page(&timeline);
        let event = authority("message", vec![item("message", "assistant_message", after)]);
        let epoch = timeline.reconcile_message(&event, None).unwrap().unwrap();
        let updated = page(&timeline);
        assert_eq!(updated["rows"][0]["item"]["text"], after);
        assert_eq!(updated["rows"][0]["item"]["messageId"], "durable-answer");
        assert_eq!(updated["rows"][0]["turnId"], previous["rows"][0]["turnId"]);
        assert_eq!(
            updated["rows"][0]["timestamp"],
            previous["rows"][0]["timestamp"]
        );
        assert_ne!(updated["epoch"], previous["epoch"]);
        for direction in ["before", "after"] {
            let stale = timeline.fetch(
                &json!({"direction":direction,"cursor":{"epoch":previous["epoch"],"seq":1}}),
            );
            assert_eq!(stale["reset"], true);
            assert_eq!(stale["staleCursor"], true);
            assert_eq!(stale["rows"][0]["item"]["text"], after);
        }
        assert!(timeline.reconcile_message(&event, None).unwrap().is_none());
        assert_eq!(timeline.epoch(), epoch);
        assert_eq!(page(&timeline), updated);
    }
}

#[test]
fn omp_message_reconcile_reorders_changes_and_drops_blocks_preserving_neighbors() {
    let mut timeline = Timeline::new();
    let user = json!({"type":"user_message","text":"question","messageId":"client","clientMessageId":"client"});
    let tool = json!({"type":"tool_call","callId":"tool","name":"read","status":"completed","detail":{"type":"read","filePath":"file"}});
    timeline.append(
        user.clone(),
        &json!({"turnId":"turn","timestamp":"user-time","providerMessageId":"native-user"}),
    );
    timeline.append(item("message", "reasoning", "old thought"), &options());
    let mut answer = item("message", "assistant_message", "old answer");
    answer["messageId"] = json!("answer");
    timeline.append(
        answer,
        &json!({"turnId":"turn","timestamp":"answer-time","providerMessageId":"native-answer"}),
    );
    timeline.append(
        tool.clone(),
        &json!({"turnId":"turn","timestamp":"tool-time"}),
    );
    let event = authority(
        "message",
        vec![
            item("message", "assistant_message", "new answer"),
            item("message", "reasoning", "new thought"),
        ],
    );
    timeline.reconcile_message(&event, None).unwrap().unwrap();
    let rows = timeline.rows();
    assert_eq!(rows[0]["item"], user);
    assert_eq!(rows[0]["providerMessageId"], "native-user");
    assert_eq!(rows[0]["timestamp"], "user-time");
    assert_eq!(rows[1]["item"]["messageId"], "answer");
    assert_eq!(rows[1]["providerMessageId"], "native-answer");
    assert_eq!(rows[1]["timestamp"], "answer-time");
    assert_eq!(rows[1]["item"]["text"], "new answer");
    assert_eq!(rows[2]["item"]["text"], "new thought");
    assert_eq!(rows[3]["item"], tool);
    assert_eq!(rows[3]["timestamp"], "tool-time");
    assert_eq!(
        timeline.submitted_user_message("client").unwrap().unwrap()["providerMessageId"],
        "native-user"
    );

    // Drop the reasoning block, then the whole native message. Never drop its neighbors.
    timeline
        .reconcile_message(
            &authority(
                "message",
                vec![item("message", "assistant_message", "final")],
            ),
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(timeline.items().len(), 3);
    let empty = authority("message", vec![]);
    timeline.reconcile_message(&empty, None).unwrap().unwrap();
    assert_eq!(timeline.items(), vec![user, tool]);
    timeline.append(
        json!({"type":"tool_call","callId":"tool","status":"failed"}),
        &options(),
    );
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline.items()[1]["status"], "failed");
    let epoch = timeline.epoch().to_owned();
    assert!(timeline.reconcile_message(&empty, None).unwrap().is_none());
    assert_eq!(timeline.epoch(), epoch);

    let mut changed = Timeline::new();
    let mut old_block = item("changed", "reasoning", "not thinking");
    old_block["messageId"] = json!("changed-durable");
    changed.append(old_block, &options());
    changed
        .reconcile_message(
            &authority(
                "changed",
                vec![item("changed", "assistant_message", "answer")],
            ),
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(changed.items()[0]["type"], "assistant_message");
    assert_eq!(changed.items()[0]["text"], "answer");
    assert_eq!(changed.items()[0]["messageId"], "changed-durable");
}

#[test]
#[ignore = "timing probe for in-memory OMP message reconciliation"]
fn omp_message_reconcile_many_interleaved_blocks_timing() {
    use std::time::Instant;

    const BLOCKS: usize = 2_048;
    let kinds = ["reasoning", "assistant_message"];
    let user = json!({"type":"user_message","text":"question","clientMessageId":"question"});
    let tool = json!({"type":"tool_call","callId":"tool","status":"completed"});
    let mut incoming = Vec::new();
    let mut source = Vec::with_capacity(BLOCKS);
    for index in 0..BLOCKS {
        let mut old = item("message", kinds[index % 2], "streamed");
        old["messageId"] = json!(format!("durable-{index}"));
        old["clientMessageId"] = json!(format!("client-{index}"));
        source.push((
            old,
            json!({
                "turnId":"turn",
                "timestamp":format!("2026-11-14T01:{:02}:{:02}.000Z", index / 60, index % 60),
                "providerMessageId":format!("native-{index}")
            }),
        ));

        let ty = kinds[1 - index % 2];
        incoming.push(item("message", ty, &format!("final {index}")));
        if index % 8 == 0 {
            incoming.push(item("message", ty, "🙂"));
        }
    }
    let event = authority("message", incoming);

    let mut samples = [std::time::Duration::ZERO; 5];
    for sample in &mut samples {
        let mut timeline = Timeline::new();
        timeline.append(user.clone(), &options());
        for (old, opts) in &source {
            timeline.append(old.clone(), opts);
        }
        timeline.append(tool.clone(), &options());
        let old_epoch = timeline.epoch().to_owned();

        let start = Instant::now();
        let result = timeline.reconcile_message(&event, None);
        *sample = start.elapsed();

        let epoch = result.unwrap().unwrap();
        assert_ne!(epoch, old_epoch);
        let rows = timeline.rows();
        assert_eq!(rows.len(), BLOCKS + 2);
        assert_eq!(rows[0]["item"], user);
        assert_eq!(rows[BLOCKS + 1]["item"], tool);
        for (index, row) in rows[1..=BLOCKS].iter().enumerate() {
            let (old, opts) = &source[index ^ 1];
            let seq = index + 2;
            let text = if index % 8 == 0 {
                format!("final {index}🙂")
            } else {
                format!("final {index}")
            };
            assert_eq!(
                *row,
                json!({
                    "seq":seq, "seqStart":seq, "seqEnd":seq,
                    "sourceSeqRanges":[{"startSeq":seq,"endSeq":seq}], "collapsed":[],
                    "timestamp":opts["timestamp"], "turnId":"turn",
                    "providerMessageId":opts["providerMessageId"],
                    "item": {
                        "type":old["type"], "text":text, "metadata":{"ompStreamMessageId":"message"},
                        "messageId":old["messageId"], "clientMessageId":old["clientMessageId"]
                    }
                })
            );
        }
        assert_eq!(timeline.next_seq(), BLOCKS as i64 + 3);
        assert_eq!(timeline.reconcile_message(&event, None).unwrap(), None);
        assert_eq!(timeline.epoch(), epoch);
    }
    samples.sort_unstable();
    eprintln!(
        "OMP reconciliation, {BLOCKS} blocks: {samples:?} (median {:?})",
        samples[2]
    );
}

#[test]
fn omp_message_reconcile_marker_boundaries_and_adjacent_blocks() {
    for ty in ["reasoning", "assistant_message"] {
        let mut timeline = Timeline::new();
        timeline.append(item("one", ty, "a"), &options());
        timeline.append(item("two", ty, "b"), &options());
        timeline.append(item("two", ty, "c"), &options());
        timeline.append(json!({"type":ty,"text":"unmarked"}), &options());
        timeline.append(json!({"type":ty,"text":" tail"}), &options());
        assert_eq!(timeline.items().len(), 3);
        assert_eq!(timeline.items()[1]["text"], "bc");
        assert_eq!(timeline.items()[2]["text"], "unmarked tail");
        let event = authority("two", vec![item("two", ty, "B"), item("two", ty, "C")]);
        timeline.reconcile_message(&event, None).unwrap().unwrap();
        assert_eq!(timeline.items()[0]["text"], "a");
        assert_eq!(timeline.items()[1]["text"], "BC");
        assert_eq!(timeline.items()[2]["text"], "unmarked tail");
        assert!(timeline.reconcile_message(&event, None).unwrap().is_none());
    }
}

#[test]
fn omp_message_reconcile_reserves_same_kind_before_filling_leftover_slots() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    let user = json!({"type":"user_message","text":"question","clientMessageId":"question"});
    timeline.append(user.clone(), &options());
    for (index, ty) in [
        "reasoning",
        "assistant_message",
        "reasoning",
        "assistant_message",
        "reasoning",
    ]
    .into_iter()
    .enumerate()
    {
        let mut old = item("message", ty, "streamed");
        old["messageId"] = json!(format!("durable-{index}"));
        old["clientMessageId"] = json!(format!("client-{index}"));
        timeline.append(
            old,
            &json!({
                "turnId":"turn",
                "timestamp":format!("row-time-{index}"),
                "providerMessageId":format!("native-{index}")
            }),
        );
    }
    // Force the message and its preceding neighbor out of the resident tail.
    for index in 0..super::super::RESIDENT_ROWS {
        timeline.append(
            json!({"type":"user_message","text":format!("later {index}")}),
            &options(),
        );
    }
    timeline.persist(&path, "agent").unwrap();
    let mut loaded = Timeline::load(&path, "agent").unwrap();
    let before = loaded.all_rows().unwrap();

    // Two assistant slots change kind. The first of those slots precedes the
    // reasoning slot, but must not take the reasoning slot's same-kind source.
    let order = [1, 3, 2, 0, 4, 5];
    let corrected = order
        .map(|index| {
            let ty = if index == 0 {
                "reasoning"
            } else {
                "assistant_message"
            };
            let mut next = item("message", ty, "corrected");
            next["messageId"] = json!(format!("durable-{index}"));
            next
        })
        .into();
    let event = authority("message", corrected);
    for field in ["messageId", "clientMessageId"] {
        let mut conflict = event.clone();
        conflict["items"][2][field] = json!("not-the-durable-id");
        let previous_epoch = loaded.epoch().to_owned();
        let error = loaded
            .reconcile_message(&conflict, Some((&path, "agent")))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Authoritative message changes an existing durable identity"
        );
        assert_eq!(loaded.epoch(), previous_epoch);
        assert_eq!(loaded.all_rows().unwrap(), before);
        assert_eq!(
            Timeline::load(&path, "agent").unwrap().all_rows().unwrap(),
            before
        );
    }

    let epoch = loaded
        .reconcile_message(&event, Some((&path, "agent")))
        .unwrap()
        .unwrap();
    let after = loaded.all_rows().unwrap();
    assert_eq!(
        loaded.submitted_user_message("question").unwrap().unwrap()["item"],
        user
    );
    for (row, index) in after[1..=order.len()].iter().zip(order) {
        assert_eq!(row["item"]["messageId"], format!("durable-{index}"));
        assert_eq!(row["item"]["text"], "corrected");
        assert_eq!(row["turnId"], "turn");
        if index == 5 {
            assert_eq!(row["timestamp"], "row-time-0");
            assert!(row.get("providerMessageId").is_none());
            assert!(row["item"].get("clientMessageId").is_none());
        } else {
            assert_eq!(row["timestamp"], format!("row-time-{index}"));
            assert_eq!(row["providerMessageId"], format!("native-{index}"));
            assert_eq!(row["item"]["clientMessageId"], format!("client-{index}"));
        }
    }
    for (row, previous) in after[1 + order.len()..].iter().zip(&before[6..]) {
        assert_eq!(row["item"], previous["item"]);
    }
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(
        Timeline::load(&path, "agent").unwrap().all_rows().unwrap(),
        after
    );
    assert_eq!(
        loaded
            .reconcile_message(&event, Some((&path, "agent")))
            .unwrap(),
        None
    );
    assert_eq!(loaded.epoch(), epoch);
}

#[test]
fn omp_message_reconcile_rejects_wrong_turn_interleaving_and_invalid_items() {
    let mut timeline = Timeline::new();
    timeline.append(item("message", "assistant_message", "keep"), &options());
    let event = authority(
        "message",
        vec![item("message", "assistant_message", "replace")],
    );
    let before = page(&timeline);
    let mut wrong_turn = event.clone();
    wrong_turn["turnId"] = json!("other-turn");
    let mut wrong_marker = event.clone();
    wrong_marker["items"][0]["metadata"][MARKER] = json!("other");
    let mut wrong_type = event.clone();
    wrong_type["items"][0]["type"] = json!("user_message");
    let mut wrong_text = event.clone();
    wrong_text["items"][0]["text"] = Value::Null;
    let mut missing = event.clone();
    missing["messageId"] = json!("missing");
    missing["items"][0]["metadata"][MARKER] = json!("missing");
    for bad in [wrong_turn, wrong_marker, wrong_type, wrong_text, missing] {
        assert!(timeline.reconcile_message(&bad, None).is_err());
        assert_eq!(page(&timeline), before);
    }
    timeline.append(
        item("message", "reasoning", "other turn"),
        &json!({"turnId":"other-turn"}),
    );
    let before = page(&timeline);
    assert!(timeline.reconcile_message(&event, None).is_err());
    assert_eq!(page(&timeline), before);

    for middle in [
        json!({"type":"user_message","text":"unrelated"}),
        json!({"type":"tool_call","callId":"tool","status":"completed"}),
    ] {
        let mut timeline = Timeline::new();
        timeline.append(item("message", "assistant_message", "first"), &options());
        timeline.append(middle, &options());
        timeline.append(item("message", "reasoning", "second"), &options());
        let before = page(&timeline);
        assert!(timeline.reconcile_message(&event, None).is_err());
        assert_eq!(page(&timeline), before);
    }
    // Identity-collapsed tool updates may hide the interleaving in display order.
    let mut timeline = Timeline::new();
    timeline.append(
        json!({"type":"tool_call","callId":"tool","status":"running"}),
        &options(),
    );
    timeline.append(item("message", "assistant_message", "first"), &options());
    timeline.append(
        json!({"type":"tool_call","callId":"tool","status":"completed"}),
        &options(),
    );
    timeline.append(item("message", "reasoning", "second"), &options());
    let before = page(&timeline);
    assert!(timeline.reconcile_message(&event, None).is_err());
    assert_eq!(page(&timeline), before);
}

#[test]
fn omp_message_reconcile_persistence_failure_retains_checkpoint_and_retry_reloads() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    timeline.append(item("message", "assistant_message", "old text"), &options());
    timeline.persist(&path, "agent").unwrap();
    let before = page(&timeline);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute_batch("CREATE TRIGGER reject_replacement BEFORE DELETE ON timeline_rows BEGIN SELECT RAISE(ABORT, 'replacement refused'); END;").unwrap();
    let event = authority(
        "message",
        vec![item("message", "assistant_message", "final🙂")],
    );
    assert!(
        timeline
            .reconcile_message(&event, Some((&path, "agent")))
            .is_err()
    );
    assert_eq!(page(&timeline), before);
    assert_eq!(page(&Timeline::load(&path, "agent").unwrap()), before);
    connection
        .execute_batch("DROP TRIGGER reject_replacement")
        .unwrap();
    let epoch = timeline
        .reconcile_message(&event, Some((&path, "agent")))
        .unwrap()
        .unwrap();
    let mut loaded = Timeline::load(&path, "agent").unwrap();
    assert_eq!(page(&loaded), page(&timeline));
    assert_eq!(loaded.epoch(), epoch);
    assert!(
        loaded
            .reconcile_message(&event, Some((&path, "agent")))
            .unwrap()
            .is_none()
    );
    let stale = Timeline::fetch_saved(
        &path,
        "agent",
        &json!({"direction":"after","cursor":{"epoch":before["epoch"],"seq":1}}),
    )
    .unwrap();
    assert_eq!(stale["reset"], true);
    assert_eq!(stale["rows"][0]["item"]["text"], "final🙂");
    loaded
        .append_persisted(
            &path,
            "agent",
            item("next", "assistant_message", "next message"),
            &options(),
        )
        .unwrap();
    assert_eq!(Timeline::load(&path, "agent").unwrap().items().len(), 2);
}

#[test]
fn codex_moderation_redacts_only_owned_chunks_and_durable_preview() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("timeline.sqlite3");
    let mut timeline = Timeline::new();
    let answer = |text| json!({"type":"assistant_message","messageId":"answer","text":text});
    let sibling = json!({"type":"assistant_message","messageId":"another","text":"keep me"});
    let card = json!({"type":"tool_call","callId":"tool","name":"task","status":"running",
    "detail":{"type":"sub_agent","log":"keep before\nredact\nalso redact\nkeep after"},
    "metadata":{"subagentLog":[
        {"lines":1,"kind":"recorded"},
        {"lines":2,"kind":"assistant_message","child":"child","key":"answer"},
        {"lines":1,"kind":"assistant_message","child":"sibling","key":"answer"}
    ]}});
    timeline.append(answer("remove first chunk"), &options());
    timeline.append(sibling.clone(), &options());
    timeline.append(answer("remove second chunk"), &options());
    timeline.append(answer("different turn"), &json!({"turnId":"another-turn"}));
    timeline.append(card, &options());
    timeline.persist(&path, "agent").unwrap();
    let original_epoch = timeline.epoch().to_owned();
    let notice = json!({"type":"notification","messageId":"answer","level":"warning",
        "message":"Codex blocked this response.","metadata":{"codexModeration":true}});
    let redact = json!({"type":"timeline_reconcile","reason":"codex_moderation",
        "messageId":"answer","turnId":"turn","item":notice});
    timeline
        .reconcile_message(&redact, Some((&path, "agent")))
        .unwrap()
        .unwrap();
    let preview = json!({"type":"timeline_reconcile","reason":"codex_moderation","messageId":"answer",
        "previewSources":[{"child":"child","key":"answer","kind":"assistant_message"}]});
    let epoch = timeline
        .reconcile_message(&preview, Some((&path, "agent")))
        .unwrap()
        .unwrap();
    assert_ne!(epoch, original_epoch);
    let loaded = Timeline::load(&path, "agent").unwrap();
    let items = loaded.items();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0], notice);
    assert_eq!(items[1], sibling);
    assert_eq!(items[2]["text"], "different turn");
    assert_eq!(items[3]["detail"]["log"], "keep before\nkeep after");
    assert_eq!(
        items[3]["metadata"]["subagentLog"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(timeline.reconcile_message(&redact, None).unwrap().is_none());
    assert!(
        timeline
            .reconcile_message(&preview, None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn codex_moderation_replay_never_restores_withdrawn_text() {
    use crate::providers::api::HistoryCoverage;

    let mut served = Timeline::new();
    let blocked = json!({"type":"assistant_message","messageId":"answer","text":"withdrawn"});
    served.append(blocked.clone(), &options());
    let mut replay = Timeline::new();
    replay.append(
        json!({"type":"notification","messageId":"answer","level":"warning",
        "message":"Codex blocked this response.","metadata":{"codexModeration":true}}),
        &options(),
    );
    assert!(
        replay
            .reconcile_history(&served, HistoryCoverage::Complete, false)
            .unwrap()
    );
    assert_eq!(replay.items()[0]["type"], "notification");
    assert!(
        !served
            .reconcile_history(&replay, HistoryCoverage::Complete, false)
            .unwrap()
    );
}
