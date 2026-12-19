use super::super::{Mapper, tool_item};
use serde_json::{Value, json};

/// The option of `question` whose label contains `needle`.
fn option(card: &Value, question: usize, needle: &str) -> String {
    card["input"]["questions"][question]["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["label"].as_str())
        .find(|label| label.contains(needle))
        .unwrap_or_else(|| panic!("no option containing {needle:?}"))
        .to_owned()
}

fn header(card: &Value, question: usize) -> String {
    card["input"]["questions"][question]["header"]
        .as_str()
        .unwrap()
        .to_owned()
}

const CLEANUP: &str = r#"<form><p>현재 여유 공간은 <strong>3.1GiB</strong>입니다.</p><fieldset><legend>Passession Wine 범위</legend><label><input type="radio" name="wine" value="all" checked> <code>~/.cache/passession-wine</code> 전체 약 15GiB</label><label><input type="radio" name="wine" value="target"> 빌드 결과 <code>target</code>만</label></fieldset><fieldset><legend>추가 정리 항목</legend><label><input type="checkbox" name="items" value="codex_old" checked> Codex 구버전</label><label><input type="checkbox" name="items" value="pkg_caches" checked> 캐시: <code>~/.npm/_npx</code>, <code>~/.cache/zig</code></label><label><input type="checkbox" name="items" value="old_daemon" checked> 과거 데몬 기록</label><label><input type="checkbox" name="items" value="review" checked> 리뷰 산출물</label><label><input type="checkbox" name="items" value="latest_backup"> 최신 롤백 백업</label></fieldset><p>예상 확보량: 약 27GiB.</p></form>"#;

#[test]
fn form_card_unchecks_defaults_that_the_user_cleared() {
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, CLEANUP);
    let reply = mapper
        .permission_response("form-1", &cleanup_selection(&card))
        .unwrap();
    assert_eq!(
        reply,
        json!({"type":"extension_ui_response","id":"form-1","data":{"wine":"target","items":["latest_backup"]}})
    );
    assert!(mapper.pending_permissions().is_empty());
    assert!(mapper.drain_responses().is_empty());
    assert!(
        mapper
            .permission_response("form-1", &cleanup_selection(&card))
            .is_err()
    );

    let items = &card["input"]["questions"][1];
    assert_eq!(items["multiSelect"], true);
    assert_eq!(items["allowOther"], true);
    let defaults: Vec<bool> = items["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["default"] == true)
        .collect();
    assert_eq!(defaults, [true, true, true, true, false]);
    assert!(
        card["input"]["questions"][0]["question"]
            .as_str()
            .unwrap()
            .starts_with("현재 여유 공간은 3.1GiB입니다.")
    );
    assert!(
        items["question"]
            .as_str()
            .unwrap()
            .ends_with("예상 확보량: 약 27GiB.")
    );
}

fn cleanup_selection(card: &Value) -> Value {
    json!({"behavior":"allow","updatedInput":{"selections":{
        header(card, 0): {"options":[option(card, 0, "빌드 결과")]},
        header(card, 1): {"options":[option(card, 1, "최신 롤백")]}
    }}})
}

#[test]
fn untouched_form_keeps_its_defaults_but_explicitly_empty_choices_do_not() {
    let mut mapper = Mapper::new("omp", "omp");
    form_card(&mut mapper, CLEANUP);
    let reply = mapper
        .permission_response(
            "form-1",
            &json!({"behavior":"allow","updatedInput":{"answers":{}}}),
        )
        .unwrap();
    assert_eq!(
        reply["data"],
        json!({"wine":"all","items":["codex_old","pkg_caches","old_daemon","review"]})
    );

    let card = form_card(&mut mapper, CLEANUP);
    let reply = mapper
        .permission_response(
            "form-1",
            &json!({"behavior":"allow","updatedInput":{"selections":{
                header(&card, 0): {"options":[]},
                header(&card, 1): {"options":[]}
            }}}),
        )
        .unwrap();
    assert_eq!(reply["data"], json!({"items":[]}));
}

#[test]
fn ui_updates_preserve_the_form_before_during_and_after_submission() {
    for method in ["setStatus", "setWidget", "setTitle", "setEditorText"] {
        let mut mapper = Mapper::new("omp", "omp");
        let update = json!({"type":"extension_ui_request","id":"ui-update","method":method,
            "statusKey":"form-test","statusText":"Status while asking",
            "widgetKey":"form-test","widgetLines":["Widget while asking"]});
        mapper.map(&update);
        let card = form_card(&mut mapper, CLEANUP);
        mapper.map(&update);
        assert_eq!(mapper.pending_permissions(), vec![card.clone()]);
        let reply = mapper
            .permission_response("form-1", &cleanup_selection(&card))
            .unwrap();
        assert_eq!(
            reply["data"],
            json!({"wine":"target","items":["latest_backup"]}),
            "{method}"
        );
        mapper.map(&update);
        assert!(mapper.pending_permissions().is_empty());
        assert!(mapper.drain_responses().is_empty());
    }
}

const JOINED: &str = r#"<form>
        <fieldset><legend>Store</legend>
          <label><input type="radio" name="store" value="sqlite" checked> SQLite: one file, no service</label>
          <label><input type="radio" name="store" value="redis"> Redis</label></fieldset>
        <fieldset><legend>Extras</legend>
          <label><input type="checkbox" name="extras" value="ab"> A, B</label>
          <label><input type="checkbox" name="extras" value="c" checked> C</label></fieldset>
        <label>Days <input type="number" name="days" value="30"></label>
    </form>"#;

fn joined_answer(card: &Value) -> Value {
    json!({"behavior":"allow","updatedInput":{"answers":{
        header(card, 0): "Postgres, managed",
        header(card, 1): "A, B, extra, text",
        header(card, 2): "45"
    }}})
}

#[test]
fn joined_answers_keep_comma_labels_custom_text_and_numeric_values() {
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, JOINED);
    let reply = mapper
        .permission_response("form-1", &joined_answer(&card))
        .unwrap();
    // The RPC host accepts numeric fields as strings and coerces them itself.
    assert_eq!(
        reply["data"],
        json!({"store":"Postgres, managed","extras":["ab","extra, text"],"days":"45"})
    );
    assert_eq!(card["input"]["questions"][2]["defaultText"], "30");
}

#[test]
fn aborted_omp_turn_withdraws_dialogs_even_without_a_cancel_frame() {
    let mut mapper = Mapper::new("omp", "omp");
    mapper.begin_turn("interrupted");
    form_card(&mut mapper, CLEANUP);
    let events = mapper.map(&json!({"type":"agent_end","isTerminal":true,
        "messages":[{"role":"assistant","stopReason":"aborted"}]}));
    assert_eq!(events.last().unwrap()["type"], "turn_canceled");
    assert!(!mapper.has_pending_permissions());
    assert!(
        mapper
            .permission_response("form-1", &json!({"behavior":"allow"}))
            .is_err()
    );
    mapper.begin_turn("next");
    let mut dialog = form_dialog("<form><textarea name='notes'></textarea></form>");
    dialog["id"] = json!("form-1");
    mapper.map(&dialog);
    let reply = mapper
        .permission_response("form-1", &json!({"behavior":"allow"}))
        .unwrap();
    assert_eq!(reply["data"], json!({"notes":""}));
}

#[test]
fn agent_cancel_withdraws_only_its_form_card() {
    let mut mapper = Mapper::new("omp", "omp");
    form_card(&mut mapper, CLEANUP);
    let mut second = form_dialog("<form><textarea name='notes'></textarea></form>");
    second["id"] = json!("form-2");
    mapper.map(&second);
    let events = mapper.map(
        &json!({"type":"extension_ui_request","id":"c1","method":"cancel","targetId":"form-1"}),
    );
    assert_eq!(events[0]["type"], "permission_resolved");
    assert_eq!(events[0]["requestId"], "form-1");
    assert!(
        mapper
            .permission_response("form-1", &json!({"behavior":"allow"}))
            .is_err()
    );
    assert_eq!(mapper.pending_permissions()[0]["id"], "form-2");
    let reply = mapper
        .permission_response("form-2", &json!({"behavior":"allow"}))
        .unwrap();
    assert_eq!(
        reply,
        json!({"type":"extension_ui_response","id":"form-2","data":{"notes":""}})
    );
    assert!(mapper.pending_permissions().is_empty());
    assert!(mapper.drain_responses().is_empty());
}

/// OMP's `requestRpcFormDialog` sends the whole form as one dialog.
fn form_dialog(html: &str) -> Value {
    json!({"type":"extension_ui_request","id":"form-1","method":"form","html":html,"timeout":300000})
}

/// The card PSESS shows for OMP's `form` dialog.
fn form_card(mapper: &mut Mapper, html: &str) -> Value {
    let events = mapper.map(&form_dialog(html));
    let card = events
        .iter()
        .find(|e| e["type"] == "permission_requested")
        .map(|e| e["request"].clone())
        .expect("the form dialog shows a card");
    assert_eq!(card["metadata"]["ompAskForm"], true);
    assert_eq!(mapper.pending_permissions(), vec![card.clone()]);
    card
}

#[test]
fn omp_booldeck_answers_are_explicit_booleans_and_skips_are_absent() {
    const HTML: &str = r#"<form><h2>Review changes</h2><booldeck yes="Keep" no="Drop">
        <card name="refactor"><p>Include the refactor?</p><p>No behavior change.</p></card>
        <card name="docs" no="Later"><p>Include the docs?</p></card>
        <card name="fixture"><img src="preview.png" alt="Include the fixture?"></card>
        </booldeck></form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, HTML);
    let questions = card["input"]["questions"].as_array().unwrap();
    assert_eq!(questions.len(), 3);
    assert!(card["input"]["html"].is_null());
    assert_eq!(questions[0]["name"], "refactor");
    assert_eq!(
        questions[0]["question"],
        "Review changes\n\nInclude the refactor?\n\nNo behavior change."
    );
    assert_eq!(
        questions[1]["options"],
        json!([{"label":"Keep"},{"label":"Later"}])
    );
    assert_eq!(questions[2]["header"], "Include the fixture?");
    assert!(questions.iter().all(|q| {
        q["allowEmpty"] == true
            && q["options"]
                .as_array()
                .unwrap()
                .iter()
                .all(|option| option["default"].is_null())
    }));
    for options in [
        json!(["Unexpected"]),
        json!([true]),
        json!(["Keep", "Drop"]),
    ] {
        let invalid = json!({"behavior":"allow","updatedInput":{
            "selections":{header(&card, 0):{"options":options}}
        }});
        assert!(mapper.permission_response("form-1", &invalid).is_err());
        assert_eq!(mapper.pending_permissions(), vec![card.clone()]);
    }
    let answer = json!({"behavior":"allow","updatedInput":{"selections":{
        header(&card, 0): {"options":["Keep"]},
        header(&card, 1): {"options":["Later"]},
        header(&card, 2): {"options":[]}
    }}});
    assert_eq!(
        mapper.permission_response("form-1", &answer).unwrap(),
        json!({"type":"extension_ui_response","id":"form-1","data":{"refactor":true,"docs":false}})
    );
    form_card(&mut mapper, HTML);
    assert_eq!(
        mapper
            .permission_response("form-1", &json!({"behavior":"deny"}))
            .unwrap(),
        json!({"type":"extension_ui_response","id":"form-1","cancelled":true})
    );
    let (_, record) = super::record(HTML, &[json!({"name":"refactor","answer":"Keep"})]).unwrap();
    assert!(record.contains("No behavior change.\nKeep"));
}

#[test]
fn omp_form_dialogs_keep_their_ids_across_parallel_tool_events() {
    let mut mapper = Mapper::new("omp", "omp");
    let first = "<form><label>Team<input name='team'></label></form>";
    let second = "<form><label>Project<input name='project'></label></form>";
    for (id, html) in [("ask-1", first), ("ask-2", second)] {
        mapper.map(&json!({"type":"tool_execution_start","toolCallId":id,"toolName":"ask","args":{"html":html}}));
    }
    mapper.map(&form_dialog(first));
    mapper.map(&json!({"type":"extension_ui_request","method":"select","id":"approval",
        "title":"Allow tool: bash\nCommand: printf hello","options":["Approve","Approve bash for this session","Deny"]}));
    let mut next = form_dialog(second);
    next["id"] = json!("form-2");
    mapper.map(&next);
    assert_eq!(mapper.pending_permissions().len(), 3);
    assert_eq!(
        mapper
            .permission_response(
                "form-1",
                &json!({"behavior":"allow","updatedInput":{"answers":{"Team":"Platform"}}})
            )
            .unwrap(),
        json!({"type":"extension_ui_response","id":"form-1","data":{"team":"Platform"}})
    );
    mapper.map(
        &json!({"type":"tool_execution_end","toolCallId":"ask-1","toolName":"ask",
        "result":{"content":[],"details":{"answers":[]}},"isError":false}),
    );
    assert_eq!(
        mapper
            .permission_response(
                "form-2",
                &json!({"behavior":"allow","updatedInput":{"answers":{"Project":"Passession"}}})
            )
            .unwrap(),
        json!({"type":"extension_ui_response","id":"form-2","data":{"project":"Passession"}})
    );
    assert_eq!(
        mapper
            .permission_response("approval", &json!({"behavior":"deny"}))
            .unwrap(),
        json!({"type":"extension_ui_response","id":"approval","value":"Deny"})
    );
    assert!(mapper.pending_permissions().is_empty());
}

#[test]
fn omp_malformed_forms_are_cancelled_without_guessing_answers() {
    for html in [
        "<form><p>No controls</p></form>",
        "<form><booldeck><card>Missing name?</card></booldeck></form>",
        "<form><booldeck><card name='dup'>First?</card><card name='dup'>Second?</card></booldeck></form>",
        "<form><input name='extra'><booldeck><card name='first'>First?</card></booldeck></form>",
    ] {
        let mut mapper = Mapper::new("omp", "omp");
        assert!(mapper.map(&form_dialog(html)).is_empty());
        assert_eq!(
            mapper.drain_responses(),
            vec![json!({"type":"extension_ui_response","id":"form-1","cancelled":true})]
        );
    }
}

#[test]
fn omp_legacy_question_arguments_still_arrive_as_one_native_form() {
    // Both supported tags' recoverAskHtml rebuilds `questions` as HTML; RPC never replays
    // its choice rows as a sequence of select/editor dialogs.
    let args = json!({"questions":[{"id":"pick","question":"Pick","multi":true,
        "options":[{"label":"A, B","description":"local"},{"label":"C"}],"recommended":0}]});
    const HTML: &str = r#"<form><fieldset><legend>Pick</legend><label><input type="checkbox" name="pick" value="A, B" checked> A, B — local</label><label><input type="checkbox" name="pick" value="C"> C</label></fieldset></form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    mapper.map(
        &json!({"type":"message_end","message":{"role":"assistant","content":[
            {"type":"toolCall","id":"ask-1","name":"ask","arguments":args}
        ]}}),
    );
    let card = form_card(&mut mapper, HTML);
    mapper.map(
        &json!({"type":"tool_execution_start","toolCallId":"ask-1","toolName":"ask","args":args}),
    );
    assert_eq!(
        card["input"]["questions"][0]["options"][0],
        json!({"label":"A, B — local","default":true})
    );
    // An extension's ordinary select can independently use the same title and labels.
    let events = mapper.map(&json!({"type":"extension_ui_request","id":"select-1",
        "method":"select","title":"Pick","options":["A, B","Other (type your own)"]}));
    assert_eq!(events[0]["request"]["name"], "OMP select");
    assert_eq!(mapper.permission_response("select-1",
        &json!({"behavior":"allow","updatedInput":{"answers":{"Response":"Other (type your own)"}}})).unwrap(),
        json!({"type":"extension_ui_response","id":"select-1","value":"Other (type your own)"}));
    let reply = mapper.permission_response("form-1", &json!({"behavior":"allow",
        "updatedInput":{"selections":{"Pick":{"options":["A, B — local","C"],"other":"my choice"}}}})).unwrap();
    assert_eq!(
        reply,
        json!({"type":"extension_ui_response","id":"form-1","data":{"pick":["A, B","C","my choice"]}})
    );
    assert!(mapper.drain_responses().is_empty());
}

#[test]
fn form_dialog_data_follows_html_form_submission() {
    const HTML: &str = r#"<form>
        <label><input type="checkbox" name="agree" value="yes"> I agree</label>
        <label><input type="checkbox" name="lone"> Lone</label>
        <label>Size <select name="size"><option value="s">Small</option><option value="l" selected>Large</option></select></label>
        <fieldset><legend>Tags</legend>
          <label><input type="checkbox" name="tags" value="x" checked disabled> Locked</label>
          <label><input type="checkbox" name="tags" value="y"> Y</label></fieldset>
        <label>Who <input type="text" name="who" required></label>
    </form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, HTML);
    let id = card["id"].as_str().unwrap();
    let response = |who: &str| {
        let selections = json!({
            header(&card, 0): {"options":["I agree"]},
            header(&card, 1): {"options":[]},
            header(&card, 3): {"options":["Y"]}
        });
        json!({"behavior":"allow","updatedInput":{"answers":{header(&card, 4): who},"selections":selections}})
    };
    let reply = mapper.permission_response(id, &response("")).unwrap();
    // The unchecked lone checkbox submits nothing; the disabled option never submits.
    assert_eq!(
        reply["data"],
        json!({"agree":"yes","size":"l","tags":["y"],"who":""})
    );

    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, HTML);
    let reply = mapper
        .permission_response(
            card["id"].as_str().unwrap(),
            &json!({"behavior":"deny","message":"Dismissed by user"}),
        )
        .unwrap();
    assert_eq!(
        reply,
        json!({"type":"extension_ui_response","id":"form-1","cancelled":true})
    );
}

/// The answer of a client that showed the form's HTML: every submitted value by name, and the
/// text of the Other answer it added to a choice.
fn html_answer(values: Value, other: Value) -> Value {
    json!({"behavior":"allow","formData":{"values":values,"other":other}})
}

#[test]
fn html_form_data_answers_the_form_dialog() {
    const HTML: &str = r#"<form>
        <label><input type="checkbox" name="agree" value="yes"> I agree</label>
        <label>Size <select name="size"><option value="s">Small</option><option value="l" selected>Large</option></select></label>
        <fieldset><legend>Tags</legend>
          <label><input type="checkbox" name="tags" value="x" checked disabled> Locked</label>
          <label><input type="checkbox" name="tags" value="y"> Y</label>
          <label><input type="checkbox" name="tags" value="z"> Z</label></fieldset>
        <label>Who <input type="text" name="who" required></label>
    </form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, HTML);
    assert_eq!(
        card["input"]["html"], HTML,
        "the card carries the form as sent"
    );
    let names: Vec<&str> = card["input"]["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["agree", "size", "tags", "who"]);
    let id = card["id"].as_str().unwrap();

    for unknown in [
        html_answer(json!({"size":["xl"]}), json!({})),
        html_answer(json!({"tags":["x"]}), json!({})),
        html_answer(json!({}), json!({"size":"Custom"})),
    ] {
        assert!(mapper.permission_response(id, &unknown).is_err());
    }
    assert_eq!(
        mapper.pending_permissions().len(),
        1,
        "a refused answer keeps the card"
    );

    let answer = html_answer(
        json!({"agree":["yes"],"size":["s"],"tags":["z","y"],"who":["Kim"]}),
        json!({"tags":"  w  "}),
    );
    let reply = mapper.permission_response(id, &answer).unwrap();
    assert_eq!(
        reply["data"],
        json!({"agree":"yes","size":"s","tags":["y","z","w"],"who":"Kim"})
    );
    assert!(mapper.pending_permissions().is_empty());
}

#[test]
fn html_form_data_accepts_radio_other_and_omits_cleared_defaults() {
    let mut mapper = Mapper::new("omp", "omp");
    form_card(&mut mapper, CLEANUP);
    let reply = mapper
        .permission_response(
            "form-1",
            &html_answer(json!({"items":[]}), json!({"wine":"Only logs"})),
        )
        .unwrap();
    assert_eq!(reply["data"], json!({"wine":"Only logs","items":[]}));

    form_card(&mut mapper, CLEANUP);
    let reply = mapper
        .permission_response("form-1", &html_answer(json!({}), json!({})))
        .unwrap();
    assert_eq!(reply["data"], json!({"items":[]}));
}

#[test]
fn omp_html_form_ignores_hidden_echoes_not_actual_answers() {
    const HTML: &str = r#"<form>
        <input type="hidden" name="mode" value="read">
        <label><input type="radio" name="mode" value="read"> Read</label>
        <label><input type="radio" name="mode" value="write"> Write</label>
        <input type="hidden" name="tags" value="none">
        <label><input type="checkbox" name="tags" value="a"> A</label>
        <label><input type="checkbox" name="tags" value="b"> B</label>
        <input type="hidden" name="notes" value="placeholder">
        <textarea name="notes"></textarea>
    </form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    for (values, expected) in [
        (
            json!({"mode":["read"],"tags":["none"],"notes":["placeholder","  lines\n\n"]}),
            json!({"tags":[],"notes":"  lines\n\n"}),
        ),
        (
            json!({"mode":["read","read"],"tags":["none","b"],"notes":["placeholder",""]}),
            json!({"mode":"read","tags":["b"],"notes":""}),
        ),
        (
            json!({"mode":["read","write"],"tags":["none","a","b"],"notes":["placeholder","text"]}),
            json!({"mode":"write","tags":["a","b"],"notes":"text"}),
        ),
    ] {
        form_card(&mut mapper, HTML);
        let reply = mapper
            .permission_response("form-1", &html_answer(values, json!({})))
            .unwrap();
        assert_eq!(reply["data"], expected);
    }
}

#[test]
fn omp_forms_with_same_name_choices_accept_answers_by_question() {
    const HTML: &str = r#"<form>
        <label>Custom mode <input name="mode"></label>
        <fieldset><legend>Preset</legend>
        <label><input type="radio" name="mode" value="read"> Read</label>
        <label><input type="radio" name="mode" value="write"> Write</label>
        <label><input type="radio" name="mode" value="prompt"> Other preset</label>
        </fieldset>
    </form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    for (options, expected) in [(json!([]), "  custom mode"), (json!(["Write"]), "write")] {
        let card = form_card(&mut mapper, HTML);
        assert!(card["input"].get("html").is_none());
        let ambiguous = html_answer(json!({"mode":["  custom mode","write"]}), json!({}));
        assert!(mapper.permission_response("form-1", &ambiguous).is_err());
        let reply = mapper
            .permission_response(
                "form-1",
                &json!({"behavior":"allow",
                    "updatedInput":{"selections":{
                        header(&card, 0):{"options":[],"other":"  custom mode"},
                        header(&card, 1):{"options":options}
                    }}
                }),
            )
            .unwrap();
        assert_eq!(reply["data"], json!({"mode":expected}));
    }
}

#[test]
fn omp_textarea_defaults_keep_intentional_blank_lines() {
    let mut mapper = Mapper::new("omp", "omp");
    form_card(
        &mut mapper,
        "<form><textarea name='notes'>\n\n  indent\n</textarea></form>",
    );
    let reply = mapper
        .permission_response("form-1", &json!({"behavior":"allow"}))
        .unwrap();
    assert_eq!(reply["data"], json!({"notes":"\n  indent\n"}));
}

#[test]
fn omp_forms_refuse_bad_value_shapes_and_allow_a_corrected_reply() {
    const HTML: &str = r#"<form>
        <fieldset><legend>Mode</legend>
        <label><input type="radio" name="mode" value="read" checked> Read</label>
        <label><input type="radio" name="mode" value="write"> Write</label>
        <label><input type="radio" name="mode" value="admin" disabled> Admin</label>
        </fieldset>
        <label>Notes <textarea name="notes">Default</textarea></label>
    </form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, HTML);
    for wrong in [
        json!({"behavior":"invalid"}),
        json!({"behavior":"allow","formData":null}),
        html_answer(json!({"mode":"write"}), json!({})),
        html_answer(json!({"mode":[false]}), json!({})),
        html_answer(json!({"notes":[42]}), json!({})),
        html_answer(json!({"mode":["read","write"]}), json!({})),
        html_answer(json!({"mode":["read"]}), json!({"mode":"custom"})),
        html_answer(json!({}), json!({"mode":"admin"})),
        json!({"behavior":"allow","updatedInput":{"answers":{"Unknown":"Write"}}}),
        json!({"behavior":"allow","updatedInput":{"answers":{"Mode":true}}}),
        json!({"behavior":"allow","updatedInput":{"selections":{"Mode":{"options":5}}}}),
        json!({"behavior":"allow","updatedInput":{"selections":{"Mode":{"options":["Read","Write"]}}}}),
        json!({"behavior":"allow","updatedInput":{"selections":{"Mode":{"options":["Read"],"other":"custom"}}}}),
        json!({"behavior":"allow","updatedInput":{"selections":{"Notes":{"options":["stray"]}}}}),
    ] {
        assert!(
            mapper.permission_response("form-1", &wrong).is_err(),
            "{wrong}"
        );
        assert_eq!(mapper.pending_permissions(), vec![card.clone()]);
        assert!(mapper.drain_responses().is_empty());
    }
    let reply = mapper
        .permission_response("form-1", &json!({"behavior":"allow","updatedInput":{
            "selections":{"Mode":{"options":["Write"]},"Notes":{"options":[],"other":"  indent\n\n"}}
        }}))
        .unwrap();
    assert_eq!(
        reply["data"],
        json!({"mode":"write","notes":"  indent\n\n"})
    );
}

#[test]
fn omp_search_select_round_trips_each_rpc_page_and_query_by_its_own_id() {
    let mut mapper = Mapper::new("omp", "omp");
    let select = |id: &str, options: &[&str]| {
        json!({"type":"extension_ui_request","method":"select","id":id,
            "title":"Open pull requests","options":options})
    };
    let pick = |label: &str| json!({"behavior":"allow","updatedInput":{"selections":{"Response":{"options":[label]}}}});
    let search = "Search open pull requests…";
    mapper.map(&select("first", &["#1", "Load more…", search]));
    assert!(mapper.permission_response("first", &pick("#2")).is_err());
    assert_eq!(
        mapper
            .permission_response("first", &pick("Load more…"))
            .unwrap(),
        json!({"type":"extension_ui_response","id":"first","value":"Load more…"})
    );
    assert!(mapper.pending_permissions().is_empty());

    mapper.map(&select("more", &["#1", "#2", search]));
    assert!(mapper.permission_response("first", &pick("#1")).is_err());
    assert_eq!(
        mapper.permission_response("more", &pick(search)).unwrap(),
        json!({"type":"extension_ui_response","id":"more","value":search})
    );
    mapper
        .map(&json!({"type":"extension_ui_request","method":"input","id":"query","title":search}));
    assert_eq!(
        mapper
            .permission_response(
                "query",
                &json!({"behavior":"allow",
            "updatedInput":{"selections":{"Response":{"other":" #42 "}}}})
            )
            .unwrap(),
        json!({"type":"extension_ui_response","id":"query","value":" #42 "})
    );
    let label = "  #42, Fix spacing  ";
    mapper.map(&select("filtered", &[label, search]));
    assert_eq!(
        mapper
            .permission_response("filtered", &pick(label))
            .unwrap(),
        json!({"type":"extension_ui_response","id":"filtered","value":label})
    );
    mapper.map(&select("cancel", &[search]));
    assert_eq!(
        mapper
            .permission_response("cancel", &json!({"behavior":"deny"}))
            .unwrap(),
        json!({"type":"extension_ui_response","id":"cancel","cancelled":true})
    );
    assert!(mapper.drain_responses().is_empty());
}

#[test]
fn omp_search_select_preserves_positional_hints_but_only_accepts_one_label() {
    let mut mapper = Mapper::new("omp", "omp");
    let events = mapper.map(
        &json!({"type":"extension_ui_request","method":"select","id":"choices",
        "title":"Pick","options":["First","Second","Done selecting"],
        "optionDetails":[{},{"description":"Second description"},{}],
        "initialIndex":1,"selectionMarker":"checkbox","checkedIndices":[0,1],"markableCount":2}),
    );
    let request = &events[0]["request"];
    assert_eq!(request["metadata"]["initialIndex"], 1);
    assert_eq!(request["metadata"]["selectionMarker"], "checkbox");
    assert_eq!(request["metadata"]["checkedIndices"], json!([0, 1]));
    assert_eq!(request["metadata"]["markableCount"], 2);
    let question = &request["input"]["questions"][0];
    assert_eq!(question["multiSelect"], false);
    assert_eq!(
        question["options"][1],
        json!({"label":"Second","description":"Second description"})
    );
    let answer = |options: Value| json!({"behavior":"allow","updatedInput":{"selections":{"Response":{"options":options}}}});
    assert!(
        mapper
            .permission_response("choices", &answer(json!(["First", "Second"])))
            .is_err()
    );
    assert_eq!(
        mapper
            .permission_response("choices", &answer(json!(["Second"])))
            .unwrap(),
        json!({"type":"extension_ui_response","id":"choices","value":"Second"})
    );
}

#[test]
fn omp_extension_dialog_retries_do_not_consume_parallel_requests() {
    let mut mapper = Mapper::new("omp", "omp");
    form_card(&mut mapper, CLEANUP);
    for request in [
        json!({"id":"select","method":"select","title":"Select","options":["A, B","C"]}),
        json!({"id":"confirm","method":"confirm","title":"Confirm","message":"Yes or no"}),
        json!({"id":"editor","method":"editor","title":"Edit","prefill":"Delete this"}),
        json!({"id":"input","method":"input","title":"Add a comment","placeholder":"Optional"}),
    ] {
        let mut request = request;
        request["type"] = json!("extension_ui_request");
        mapper.map(&request);
    }
    let pending = mapper.pending_permissions();
    assert_eq!(pending.len(), 5);
    for (id, invalid) in [
        ("select", json!({"behavior":"allow"})),
        (
            "select",
            json!({"behavior":"allow","updatedInput":{"answers":{"Other header":"C"}}}),
        ),
        (
            "select",
            json!({"behavior":"allow","updatedInput":{"answers":{"Response":"Not an option"}}}),
        ),
        (
            "confirm",
            json!({"behavior":"allow","updatedInput":{"answers":{"Response":"Maybe"}}}),
        ),
        (
            "editor",
            json!({"behavior":"allow","updatedInput":{"answers":{"Response":false}}}),
        ),
    ] {
        assert!(mapper.permission_response(id, &invalid).is_err());
        assert_eq!(mapper.pending_permissions(), pending);
    }
    for (id, response, expected) in [
        (
            "confirm",
            json!({"behavior":"allow","updatedInput":{"selections":{"Response":{"options":["No"]}}}}),
            json!({"type":"extension_ui_response","id":"confirm","confirmed":false}),
        ),
        (
            "editor",
            json!({"behavior":"allow","updatedInput":{"selections":{"Response":{"options":[]}}}}),
            json!({"type":"extension_ui_response","id":"editor","value":""}),
        ),
        (
            "select",
            json!({"behavior":"allow","updatedInput":{"answers":{"Response":"A, B"}}}),
            json!({"type":"extension_ui_response","id":"select","value":"A, B"}),
        ),
        (
            "input",
            json!({"behavior":"deny","updatedInput":{"answers":{"Response":"unsent draft"}}}),
            json!({"type":"extension_ui_response","id":"input","cancelled":true}),
        ),
    ] {
        assert_eq!(mapper.permission_response(id, &response).unwrap(), expected);
    }
    assert_eq!(mapper.pending_permissions(), vec![pending[0].clone()]);
    let reply = mapper
        .permission_response("form-1", &cleanup_selection(&pending[0]))
        .unwrap();
    assert_eq!(
        reply["data"],
        json!({"wine":"target","items":["latest_backup"]})
    );
    assert!(mapper.pending_permissions().is_empty());
}

#[test]
fn omp_secret_extension_input_is_cancelled_without_exposing_its_prompt() {
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, CLEANUP);
    let events = mapper.map(&json!({"type":"extension_ui_request","id":"secret","method":"input",
        "title":"Private title","placeholder":"Private hint","prefill":"Private value","secret":true}));
    assert_eq!(
        events[0]["item"],
        json!({"type":"notification","level":"warning",
        "message":"Passession cannot collect this secret. Enter it in standalone OMP."})
    );
    assert_eq!(mapper.pending_permissions(), vec![card]);
    assert_eq!(
        mapper.drain_responses(),
        vec![json!({"type":"extension_ui_response","id":"secret","cancelled":true})]
    );
    let oauth = mapper.map(
        &json!({"type":"extension_ui_request","id":"oauth","method":"input",
        "title":"Paste the redirect URL","secret":false}),
    );
    assert_eq!(oauth[0]["type"], "permission_requested");
    let reply = mapper
        .permission_response(
            "oauth",
            &json!({"behavior":"allow","updatedInput":{
                "answers":{"Response":"http://127.0.0.1/callback?code=example"}
            }}),
        )
        .unwrap();
    assert_eq!(
        reply,
        json!({"type":"extension_ui_response","id":"oauth",
        "value":"http://127.0.0.1/callback?code=example"})
    );
}

#[test]
fn form_images_named_by_path_reach_the_card_inline() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("chart.png"), b"png").unwrap();
    const HTML: &str = r#"<form><img src="chart.png"><label><input type="radio" name="a" value="x" checked> X</label></form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    mapper.set_cwd(dir.path().to_str().unwrap());
    let card = form_card(&mut mapper, HTML);
    assert!(
        card["input"]["html"]
            .as_str()
            .unwrap()
            .contains(r#"<img src="data:image/png;base64,cG5n">"#)
    );
    let reply = mapper
        .permission_response(
            card["id"].as_str().unwrap(),
            &html_answer(json!({"a":["x"]}), json!({})),
        )
        .unwrap();
    assert_eq!(reply["data"], json!({"a":"x"}));
}

#[test]
fn dismissed_form_cancels_the_ask() {
    let mut mapper = Mapper::new("omp", "omp");
    form_card(&mut mapper, CLEANUP);
    let reply = mapper
        .permission_response(
            "form-1",
            &json!({"behavior":"deny","message":"Dismissed by user"}),
        )
        .unwrap();
    assert_eq!(
        reply,
        json!({"type":"extension_ui_response","id":"form-1","cancelled":true})
    );
    assert!(mapper.pending_permissions().is_empty());
}

#[test]
fn invalid_answer_keeps_the_card_pending() {
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, CLEANUP);
    let wrong = json!({"behavior":"allow","updatedInput":{"selections":{header(&card, 1): {"options":["No such item"]}}}});
    assert!(mapper.permission_response("form-1", &wrong).is_err());
    assert_eq!(mapper.pending_permissions(), vec![card.clone()]);
    assert!(mapper.drain_responses().is_empty());
    assert_eq!(
        mapper
            .permission_response("form-1", &cleanup_selection(&card))
            .unwrap()["data"]["wine"],
        "target"
    );
}

const ADVISORY: &str = "<form><fieldset><legend>Channel</legend>\
    <label><input type='radio' name='channel' value='stable' required> Stable</label>\
    <label><input type='radio' name='channel' value='beta'> Beta</label></fieldset>\
    <label>Release name <input type='text' name='name' required pattern='[a-z]+'></label>\
    <label>Rollout hours <input type='number' name='hours' value='36' max='48'></label></form>";

#[test]
fn form_rules_are_advisory_from_the_first_dialog() {
    for (answer, expected) in [
        (
            json!({"behavior":"allow","updatedInput":{"answers":{}}}),
            json!({"name":"","hours":"36"}),
        ),
        (
            html_answer(json!({"name":["UPPER 7"],"hours":["72"]}), json!({})),
            json!({"name":"UPPER 7","hours":"72"}),
        ),
    ] {
        let mut mapper = Mapper::new("omp", "omp");
        let card = form_card(&mut mapper, ADVISORY);
        assert_eq!(card["metadata"]["formRulesAdvisory"], true);
        assert!(
            card["input"]["questions"]
                .as_array()
                .unwrap()
                .iter()
                .all(|q| q["allowEmpty"] == true)
        );
        assert_eq!(
            mapper.permission_response("form-1", &answer).unwrap(),
            json!({"type":"extension_ui_response","id":"form-1","data":expected})
        );
        assert!(mapper.pending_permissions().is_empty());
    }
}

#[test]
fn parser_follows_omp_label_and_option_rules() {
    const HTML: &str = r#"<form>
        <p>Intro text.</p>
        <label for="n">Display name</label><input id="n" name="display_name">
        <input name="email_address" type="email" placeholder="a@b">
        <input name="aria" aria-label="By aria">
        <fieldset><legend>Size</legend>
          <select name="size"><option disabled>Pick</option><option value="s">Small</option><option>Large</option></select>
        </fieldset>
        <p>Choose colours</p>
        <label><input type="checkbox" name="colour" value="r"> Red</label>
        <label><input type="checkbox" name="colour" value="r2"> Red</label>
        <label><input type="checkbox" name="colour" value="o"> Other colour</label>
        <table><tr><th>Item</th><th>Qty</th></tr><tr><td>Apples</td><td><input name="qty" type="number"></td></tr></table>
        <textarea name="notes">
line</textarea>
        <label><input type="checkbox" name="agree"> I agree</label>
        <input type="hidden" name="secret" value="x"><button>Send</button>
    </form>"#;
    let mut mapper = Mapper::new("omp", "omp");
    let card = form_card(&mut mapper, HTML);
    let questions = card["input"]["questions"].as_array().unwrap();
    let headers: Vec<_> = questions
        .iter()
        .map(|q| q["header"].as_str().unwrap())
        .collect();
    assert_eq!(
        headers,
        [
            "Display name",
            "email address",
            "By aria",
            "Size",
            "Choose colours",
            "Qty",
            "notes",
            "I agree"
        ]
    );
    assert_eq!(questions[0]["question"], "Intro text.\n\nDisplay name");
    assert_eq!(questions[1]["placeholder"], "a@b");
    assert_eq!(questions[6]["defaultText"], "line");
    assert_eq!(questions[3]["allowOther"], false);
    assert_eq!(
        questions[3]["options"],
        json!([{"label":"Small","default":true},{"label":"Large"}])
    );
    assert_eq!(questions[4]["allowOther"], false);
    assert_eq!(
        questions[4]["options"],
        json!([{"label":"Red"},{"label":"Red (2)"},{"label":"Other colour"}])
    );
}

#[test]
fn completed_form_lists_each_answer() {
    let item = tool_item(
        &Mapper::new("omp", "omp"),
        "ask-1",
        "ask",
        &json!({"html":"<form></form>"}),
        "completed",
        &json!({"content":[{"type":"text","text":"done"}],"details":{"answers":[
            {"name":"store","question":"Store","answer":"Redis"},
            {"name":"notes","question":"Notes","answer":""}
        ]}}),
        &Value::Null,
    );
    assert_eq!(
        item["detail"]["text"],
        "Store\nRedis\n\nNotes\nNo selection"
    );
}

#[test]
fn record_shows_what_was_asked_with_or_without_an_answer() {
    const STORE: &str = r#"<form><p>Sessions are lost on restart.</p><fieldset><legend>Session store</legend><label><input type="radio" name="store" value="sqlite"> SQLite</label><label><input type="radio" name="store" value="redis"> Redis</label></fieldset><label>Notes <input type="text" name="notes"></label><p>Applies after a restart.</p></form>"#;
    const CANCELLED: &str = "Ask tool was cancelled by the user";
    let text = |args: Value, status: &str, result: Value| {
        let error = if status == "failed" {
            json!(CANCELLED)
        } else {
            Value::Null
        };
        let item = tool_item(
            &Mapper::new("omp", "omp"),
            "ask-1",
            "ask",
            &args,
            status,
            &result,
            &error,
        );
        assert_eq!(item["error"], error);
        (
            item["detail"]["label"].as_str().unwrap().to_owned(),
            item["detail"]["text"].as_str().unwrap().to_owned(),
        )
    };
    let cancelled = json!({"content":[{"type":"text","text":CANCELLED}],"details":{}});
    let asked = "Sessions are lost on restart.\n\nSession store";

    let form = json!({"html":STORE});
    let answered = json!({"content":[{"type":"text","text":"User answers:\n{}"}],
        "details":{"answers":[
            {"name":"store","question":"Session store","answer":"Redis"},
            {"name":"notes","question":"Notes","answer":""}]}});
    assert_eq!(
        text(form.clone(), "completed", answered),
        (
            "Session store".into(),
            format!("{asked}\nRedis\n\nNotes\nNo selection\n\nApplies after a restart.")
        )
    );
    // The pending and the cancelled record show the question; the cancellation is the error.
    for (status, result) in [("running", Value::Null), ("failed", cancelled.clone())] {
        assert_eq!(
            text(form.clone(), status, result),
            (
                "Session store".into(),
                format!("{asked}\n\nNotes\n\nApplies after a restart.")
            ),
            "{status}"
        );
    }

    let questions = json!({"questions":[
        {"id":"a","question":"Which store?","options":[{"label":"SQLite"},{"label":"Redis"}]},
        {"id":"b","question":"Which region?","options":[{"label":"Seoul"}]}]});
    assert_eq!(
        text(questions.clone(), "failed", cancelled),
        (
            "Which store?".into(),
            "Which store?\n\nWhich region?".into()
        )
    );
    let results = json!({"content":[{"type":"text","text":"User answers"}],"details":{"results":[
        {"id":"a","question":"Which store?","selectedOptions":["Redis"]},
        {"id":"b","question":"Which region?","selectedOptions":[],"customInput":"Tokyo"}]}});
    assert_eq!(
        text(questions, "completed", results).1,
        "Which store?\nRedis\n\nWhich region?\nTokyo"
    );
}

#[test]
fn omp_option_notes_preserve_multiline_text_without_turning_comments_into_choices() {
    let result = json!({"details":{
        "answers":[{"name":"store","question":"Storage","answer":"SQLite"}],
        "notes":[
            {"name":"store","question":"Storage","option":"SQLite","text":"Local\n  only","value":"sql"},
            {"name":"store","question":"Storage","option":"Redis","text":"Later","unchosen":true}
        ]
    }});
    for html in [
        r#"<form><label>Storage<select name="store"><option value="sql">SQLite</option><option>Redis</option></select></label></form>"#,
        "<form></form>",
    ] {
        let item = tool_item(
            &Mapper::new("omp", "omp"),
            "ask",
            "ask",
            &json!({"html":html}),
            "completed",
            &result,
            &Value::Null,
        );
        let text = item["detail"]["text"].as_str().unwrap();
        assert!(text.starts_with("Storage\nSQLite\n\n"));
        assert!(text.contains("Storage · SQLite\nLocal\n  only"));
        assert!(text.ends_with("Storage · Redis (not selected)\nLater"));
    }
}

/// Exercise native forms end to end against an installed OMP and its configured model.
#[test]
#[ignore = "drives the installed omp and its configured model"]
fn installed_omp_accepts_psess_answers() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    type FormCase = (&'static str, fn(&Value) -> Value, Value);
    let cases: [FormCase; 3] = [
        (
            CLEANUP,
            cleanup_selection,
            json!([
                {"name":"wine","question":"Passession Wine 범위","answer":"빌드 결과 target만"},
                {"name":"items","question":"추가 정리 항목","answer":"최신 롤백 백업"}
            ]),
        ),
        (
            JOINED,
            joined_answer,
            json!([
                {"name":"store","question":"Store","answer":"Other: Postgres, managed"},
                {"name":"extras","question":"Extras","answer":"A, B, Other: extra, text"},
                {"name":"days","question":"Days","answer":"45"}
            ]),
        ),
        (
            ADVISORY,
            |_| json!({"behavior":"allow"}),
            json!([
                {"name":"channel","question":"Channel","answer":""},
                {"name":"name","question":"Release name","answer":""},
                {"name":"hours","question":"Rollout hours","answer":"36"}
            ]),
        ),
    ];
    for (html, response, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new("omp")
            .args(["--mode", "rpc-ui", "--no-session", "--tools", "ask"])
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("omp on PATH");
        let pid = child.id();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(300));
            let _ = Command::new("kill").arg(pid.to_string()).status();
        });
        let mut stdin = child.stdin.take().unwrap();
        let prompt = format!(
            "Call the `ask` tool exactly once. Pass the HTML below as the `html` argument, verbatim, without changing a single character. After the tool returns, reply with only OK.\n\n{html}"
        );
        writeln!(
            stdin,
            "{}",
            json!({"id":"live","type":"prompt","message":prompt})
        )
        .unwrap();
        let mut mapper = Mapper::new("omp", "omp");
        let mut answers = None;
        let mut shown = false;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let Ok(frame) = serde_json::from_str::<Value>(&line.unwrap()) else {
                continue;
            };
            if frame["type"] == "tool_execution_start" && frame["toolName"] == "ask" {
                assert_eq!(frame["args"]["html"], html, "the model changed the form");
            }
            if frame["type"] == "tool_execution_end" && frame["toolName"] == "ask" {
                answers = Some(frame["result"]["details"]["answers"].clone());
                break;
            }
            for event in mapper.map(&frame) {
                if event["type"] != "permission_requested" {
                    continue;
                }
                let card = &event["request"];
                assert!(!shown, "OMP presented a second dialog for one ask");
                shown = true;
                assert_eq!(frame["method"], "form");
                assert_eq!(card["metadata"]["formRulesAdvisory"], true);
                let reply = mapper
                    .permission_response(card["id"].as_str().unwrap(), &response(card))
                    .unwrap();
                writeln!(stdin, "{reply}").unwrap();
            }
            assert!(mapper.drain_responses().is_empty());
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(shown, "OMP did not present a form");
        assert_eq!(answers.expect("omp finished the ask"), expected);
    }
}
