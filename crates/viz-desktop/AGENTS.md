# viz-desktop

Follow the root `AGENTS.md` first.

- **UI conventions** cover layout, flat surfaces, tokens, and motion. They live in the `//!` docs of `src/main.rs`, `theme`, `motion`, and `ui`.
- **Headless rendering.** Debug builds only. Before finishing UI work, inspect the result in light and dark themes:

  ```sh
  cargo run -p viz-desktop -- --list-scenes
  VIZ_SCENE_THEME=github-dark cargo run -p viz-desktop -- --snap out.png --scene <name>
  ```

  Optional flags: `--size WxH --scale N --crop <key> --tree out.json --script steps.json --video out.mp4 --trace out.jsonl`.
- **Rune.** Every Rune dependency and `[patch.crates-io]` entry follows Rune's `dev` branch. `cargo update` moves them together, and `Cargo.lock` pins the commit.
