#[test]
fn registered_scenes_match_golden_summary() {
    let summaries = viz_desktop::scene_summaries();
    insta::assert_json_snapshot!("registered_scenes", summaries);
}
