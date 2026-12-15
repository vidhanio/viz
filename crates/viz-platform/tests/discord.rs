//! Discord message splitting invariants through the public platform API.

use proptest::prelude::*;
use viz_platform::discord::{MESSAGE_CHARS, parts};

proptest! {
    /// Parts are non-empty, within Discord's limit, join back into the
    /// text, and break after a newline whenever the part before has one.
    #[test]
    fn parts_hold_the_text_within_the_limit(
        text in "(?s)[a-zé\n ]{0,5000}",
    ) {
        let parts = parts(&text);
        prop_assert_eq!(parts.concat(), text.clone());
        for (index, part) in parts.iter().enumerate() {
            prop_assert!(!part.is_empty());
            prop_assert!(part.chars().count() <= MESSAGE_CHARS);
            let last = index + 1 == parts.len();
            if !last && part.contains('\n') {
                prop_assert!(part.ends_with('\n'), "a part broke mid-line: {part:?}");
            }
        }
    }
}
