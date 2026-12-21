# Brand mark provenance

Every SVG in this directory was fetched directly from the vendor's own brand/press
page or official repository on **2026-12-16** (files were downloaded into a fresh
empty temporary directory and treated as untrusted data; nothing from them was
executed). No third-party icon packs or unofficial re-draws are included. These
marks are trademarks of their owners; the summaries below are not legal advice.

| File | Mark / variants | Official source URL | Brand-usage terms summary |
|---|---|---|---|
| `antigravity.svg` | Google Antigravity full-color icon (reused for the `agy` harness and Antigravity subscription provider) | <https://antigravity.google/assets/image/brand/antigravity-icon__full-color.svg> via the press page <https://antigravity.google/press/> | Google trademarks and press guidelines; no OSS license for the mark. Use only for brand identification, do not imply endorsement, and do not alter colors or proportions (general Google trademark rules: <https://www.google.com/permissions/trademark/>). |
| `claude.svg` | Anthropic Claude Spark - Clay (reused for the `claude` harness and Claude subscription provider) | Anthropic press kit <https://www.anthropic.com/press-kit> (archive <https://assets.claude.com/ae59ca4ca194dac9c9dc3bc78c5829468cb0e8af.zip>, member `Anthropic media resources/Anthropic logos/Claude logos/3 Claude Spark/SVG/Claude Spark - Clay.svg`) | Anthropic Trademark Guidelines (<https://www.anthropic.com/legal/trademark-guidelines>): brand elements are trademarks; use only as permitted, no alterations of color or proportion, no implied sponsorship. Press-kit assets are not open source. |
| `openai-light.svg` | OpenAI Blossom, black ink for light themes (reused for the `codex` harness and OpenAI subscription provider); official light-background variant | OpenAI brand guidelines <https://openai.com/brand/> (archive <https://assets.ctfassets.net/kftzwdyauwt9/1HZOG40P2AQ264b9J2jklX/c16adce3ceff2f2c98669a1c5e100dd9/OpenAI-logos.zip>, member `OpenAI-logos/SVGs/OAI_OpenAI-Blossom_Black.svg`) | OpenAI Brand Guidelines / Trademark Usage Terms: marks belong to OpenAI; do not alter proportion, color or shape, do not add elements, and do not crop or remove clear space. The Blossom may be used alone where a standalone symbol is needed. Logo files are governed by the brand guidelines, not the repo's Apache-2.0 license. |
| `openai-dark.svg` | OpenAI Blossom, white ink for dark themes; official dark-background variant | OpenAI brand guidelines <https://openai.com/brand/> (archive <https://assets.ctfassets.net/kftzwdyauwt9/1HZOG40P2AQ264b9J2jklX/c16adce3ceff2f2c98669a1c5e100dd9/OpenAI-logos.zip>, member `OpenAI-logos/SVGs/OAI_OpenAI-Blossom_White.svg`) | Same OpenAI Brand Guidelines / Trademark Usage Terms as `openai-light.svg`. OpenAI publishes no full-color variant and no standalone Codex mark; the Blossom is the official standalone symbol used for both `codex` and `openai`, and the Codex lockup is deliberately not cropped. |
| `deepseek-harness.svg` | DeepSeek Harness blue whale (for the `dsh` harness) | <https://raw.githubusercontent.com/deepseek-ai/deepseek-harness/master/website/public/favicon.svg> in the official repo <https://github.com/deepseek-ai/deepseek-harness> | Repository is MIT-licensed (Copyright 2026 DeepSeek). `BRAND_GUIDELINES.md` reserves the "DeepSeek Harness" trademark, recommends "DSH" for project names, and forbids implying official endorsement. No separate DeepSeek public brand kit was found; this official project favicon uses the brand blue `#4D6BFE`. |
| `oh-my-pi.svg` | Oh My Pi gradient mark (for the `omp` harness; the official favicon's opaque dark rounded tile is removed during normalization) | <https://raw.githubusercontent.com/can1357/oh-my-pi/main/site/public/favicon.svg> in the official repo <https://github.com/can1357/oh-my-pi> | Repository is MIT-licensed (Stencil Labs, Inc.). No separate brand or trademark page was found; this is the official full-color site favicon art, shipped on a transparent background. |
| `opencode-light.svg` | OpenCode two-tone light-background square mark (`#1F1F1F` / `#D2D2D2`), for light themes and the OpenCode subscription provider | <https://opencode.ai/brand/files/opencode-logo-light-square.svg> from the brand page <https://opencode.ai/brand> (also distributed in <https://opencode.ai/files/site/2026-11/opencode-brand-assets.zip>) | OpenCode brand page: use the light version on light backgrounds and the dark version on dark backgrounds; the logo has a fixed 4:5 ratio, minimum 16×20 px, whole-pixel stroke steps, and must not be recolored, gradient-filled, stretched, or given added effects. Logo and wordmark are alternatives and are never combined. OpenCode and its logo are trademarks of Anomaly. |
| `opencode-dark.svg` | OpenCode two-tone dark-background square mark (`#EEEEEE` / `#4B4B4B`), for dark themes | <https://opencode.ai/brand/files/opencode-logo-dark-square.svg> from the brand page <https://opencode.ai/brand> (also distributed in <https://opencode.ai/files/site/2026-11/opencode-brand-assets.zip>) | Same OpenCode brand-page terms as `opencode-light.svg`. OpenCode publishes no full-color/hue variant: the official marks are light/dark two-tone greys, so they are shipped as theme-specific `-light`/`-dark` files. |
| `pi.svg` | Pi three-color logo (`#F09082`, `#4D9ABF`, `#F1BE58`) for the `pi` harness | <https://pi.dev/logo.svg> linked from the press kit <https://pi.dev/press-kit> | Repository/software is MIT-licensed (Earendil Inc. & contributors; <https://pi.dev/terms>); the press kit is offered for coverage and brand use, and no stricter logo guideline was found. The official mark works on both light and dark backgrounds. |

## Normalization

All files were normalized as untrusted text without executing anything:
square `viewBox="0 0 S S"` (official aspect ratios preserved), XML declarations/whitespace
compacted, explicit root `width`/`height` and root `fill="none"` removed, and no
`<style>` blocks, `class=` attributes, scripts, or external references. Paints are
literal hex `fill="#…"`/`stop-color="#…"` attributes (or internal `url(#…)`
gradient/mask/filter references) so Rune's `Icon::svg` classifies them as color
icons. Every mark has a transparent background (no `<rect>` backing shape) and is
wrapped in a translate/scale transform so its tight visible bounding box (measured
with `usvg`; for `antigravity.svg` the base path/mask shape) has `max(width, height)`
at exactly 88% of the square `viewBox` side and is centered on both axes (6% clear
space on the major axis, more on the minor axis for non-square marks). Every
normalized file was parsed and rasterized with `resvg` 0.50.0, verified pixel-identical
to the official source under the same uniform transform (except the deliberately
removed `oh-my-pi.svg` tile), and visually checked on light and dark grounds.

- **`antigravity.svg`**: inline `style="mask-type:alpha"` was removed (the mask
  path is opaque white, so the default luminance mask is equivalent) and the
  mask path's `fill="white"` became `fill="#FFFFFF"`. The base path and masked
  group share the outer transform while the `<mask>` and `<defs>` stay top-level;
  `maskUnits="userSpaceOnUse"` and `filterUnits="userSpaceOnUse"` resolve in the
  masked group's transformed user space, so blur and mask stay aligned and unclipped.
- **`claude.svg`**, **`deepseek-harness.svg`**, **`pi.svg`**: only the shared
  normalization above (root dimensions, XML declaration/whitespace, root `fill="none"`,
  scale/center transform); geometry, gradients and colors are untouched.
- **`oh-my-pi.svg`**: the opaque dark rounded backing `<rect>` was removed so the
  gradient mark draws on transparent backgrounds; the path is scaled and centered
  within the 64×64 viewBox.
- **`openai-light.svg` / `openai-dark.svg`**: the official named fills
  `fill="black"` / `fill="white"` became `fill="#000000"` / `fill="#FFFFFF"`;
  the mark is wrapped in the shared scale/center transform.
- **`opencode-light.svg` / `opencode-dark.svg`**: built from the official
  square variants (300×300 canvas with the 4:5 240×300 mark), dropping the
  redundant full-canvas `clipPath`/`mask` wrappers and CSS `mask-type` style while
  preserving the exact fills; the combined transform scales the 4:5 mark to 88% of
  the square's height and centers it.
