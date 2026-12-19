//! OMP sends `ask` forms and booldecks as a single RPC `form` dialog. Each card answers
//! that dialog with its data. OMP flags rules such as `required` and `pattern` without
//! enforcing them on submission, but still checks the shape and option values.

mod dom;
mod images;
mod parse;
#[cfg(test)]
mod tests;

use crate::providers::question_answers;
use parse::{Block, Kind};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

const HEADER_CHARS: usize = 24;

pub(super) fn submitted(response: &Value) -> Result<bool, String> {
    match response["behavior"].as_str() {
        Some("allow") => Ok(true),
        Some("deny" | "cancel") => Ok(false),
        _ => Err("Expected an allow or deny response to the OMP dialog".into()),
    }
}

/// Clients can send exact selections or, for older clients and the CLI, joined answer strings.
pub(super) struct CardAnswers<'a> {
    selections: Option<&'a Map<String, Value>>,
    answers: Option<&'a Map<String, Value>>,
}

pub(super) enum CardAnswer<'a> {
    Legacy(&'a str),
    Selection {
        options: &'a [Value],
        other: Option<&'a str>,
    },
}

impl<'a> CardAnswers<'a> {
    pub(super) fn new(response: &'a Value, known: impl Fn(&str) -> bool) -> Result<Self, String> {
        let input = object(response.get("updatedInput"), "updatedInput")?;
        let selections = object(
            input.and_then(|input| input.get("selections")),
            "selections",
        )?;
        let answers = object(input.and_then(|input| input.get("answers")), "answers")?;
        for (header, _) in selections.into_iter().chain(answers).flatten() {
            if !known(header) {
                return Err(format!("No question with header “{header}”"));
            }
        }
        Ok(Self {
            selections,
            answers,
        })
    }

    pub(super) fn get(&self, header: &str) -> Result<Option<CardAnswer<'a>>, String> {
        let invalid = || format!("Invalid answer for “{header}”");
        if let Some(selection) = self.selections.and_then(|entries| entries.get(header)) {
            let selection = selection.as_object().ok_or_else(invalid)?;
            let options: &[Value] = match selection.get("options") {
                Some(Value::Array(values)) if values.iter().all(Value::is_string) => values,
                None if selection.contains_key("other") => &[],
                _ => return Err(invalid()),
            };
            let other = selection
                .get("other")
                .map(|value| value.as_str().ok_or_else(invalid))
                .transpose()?;
            return Ok(Some(CardAnswer::Selection { options, other }));
        }
        self.answers
            .and_then(|entries| entries.get(header))
            .map(|answer| answer.as_str().map(CardAnswer::Legacy).ok_or_else(invalid))
            .transpose()
    }
}

impl<'a> CardAnswer<'a> {
    pub(super) fn text(self, header: &str) -> Result<&'a str, String> {
        match self {
            Self::Legacy(text) => Ok(text),
            Self::Selection { options: [], other } => Ok(other.unwrap_or("")),
            Self::Selection { .. } => Err(format!("“{header}” expects text, not options")),
        }
    }
}

fn object<'a>(
    value: Option<&'a Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>, String> {
    value
        .map(|value| {
            value
                .as_object()
                .ok_or_else(|| format!("“{key}” must be an object"))
        })
        .transpose()
}

fn nonblank(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

/// Whole-form dialogs carry enough information to decode each reply without
/// making assumptions about when individual tools start or finish.
pub(super) enum RpcForm {
    Fields { form: AskForm, web_form: bool },
    Deck(Deck),
}

pub(super) struct Deck {
    title: String,
    cards: Vec<parse::Card>,
    headers: Vec<String>,
}

impl Deck {
    fn new(mut form: parse::Form) -> Option<Self> {
        let mut names = BTreeSet::new();
        if form.fields.iter().any(|field| !field.name.is_empty())
            || form
                .cards
                .iter()
                .any(|card| card.name.is_empty() || !names.insert(&card.name))
        {
            return None;
        }
        let intro: Vec<_> = form
            .sections
            .iter()
            .flat_map(|section| {
                std::iter::once(section.title.as_str()).chain(section.blocks.iter().filter_map(
                    |block| match block {
                        Block::Text(text) | Block::Other(text) => Some(text.as_str()),
                        Block::Field(_) => None,
                    },
                ))
            })
            .filter(|text| !text.trim().is_empty())
            .collect();
        let title = intro
            .first()
            .copied()
            .unwrap_or(&form.cards.first()?.question)
            .to_owned();
        let mut headers = Vec::with_capacity(form.cards.len());
        for (i, card) in form.cards.iter_mut().enumerate() {
            headers.push(unique(&short(&card.question), &headers));
            if card.yes == card.no {
                card.no.push_str(" (2)");
            }
            let context = if i == 0 { intro.as_slice() } else { &[] };
            card.context = context
                .iter()
                .copied()
                .chain([card.question.as_str(), card.context.as_str()])
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        Some(Self {
            title,
            cards: form.cards,
            headers,
        })
    }

    fn request(&self, provider: &str, id: &str) -> Value {
        let questions: Vec<_> = self
            .cards
            .iter()
            .zip(&self.headers)
            .map(|(card, header)| {
                json!({"name":card.name,"header":header,"question":card.context,
                    "options":[{"label":card.yes},{"label":card.no}],
                    "multiSelect":false,"allowEmpty":true,"allowOther":false})
            })
            .collect();
        // A web view of the original <card> tags provides no answer controls.
        json!({"id":id,"provider":provider,"name":"OMP ask","kind":"question","title":self.title,
            "input":{"questions":questions},"metadata":{"ompAskForm":true,"formRulesAdvisory":true}})
    }

    fn data(&self, response: &Value) -> Result<Map<String, Value>, String> {
        if response.get("formData").is_some() {
            return Err("Answer the booldeck by selecting a side or skipping each card".into());
        }
        let answers =
            CardAnswers::new(response, |header| self.headers.iter().any(|h| h == header))?;
        let mut data = Map::new();
        for (card, header) in self.cards.iter().zip(&self.headers) {
            let invalid = || {
                format!(
                    "Choose “{}” or “{}” for “{}”",
                    card.yes, card.no, card.question
                )
            };
            let side = match answers.get(header)? {
                None => continue,
                Some(CardAnswer::Legacy(label)) if !label.trim().is_empty() => label,
                Some(CardAnswer::Legacy(_)) => continue,
                Some(CardAnswer::Selection { options, other })
                    if other.and_then(nonblank).is_none() =>
                {
                    match options {
                        [] => continue,
                        [Value::String(label)] => label,
                        _ => return Err(invalid()),
                    }
                }
                _ => return Err(invalid()),
            };
            let yes = if side == card.yes {
                true
            } else if side == card.no {
                false
            } else {
                return Err(invalid());
            };
            data.insert(card.name.clone(), json!(yes));
        }
        Ok(data)
    }
}

impl RpcForm {
    pub(super) fn new(
        html: &str,
        cwd: Option<&Path>,
        provider: &str,
        id: &str,
    ) -> Option<(Self, Value)> {
        let parsed = parse::parse(html);
        if !parsed.cards.is_empty() {
            let deck = Deck::new(parsed)?;
            let request = deck.request(provider, id);
            return Some((Self::Deck(deck), request));
        }
        let form = AskForm::from_parsed(parsed)?;
        let web_form = form.can_use_html();
        let request = form.request(web_form.then_some(html), cwd, provider, id);
        Some((Self::Fields { form, web_form }, request))
    }

    pub(super) fn submit(&self, response: &Value) -> Result<Value, String> {
        if !submitted(response)? {
            return Ok(json!({"cancelled":true}));
        }
        let data = match self {
            Self::Fields { form, web_form } => {
                if !*web_form && response.get("formData").is_some() {
                    return Err("Answer the form by question; some fields share a name".into());
                }
                form.data(response)
            }
            Self::Deck(deck) => deck.data(response),
        }?;
        Ok(json!({"data":data}))
    }
}

pub(super) struct AskForm {
    plans: Vec<Plan>,
    hidden: Vec<(String, String)>,
    title: String,
    trailing: Vec<String>,
}

/// One named field, as OMP will ask it.
struct Plan {
    /// The field's `name`, which OMP reports its answer under.
    name: String,
    title: String,
    header: String,
    question: String,
    kind: PlanKind,
}

enum PlanKind {
    Choice {
        multi: bool,
        /// Card labels of the enabled options.
        labels: Vec<String>,
        /// The enabled options' submitted values, in the order of `labels`.
        values: Vec<String>,
        disabled_values: Vec<String>,
        /// The form data holds an array: a checkbox group or multi-select of several options.
        array: bool,
        defaults: BTreeSet<usize>,
        other: bool,
    },
    Text {
        value: String,
        placeholder: String,
    },
}

/// What an `ask` form asked, for the tool's record, in document order: the form's title, and
/// the text of every field's question (the prose before it and its title), each followed by
/// its answer once OMP reports one (`{name, question, answer}` per field), then the prose
/// after the last field. `None` when the form has no named control.
pub(super) fn record(html: &str, answers: &[Value]) -> Option<(String, String)> {
    let answer = |entry: &Value| {
        entry["answer"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or("No selection")
            .to_owned()
    };
    let parsed = parse::parse(html);
    if !parsed.cards.is_empty() {
        let deck = Deck::new(parsed)?;
        let lines: Vec<_> = deck
            .cards
            .iter()
            .map(
                |card| match answers.iter().find(|entry| entry["name"] == card.name) {
                    Some(entry) => format!("{}\n{}", card.context, answer(entry)),
                    None => card.context.clone(),
                },
            )
            .collect();
        return Some((deck.title, lines.join("\n\n")));
    }
    let form = AskForm::from_parsed(parsed)?;
    let mut parts: Vec<String> = form
        .plans
        .iter()
        .map(
            |plan| match answers.iter().find(|a| a["name"] == plan.name.as_str()) {
                Some(entry) => format!("{}\n{}", plan.question, answer(entry)),
                None => plan.question.clone(),
            },
        )
        .collect();
    parts.extend(form.trailing.iter().cloned());
    // An answer OMP reports under a name this parse did not find is still part of the record.
    for entry in answers {
        if form
            .plans
            .iter()
            .any(|plan| entry["name"] == plan.name.as_str())
        {
            continue;
        }
        let question = [&entry["question"], &entry["name"]]
            .into_iter()
            .find_map(|v| v.as_str().filter(|text| !text.trim().is_empty()))
            .unwrap_or("Question");
        parts.push(format!("{question}\n{}", answer(entry)));
    }
    Some((form.title, parts.join("\n\n")))
}

impl AskForm {
    /// `None` when the form has no named control: OMP then returns without a dialog.
    fn from_parsed(form: parse::Form) -> Option<Self> {
        let titles = form.titles();
        let mut contexts: Vec<Vec<String>> = vec![Vec::new(); form.fields.len()];
        let mut pending: Vec<String> = Vec::new();
        for section in &form.sections {
            if !section.title.is_empty() {
                pending.push(section.title.clone());
            }
            for block in &section.blocks {
                match block {
                    Block::Text(text) | Block::Other(text) => {
                        if !text.trim().is_empty() {
                            pending.push(text.clone());
                        }
                    }
                    Block::Field(index) if !form.fields[*index].name.is_empty() => {
                        contexts[*index] = std::mem::take(&mut pending);
                    }
                    Block::Field(_) => {}
                }
            }
        }
        let mut headers: Vec<String> = Vec::new();
        let mut plans = Vec::new();
        for (index, field) in form.fields.iter().enumerate() {
            if field.name.is_empty() {
                continue;
            }
            let title = titles[index].clone();
            let mut lines: Vec<&str> = contexts[index]
                .iter()
                .map(String::as_str)
                .filter(|line| parse::collapse(line) != title)
                .collect();
            lines.push(&title);
            let header = unique(
                &short(if title.is_empty() {
                    &field.name
                } else {
                    &title
                }),
                &headers,
            );
            headers.push(header.clone());
            let kind = match &field.kind {
                Kind::Choice {
                    multi,
                    other,
                    options,
                    ..
                } => {
                    let mut labels: Vec<String> = Vec::new();
                    let mut values: Vec<String> = Vec::new();
                    let mut defaults = BTreeSet::new();
                    for option in options.iter().filter(|o| !o.disabled) {
                        let label = parse::collapse(&option.label);
                        let label = if label.is_empty() {
                            option.value.clone()
                        } else {
                            label
                        };
                        if option.checked {
                            defaults.insert(labels.len());
                        }
                        labels.push(unique(&label, &labels));
                        values.push(option.value.clone());
                    }
                    PlanKind::Choice {
                        multi: *multi,
                        other: *other,
                        labels,
                        values,
                        disabled_values: options
                            .iter()
                            .filter(|option| option.disabled)
                            .map(|option| option.value.clone())
                            .collect(),
                        array: *multi && options.len() > 1,
                        defaults,
                    }
                }
                Kind::Text { value, placeholder } => PlanKind::Text {
                    value: value.clone(),
                    placeholder: placeholder.clone(),
                },
            };
            plans.push(Plan {
                name: field.name.clone(),
                question: lines.join("\n\n"),
                title,
                header,
                kind,
            });
        }
        let first = plans.first()?;
        let title = form
            .sections
            .iter()
            .map(|s| s.title.as_str())
            .find(|t| !t.is_empty())
            .unwrap_or(&first.title)
            .to_owned();
        Some(Self {
            plans,
            hidden: form.hidden,
            title,
            trailing: pending,
        })
    }

    fn can_use_html(&self) -> bool {
        // FormData flattens same-name values. Repeated text fields have an unambiguous last
        // value, but separate choice fields cannot tell which control contributed a value.
        let mut names = HashMap::new();
        self.plans.iter().all(|plan| {
            let choice = matches!(&plan.kind, PlanKind::Choice { .. });
            names
                .insert(plan.name.as_str(), choice)
                .is_none_or(|previous| !previous && !choice)
        })
    }

    fn request(&self, html: Option<&str>, cwd: Option<&Path>, provider: &str, id: &str) -> Value {
        let last = self.plans.len() - 1;
        let questions: Vec<Value> = self
            .plans
            .iter()
            .enumerate()
            .map(|(index, plan)| {
                let mut text = plan.question.clone();
                if index == last && !self.trailing.is_empty() {
                    text = format!("{text}\n\n{}", self.trailing.join("\n\n"));
                }
                match &plan.kind {
                    PlanKind::Choice {
                        multi,
                        labels,
                        defaults,
                        other,
                        ..
                    } => {
                        let options: Vec<Value> = labels
                            .iter()
                            .enumerate()
                            .map(|(i, label)| {
                                if defaults.contains(&i) {
                                    json!({"label":label,"default":true})
                                } else {
                                    json!({"label":label})
                                }
                            })
                            .collect();
                        json!({"question":text,"header":plan.header,"name":plan.name,"options":options,"multiSelect":multi,"allowOther":other,"allowEmpty":true})
                    }
                    PlanKind::Text { value, placeholder } => {
                        let mut q = json!({"question":text,"header":plan.header,"name":plan.name,"options":[],"multiSelect":false,"allowEmpty":true});
                        if !placeholder.is_empty() {
                            q["placeholder"] = json!(placeholder);
                        }
                        if !value.is_empty() {
                            q["defaultText"] = json!(value);
                        }
                        q
                    }
                }
            })
            .collect();
        let mut request = json!({"id":id,"provider":provider,"name":"OMP ask","kind":"question","title":self.title,
            "input":{"questions":questions},"metadata":{"ompAskForm":true,"formRulesAdvisory":true}});
        if let Some(html) = html {
            // A client elsewhere cannot read the agent's files: images named by path go inline.
            let inlined = cwd.map(|cwd| images::inline(html, cwd));
            request["input"]["html"] = json!(inlined.as_deref().unwrap_or(html));
        }
        request
    }

    fn data(&self, response: &Value) -> Result<Map<String, Value>, String> {
        let mut data = Map::new();
        if let Some(form) = object(response.get("formData"), "formData")? {
            let values = object(form.get("values"), "formData.values")?
                .ok_or_else(|| "Missing formData.values".to_owned())?;
            let other = object(form.get("other"), "formData.other")?;
            if let Some(other) = other {
                for name in other.keys() {
                    if !self.plans.iter().any(|plan| plan.name == *name) {
                        return Err(format!("No form field with name “{name}”"));
                    }
                }
            }
            for plan in &self.plans {
                let mut entries = match values.get(&plan.name) {
                    None => Vec::new(),
                    Some(Value::Array(values)) => values
                        .iter()
                        .map(Value::as_str)
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| format!("“{}” must carry text values", plan.title))?,
                    _ => return Err(format!("“{}” must carry text values", plan.title)),
                };
                // The web view uses FormData, which includes hidden inputs. OMP already
                // supplies their values itself; an echo is not a checked option or typed text.
                for (_, hidden) in self.hidden.iter().filter(|(name, _)| *name == plan.name) {
                    if let Some(index) = entries.iter().position(|value| *value == hidden.as_str())
                    {
                        entries.remove(index);
                    }
                }
                let custom = other
                    .and_then(|map| map.get(&plan.name))
                    .map(|value| {
                        value
                            .as_str()
                            .ok_or_else(|| format!("Invalid Other answer for “{}”", plan.title))
                    })
                    .transpose()?
                    .and_then(nonblank);
                if let Some(value) = plan.html_answer(&entries, custom)? {
                    data.insert(plan.name.clone(), value);
                }
            }
        } else {
            let answers = CardAnswers::new(response, |header| {
                self.plans.iter().any(|plan| plan.header == header)
            })?;
            for plan in &self.plans {
                if let Some(value) = plan.card_answer(answers.get(&plan.header)?)? {
                    data.insert(plan.name.clone(), value);
                }
            }
        }
        Ok(data)
    }
}

impl Plan {
    fn html_answer(&self, entries: &[&str], custom: Option<&str>) -> Result<Option<Value>, String> {
        match &self.kind {
            PlanKind::Text { .. } => {
                if custom.is_some() {
                    return Err(format!("“{}” expects text, not a choice", self.title));
                }
                Ok(Some(json!(entries.last().copied().unwrap_or(""))))
            }
            PlanKind::Choice { values, array, .. } => {
                if !*array && entries.len() > 1 {
                    return Err(self.single_choice_error());
                }
                self.choice_value(&self.picks(entries.iter().copied(), values)?, custom, false)
            }
        }
    }

    fn card_answer(&self, answer: Option<CardAnswer<'_>>) -> Result<Option<Value>, String> {
        match &self.kind {
            PlanKind::Text { value, .. } => Ok(Some(json!(match answer {
                Some(answer) => answer.text(&self.title)?,
                None => value.as_str(),
            }))),
            PlanKind::Choice {
                multi,
                labels,
                defaults,
                ..
            } => match answer {
                None => self.choice_value(defaults, None, true),
                Some(CardAnswer::Selection { options, other }) => {
                    let picks =
                        self.picks(options.iter().map(|label| label.as_str().unwrap()), labels)?;
                    if picks.len() != options.len() {
                        return Err(format!("“{}” selected the same option twice", self.title));
                    }
                    self.choice_value(&picks, other.and_then(nonblank), false)
                }
                Some(CardAnswer::Legacy(text)) => {
                    if *multi {
                        let refs: Vec<_> = labels.iter().map(String::as_str).collect();
                        let answer = question_answers::split(text, &refs);
                        let picks =
                            self.picks(answer.options.iter().map(String::as_str), labels)?;
                        self.choice_value(&picks, answer.other.as_deref(), false)
                    } else if let Some(index) = labels.iter().position(|label| label == text) {
                        self.choice_value(&BTreeSet::from([index]), None, false)
                    } else {
                        self.choice_value(&BTreeSet::new(), nonblank(text), false)
                    }
                }
            },
        }
    }

    fn choice_value(
        &self,
        picks: &BTreeSet<usize>,
        custom: Option<&str>,
        use_defaults: bool,
    ) -> Result<Option<Value>, String> {
        let PlanKind::Choice {
            values,
            disabled_values,
            array,
            other,
            ..
        } = &self.kind
        else {
            unreachable!("only choice fields have option indices")
        };
        if !*array && !use_defaults && (picks.len() > 1 || (!picks.is_empty() && custom.is_some()))
        {
            return Err(self.single_choice_error());
        }
        if let Some(text) = custom
            && (!*other
                || (!values.iter().any(|value| value == text)
                    && disabled_values.iter().any(|value| value == text)))
        {
            return Err(self.unknown_option(text));
        }
        let mut chosen = picks.iter().map(|&i| values[i].as_str());
        if !*array {
            return Ok(custom.or_else(|| chosen.next()).map(|s| json!(s)));
        }
        // Distinct options may share a value. OMP accepts each value only once.
        let mut entries = Vec::new();
        for entry in chosen.chain(custom) {
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        Ok(Some(json!(entries)))
    }

    fn single_choice_error(&self) -> String {
        format!("“{}” accepts only one choice", self.title)
    }

    fn picks<'a>(
        &self,
        entries: impl Iterator<Item = &'a str>,
        options: &[String],
    ) -> Result<BTreeSet<usize>, String> {
        entries
            .map(|entry| {
                options
                    .iter()
                    .position(|o| o == entry)
                    .ok_or_else(|| self.unknown_option(entry))
            })
            .collect()
    }

    fn unknown_option(&self, option: &str) -> String {
        format!("“{}” has no option “{option}”", self.title)
    }
}

fn unique(base: &str, taken: &[String]) -> String {
    let mut candidate = base.to_owned();
    let mut n = 2;
    while taken.contains(&candidate) {
        candidate = format!("{base} ({n})");
        n += 1;
    }
    candidate
}

fn short(text: &str) -> String {
    if text.chars().count() <= HEADER_CHARS {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(HEADER_CHARS - 1).collect();
    out.push('…');
    out
}
