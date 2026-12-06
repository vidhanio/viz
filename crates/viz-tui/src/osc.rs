use base64::{Engine as _, engine::general_purpose::STANDARD};

const OSC: &str = "\x1b]";

#[must_use]
pub fn title(text: &str) -> String {
    format!("{OSC}0;{}\x07", sanitize(text))
}

#[must_use]
pub fn notify(text: &str) -> String {
    format!("{OSC}9;{}\x07", sanitize(text))
}

#[must_use]
pub fn clipboard(text: &str) -> String {
    format!("{OSC}52;c;{}\x07", STANDARD.encode(text))
}

fn sanitize(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}
