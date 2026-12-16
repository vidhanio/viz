//! Brand mark invariants through the public `viz_client::brand` API.

use viz_client::brand::{Brand, Theme};

#[test]
fn every_brand_svg_parses_and_is_normalized() {
    for brand in Brand::ALL {
        for theme in [Theme::Light, Theme::Dark] {
            let svg = brand.svg(theme);
            let text = std::str::from_utf8(svg).expect("brand SVG is UTF-8");
            usvg::Tree::from_data(svg, &usvg::Options::default()).expect("brand SVG parses");
            for forbidden in ["<style", "class=", "<script", "href=\"http"] {
                assert!(
                    !text.contains(forbidden),
                    "{brand:?} ({theme:?}) contains forbidden {forbidden:?}"
                );
            }
            assert!(
                text.contains("fill=\"#") || text.contains("stop-color=\"#"),
                "{brand:?} ({theme:?}) has no literal hex paint"
            );
        }
    }
}

#[test]
fn harness_and_provider_ids_map_to_marks() {
    for (id, brand) in [
        ("agy", Brand::Antigravity),
        ("antigravity", Brand::Antigravity),
        ("claude", Brand::Claude),
        ("anthropic", Brand::Claude),
        ("codex", Brand::OpenAi),
        ("openai", Brand::OpenAi),
        ("dsh", Brand::DeepSeek),
        ("deepseek", Brand::DeepSeek),
        ("omp", Brand::OhMyPi),
        ("oh-my-pi", Brand::OhMyPi),
        ("opencode", Brand::OpenCode),
        ("pi", Brand::Pi),
    ] {
        assert_eq!(Brand::for_harness(id), Some(brand), "harness {id}");
    }
    assert_eq!(Brand::for_harness("unknown"), None);
    assert_eq!(Brand::for_harness("dsh-extra"), None);

    for (id, brand) in [
        ("claude", Brand::Claude),
        ("anthropic", Brand::Claude),
        ("openai", Brand::OpenAi),
        ("codex", Brand::OpenAi),
        ("opencode", Brand::OpenCode),
        ("antigravity", Brand::Antigravity),
        ("agy", Brand::Antigravity),
    ] {
        assert_eq!(Brand::for_provider(id), Some(brand), "provider {id}");
    }
    assert_eq!(Brand::for_provider("pi"), None);
    assert_eq!(Brand::for_provider("unknown"), None);
}
