//! Prompt reference joins and append round-trips through the public API.

use proptest::prelude::*;
use viz_protocol::{Prompt, PromptRef};

/// A prompt of plain words and references to files.
fn prompt() -> impl Strategy<Value = Prompt> {
    let piece = prop_oneof!["[a-z \n]{0,8}".prop_map(Err), "[a-z]{1,4}".prop_map(Ok),];
    proptest::collection::vec(piece, 0..6).prop_map(|pieces| {
        let mut prompt = Prompt::default();
        for piece in pieces {
            match piece {
                Err(text) => prompt.text.push_str(&text),
                Ok(name) => {
                    let target = PromptRef::File {
                        path: name.clone(),
                        directory: false,
                    };
                    let link = prompt.reference(&name, target);
                    prompt.text.push_str(&link);
                }
            }
        }
        prompt
    })
}

/// A fence left open by the first prompt would hide the second one's
/// reference, so the two do not join.
#[test]
fn an_open_fence_refuses_to_join() {
    let first = Prompt::new("```\nfn main() {}");
    let mut second = Prompt::new("see ");
    let link = second.reference(
        "a.rs",
        PromptRef::File {
            path: "a.rs".into(),
            directory: false,
        },
    );
    second.text.push_str(&link);
    assert_eq!(first.joined(&second), None);
    let closed = Prompt::new("```\nfn main() {}\n```");
    assert!(closed.joined(&second).is_some());
}

proptest! {
    /// Whatever was appended to a prompt is recovered, and appending it
    /// again rebuilds the same prompt.
    #[test]
    fn appended_to_inverts_append(base in prompt(), added in prompt()) {
        let mut combined = base.clone();
        combined.append(&added);
        let recovered = combined.appended_to(&base);
        prop_assert!(recovered.is_some());
        let mut rebuilt = base;
        rebuilt.append(&recovered.unwrap_or_default());
        prop_assert_eq!(rebuilt, combined);
    }
}

/// Appended references keep pointing at their own targets.
#[test]
fn append_renumbers_references() {
    let mut first = Prompt::new("look at ");
    let link = first.reference(
        "a.rs",
        PromptRef::File {
            path: "a.rs".into(),
            directory: false,
        },
    );
    first.text.push_str(&link);
    let mut second = Prompt::new("and ");
    let link = second.reference(
        "b.rs",
        PromptRef::File {
            path: "b.rs".into(),
            directory: false,
        },
    );
    second.text.push_str(&link);
    first.append(&second);
    let targets: Vec<_> = first
        .anchors()
        .map(|anchor| (anchor.label, anchor.target.clone()))
        .collect();
    assert_eq!(
        targets,
        [
            (
                "a.rs".to_owned(),
                PromptRef::File {
                    path: "a.rs".into(),
                    directory: false
                }
            ),
            (
                "b.rs".to_owned(),
                PromptRef::File {
                    path: "b.rs".into(),
                    directory: false
                }
            ),
        ]
    );
    assert_eq!(first.display_text(), "look at a.rs\n\nand b.rs");
}
