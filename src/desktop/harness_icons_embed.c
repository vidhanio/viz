// C23 #embed for icon mark assets (SVGs rendered by Blood's pkg/svg, plus PNG for filter-blurred Antigravity).
#include <stddef.h>
#include <stdint.h>
#include <string.h>

static const uint8_t asset_viz_dark[] = {
#embed "../../assets/brands/viz-dark.svg"
};
static const uint8_t asset_viz_light[] = {
#embed "../../assets/brands/viz-light.svg"
};
static const uint8_t asset_claude[] = {
#embed "../../assets/brands/claude.svg"
};
static const uint8_t asset_openai_dark[] = {
#embed "../../assets/brands/openai-dark.svg"
};
static const uint8_t asset_openai_light[] = {
#embed "../../assets/brands/openai-light.svg"
};
static const uint8_t asset_opencode_dark[] = {
#embed "../../assets/brands/opencode-dark.svg"
};
static const uint8_t asset_opencode_light[] = {
#embed "../../assets/brands/opencode-light.svg"
};
static const uint8_t asset_pi[] = {
#embed "../../assets/brands/pi.svg"
};
static const uint8_t asset_oh_my_pi[] = {
#embed "../../assets/brands/oh-my-pi.svg"
};
static const uint8_t asset_deepseek[] = {
#embed "../../assets/brands/deepseek-harness.svg"
};
static const uint8_t asset_antigravity[] = {
#embed "../../assets/brands/antigravity.png"
};

typedef struct {
    const uint8_t *ptr;
    size_t len;
} VizHarnessIconAsset;

static const VizHarnessIconAsset VIZ_HARNESS_ICON_ASSETS[] = {
    { asset_viz_dark, sizeof(asset_viz_dark) },
    { asset_viz_light, sizeof(asset_viz_light) },
    { asset_claude, sizeof(asset_claude) },
    { asset_openai_dark, sizeof(asset_openai_dark) },
    { asset_openai_light, sizeof(asset_openai_light) },
    { asset_opencode_dark, sizeof(asset_opencode_dark) },
    { asset_opencode_light, sizeof(asset_opencode_light) },
    { asset_pi, sizeof(asset_pi) },
    { asset_oh_my_pi, sizeof(asset_oh_my_pi) },
    { asset_deepseek, sizeof(asset_deepseek) },
    { asset_antigravity, sizeof(asset_antigravity) },
};

static const uint32_t VIZ_HARNESS_ICON_COUNT =
    (uint32_t)(sizeof(VIZ_HARNESS_ICON_ASSETS) / sizeof(VIZ_HARNESS_ICON_ASSETS[0]));

uint64_t viz_harness_icon_len(uint32_t id) {
    if (id >= VIZ_HARNESS_ICON_COUNT) return 0;
    return (uint64_t)VIZ_HARNESS_ICON_ASSETS[id].len;
}

uint64_t viz_harness_icon_copy(uint32_t id, uint8_t *out, size_t cap) {
    if (id >= VIZ_HARNESS_ICON_COUNT || out == NULL) return 0;
    size_t n = VIZ_HARNESS_ICON_ASSETS[id].len;
    if (n > cap) n = cap;
    if (n > 0) memcpy(out, VIZ_HARNESS_ICON_ASSETS[id].ptr, n);
    return (uint64_t)n;
}
