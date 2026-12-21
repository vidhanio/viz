//! Color role invariants through the public theme API.

use proptest::prelude::*;
use viz_app::theme::{GRAPHIC, LEGIBLE, Rgba, Roles, SECONDARY, Scheme, TEXT};

fn scheme() -> impl Strategy<Value = Scheme> {
    proptest::array::uniform16(any::<[u8; 3]>())
        .prop_map(|base| Scheme::new(base.map(Rgba::from_srgb8)))
}

proptest! {
    /// Before any terminal reduces them, every foreground keeps its floor
    /// on every background it is drawn on, whatever the scheme.
    #[test]
    fn foregrounds_keep_their_contrast_floor(scheme in scheme()) {
        let roles = Roles::derive(&scheme);
        let mut grounds = vec![
            roles.canvas,
            roles.sidebar,
            roles.surface,
            roles.surface_recessed,
            roles.surface_drawer,
            roles.chip_fill,
            roles.mine,
            roles.surface_raised,
            roles.surface_nested,
        ];
        for under in [
            roles.canvas,
            roles.sidebar,
            roles.surface,
            roles.surface_raised,
            roles.surface_nested,
        ] {
            grounds.push(roles.selected.flatten(under));
        }
        let code = [
            roles.canvas,
            roles.surface,
            roles.added,
            roles.removed,
            roles.added_word,
            roles.removed_word,
        ];
        let diff_washes = vec![
            roles.added,
            roles.removed,
            roles.added_word,
            roles.removed_word,
        ];
        let syntax = roles.syntax;
        let mut checks = vec![
            ("text", roles.text, TEXT, grounds.clone()),
            ("text_strong", roles.text_strong, TEXT, grounds.clone()),
            (
                "text_strong on diff washes",
                roles.text_strong,
                TEXT,
                diff_washes,
            ),
            ("text_secondary", roles.text_secondary, SECONDARY, grounds.clone()),
            ("muted", roles.muted, SECONDARY, grounds.clone()),
            ("faint", roles.faint, LEGIBLE, grounds.clone()),
            ("accent", roles.accent, GRAPHIC, grounds.clone()),
            ("accent_text", roles.accent_text, LEGIBLE, grounds.clone()),
            ("steer", roles.steer, LEGIBLE, grounds.clone()),
            ("info", roles.info, LEGIBLE, grounds.clone()),
            ("delegated", roles.delegated, LEGIBLE, grounds.clone()),
            ("danger", roles.danger, LEGIBLE, grounds.clone()),
            ("success", roles.success, LEGIBLE, grounds.clone()),
            ("warning", roles.warning, LEGIBLE, grounds.clone()),
            ("on_accent", roles.on_accent, LEGIBLE, vec![roles.accent]),
            ("on_steer", roles.on_steer, LEGIBLE, vec![roles.steer]),
            ("on_danger", roles.on_danger, LEGIBLE, vec![roles.danger]),
        ];
        checks.extend(roles.project.map(|ink| ("project", ink, LEGIBLE, grounds.clone())));
        checks.extend(
            [
                syntax.keyword,
                syntax.string,
                syntax.constant,
                syntax.comment,
                syntax.type_name,
                syntax.function,
                syntax.property,
                syntax.punctuation,
                syntax.inserted,
                syntax.deleted,
                syntax.plain,
                syntax.regex,
            ]
            .map(|ink| ("syntax", ink, LEGIBLE, code.to_vec())),
        );
        for (role, ink, floor, backgrounds) in checks {
            let worst = ink.worst_contrast(&backgrounds);
            prop_assert!(worst >= floor, "{role}: {worst:.2} < {floor} in {scheme:?}");
        }
    }
}
