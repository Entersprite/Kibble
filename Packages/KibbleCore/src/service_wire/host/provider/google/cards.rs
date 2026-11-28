pub(super) mod actions;
mod text;

use super::web_url::https_avatar;
use crate::pblite::{Fields, Value as Pb};
use serde_json::{Value, json};
use std::{string::String, vec::Vec};

const WIDGET_DATA: &[usize] = &[1, 2, 3, 4, 5, 9, 10, 11, 12, 13, 14, 16, 17];

pub(super) fn messages(message: &Fields<'_, '_>) -> Vec<Value> {
    message
        .repeated(15)
        .into_iter()
        .filter_map(|attachment| {
            let mut card = display(&attachment.nested(7)?);
            let actions: Vec<_> = actions::allowed(&attachment)
                .into_iter()
                .filter_map(actions::Action::view)
                .collect();
            if !actions.is_empty() {
                card["actions"] = json!(actions);
            }
            Some(card)
        })
        .collect()
}

pub(super) fn display(card: &Fields<'_, '_>) -> Value {
    let mut sections: Vec<_> = card.repeated(2).iter().filter_map(section).collect();
    let mut footer = Vec::new();
    if let Some(fixed) = card.nested(5) {
        footer.extend(fixed.repeated(1).iter().filter_map(link_button));
        footer.extend(
            [2, 3]
                .into_iter()
                .filter_map(|field| text_button(&fixed.nested(field)?)),
        );
    }
    footer.extend(card.repeated(3).into_iter().filter_map(|action| {
        Some(json!({"label":action.text(1).unwrap_or_default(),"url":link(&action.nested(2)?)?}))
    }));
    if !footer.is_empty() {
        sections.push(json!({"widgets":[{"type":"buttons","buttons":footer}]}));
    }
    let mut result = json!({"sections":sections});
    if let Some(header) = card.nested(1).and_then(|header| {
        let mut value = json!({"title":text::rich(&header.nested(1)?)?});
        optional(
            &mut value,
            "subtitle",
            header.nested(2).as_ref().and_then(text::rich),
        );
        optional(
            &mut value,
            "imageURL",
            header.text(4).and_then(https_avatar),
        );
        if header.integer(3) == Some(2) {
            value["circularImage"] = json!(true);
        }
        Some(value)
    }) {
        result["header"] = header;
    }
    result
}

fn section(section: &Fields<'_, '_>) -> Option<Value> {
    let header = section.nested(5).as_ref().and_then(text::rich);
    let mut widgets = Vec::new();
    for widget in section.repeated(2) {
        if let Some(data) = widget
            .oneof(WIDGET_DATA)
            .and_then(|(kind, value)| data_widget(kind, &value))
        {
            widgets.push(data);
        }
        let buttons: Vec<_> = widget.repeated(8).iter().filter_map(link_button).collect();
        if !buttons.is_empty() {
            widgets.push(json!({"type":"buttons","buttons":buttons}));
        }
    }
    if header.is_none() && widgets.is_empty() {
        return None;
    }
    let mut result = json!({"widgets":widgets});
    optional(&mut result, "header", header);
    Some(result)
}

fn data_widget(kind: usize, value: &Fields<'_, '_>) -> Option<Value> {
    match kind {
        3 => Some(json!({"type":"text","text":text::rich(&value.nested(1)?)?})),
        4 | 5 | 13 => {
            let mut decorated =
                json!({"content":text::rich(&value.nested(if kind == 13 { 3 } else { 2 })?)?});
            match kind {
                4 => optional(
                    &mut decorated,
                    "top",
                    value.nested(1).as_ref().and_then(text::rich),
                ),
                5 => optional(
                    &mut decorated,
                    "iconURL",
                    value.text(1).and_then(https_avatar),
                ),
                _ => {
                    optional(
                        &mut decorated,
                        "top",
                        value.nested(2).as_ref().and_then(text::rich),
                    );
                    optional(
                        &mut decorated,
                        "bottom",
                        value.nested(4).as_ref().and_then(text::rich),
                    );
                    let icon = value.text(1).and_then(https_avatar).or_else(|| {
                        value
                            .nested(11)
                            .and_then(|icon| icon.text(1))
                            .and_then(https_avatar)
                    });
                    optional(&mut decorated, "iconURL", icon);
                    let button = value
                        .oneof(&[6, 7, 12])
                        .filter(|(field, _)| *field == 6)
                        .and_then(|(_, button)| link_button(&button));
                    optional(&mut decorated, "button", button);
                }
            }
            optional(
                &mut decorated,
                "link",
                value
                    .nested(if kind == 13 { 5 } else { 3 })
                    .as_ref()
                    .and_then(link),
            );
            Some(json!({"type":"decorated","decorated":decorated}))
        }
        9 => {
            let mut image = json!({"url":https_avatar(value.text(1)?)?});
            let ratio = value
                .values(3)
                .rev()
                .find_map(decimal)
                .filter(|value| value.is_finite() && *value > 0.0);
            optional(&mut image, "aspectRatio", ratio);
            optional(
                &mut image,
                "altText",
                value.text(4).filter(|alt| !alt.is_empty()),
            );
            optional(&mut image, "link", value.nested(2).as_ref().and_then(link));
            Some(json!({"type":"image","image":image}))
        }
        16 => Some(json!({"type":"divider"})),
        _ => None,
    }
}

fn decimal(value: &Pb<'_>) -> Option<f64> {
    match value {
        Pb::Number(raw) => serde_json::from_slice(raw).ok(),
        _ => value
            .text()
            .and_then(|value| value.parse().ok())
            .or_else(|| value.number().map(|value| value as f64)),
    }
}

fn optional<T: Into<Value>>(value: &mut Value, field: &str, input: Option<T>) {
    if let Some(input) = input {
        value[field] = input.into();
    }
}

fn link_button(button: &Fields<'_, '_>) -> Option<Value> {
    let (field, text) = button.oneof(&[1, 2])?;
    if field == 1 { text_button(&text) } else { None }
}

fn text_button(button: &Fields<'_, '_>) -> Option<Value> {
    if button.boolean(4) == Some(true) {
        return None;
    }
    Some(json!({"label":text::plain(&button.nested(1)?)?,"url":link(&button.nested(2)?)?}))
}

fn link(click: &Fields<'_, '_>) -> Option<String> {
    if click
        .oneof(&[2, 5, 7, 8])
        .is_some_and(|(kind, _)| kind != 5)
    {
        return None;
    }
    target(click.text(1).or_else(|| click.nested(5)?.text(1))?)
}

pub(super) fn target(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once(':')?;
    if scheme.eq_ignore_ascii_case("https") {
        return https_avatar(raw);
    }
    if scheme.eq_ignore_ascii_case("http") {
        return https_avatar(&std::format!("https:{rest}"))
            .map(|url| url.replacen("https:", "http:", 1));
    }
    if scheme.eq_ignore_ascii_case("mailto")
        && !rest.is_empty()
        && !rest.chars().any(char::is_control)
    {
        return Some(raw.into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_projection_keeps_semantic_content_and_only_form_free_actions() {
        let button = json!([[{"1":["Finish"],"2":[null,["complete"]]}]]);
        let runs = json!([
            [["Strong", [1, 2, 5]]],
            [null, ["javascript:alert(0)", "Unsafe label"]]
        ]);
        let paragraph = json!([{"3":[[null,runs]]}]);
        let media = json!([{"8":[button.clone()],"9":["https://images.example/chart.png",null,1.5,"Metrics"]}]);
        let card = json!([{
            "1":[["<b>Release</b><br>ready &amp; tested"],null,2,"https://images.example/header.png"],
            "2":[[null,[paragraph,media,[{"16":[]}]]]],
            "3":[["Docs",["https://example.invalid/docs"]]]
        }]);
        let message = json!([{"15":[[{"5":["bot",1],"7":card}]]}]);
        let bytes = serde_json::to_vec(&message).unwrap();
        let decoded = Pb::parse(&bytes).unwrap();
        let fields = Fields::new(&decoded);
        let cards = messages(&fields);
        let card = &cards[0];
        assert_eq!(
            card["header"]["title"]["runs"][0]["text"],
            "Release\nready & tested"
        );
        assert_eq!(card["header"]["circularImage"], true);
        let widgets = &card["sections"][0]["widgets"];
        assert_eq!(
            widgets[0]["text"]["runs"][0],
            json!({"text":"\nStrong","bold":true,"italic":true})
        );
        assert_eq!(
            widgets[0]["text"]["runs"][1],
            json!({"text":"Unsafe label"})
        );
        assert_eq!(widgets[1]["image"]["aspectRatio"], 1.5);
        assert_eq!(widgets[2]["type"], "divider");
        assert_eq!(
            card["sections"][1]["widgets"][0]["buttons"][0]["label"],
            "Docs"
        );
        assert_eq!(card["actions"][0]["label"], "Finish");
        let token = card["actions"][0]["id"].as_str().unwrap();
        assert!(actions::find(&fields, token).is_some());

        let form_widget = json!([{"8":[button],"11":[]}]);
        let form_card = json!([{"2":[[null,[form_widget]]]}]);
        let requires_form = json!([{"15":[[{"5":["bot",1],"7":form_card}]]}]);
        let bytes = serde_json::to_vec(&requires_form).unwrap();
        let decoded = Pb::parse(&bytes).unwrap();
        let fields = Fields::new(&decoded);
        assert!(messages(&fields)[0].get("actions").is_none());
        assert!(actions::find(&fields, token).is_none());
    }
}
