// C23 #embed for the official Lucide icons, in the order of the `Lucide` enum in icons.blood.
#include <stddef.h>
#include <stdint.h>
#include <string.h>

static const uint8_t icon_panel_left[] = {
#embed "../../assets/icons/panel-left.svg"
};
static const uint8_t icon_plus[] = {
#embed "../../assets/icons/plus.svg"
};
static const uint8_t icon_x[] = {
#embed "../../assets/icons/x.svg"
};
static const uint8_t icon_refresh_cw[] = {
#embed "../../assets/icons/refresh-cw.svg"
};
static const uint8_t icon_maximize_2[] = {
#embed "../../assets/icons/maximize-2.svg"
};
static const uint8_t icon_minimize_2[] = {
#embed "../../assets/icons/minimize-2.svg"
};
static const uint8_t icon_chevron_down[] = {
#embed "../../assets/icons/chevron-down.svg"
};
static const uint8_t icon_chevron_right[] = {
#embed "../../assets/icons/chevron-right.svg"
};
static const uint8_t icon_arrow_up[] = {
#embed "../../assets/icons/arrow-up.svg"
};
static const uint8_t icon_arrow_down[] = {
#embed "../../assets/icons/arrow-down.svg"
};
static const uint8_t icon_arrow_left[] = {
#embed "../../assets/icons/arrow-left.svg"
};
static const uint8_t icon_arrow_right_left[] = {
#embed "../../assets/icons/arrow-right-left.svg"
};
static const uint8_t icon_square[] = {
#embed "../../assets/icons/square.svg"
};
static const uint8_t icon_check[] = {
#embed "../../assets/icons/check.svg"
};
static const uint8_t icon_circle[] = {
#embed "../../assets/icons/circle.svg"
};
static const uint8_t icon_git_branch[] = {
#embed "../../assets/icons/git-branch.svg"
};
static const uint8_t icon_git_pull_request[] = {
#embed "../../assets/icons/git-pull-request.svg"
};
static const uint8_t icon_git_commit_horizontal[] = {
#embed "../../assets/icons/git-commit-horizontal.svg"
};
static const uint8_t icon_search[] = {
#embed "../../assets/icons/search.svg"
};
static const uint8_t icon_ellipsis[] = {
#embed "../../assets/icons/ellipsis.svg"
};
static const uint8_t icon_globe[] = {
#embed "../../assets/icons/globe.svg"
};
static const uint8_t icon_file[] = {
#embed "../../assets/icons/file.svg"
};
static const uint8_t icon_folder[] = {
#embed "../../assets/icons/folder.svg"
};
static const uint8_t icon_paperclip[] = {
#embed "../../assets/icons/paperclip.svg"
};
static const uint8_t icon_copy[] = {
#embed "../../assets/icons/copy.svg"
};
static const uint8_t icon_sparkles[] = {
#embed "../../assets/icons/sparkles.svg"
};
static const uint8_t icon_terminal[] = {
#embed "../../assets/icons/terminal.svg"
};
static const uint8_t icon_undo_2[] = {
#embed "../../assets/icons/undo-2.svg"
};
static const uint8_t icon_redo_2[] = {
#embed "../../assets/icons/redo-2.svg"
};
static const uint8_t icon_pencil[] = {
#embed "../../assets/icons/pencil.svg"
};
static const uint8_t icon_pause[] = {
#embed "../../assets/icons/pause.svg"
};
static const uint8_t icon_archive[] = {
#embed "../../assets/icons/archive.svg"
};
static const uint8_t icon_trash_2[] = {
#embed "../../assets/icons/trash-2.svg"
};
static const uint8_t icon_server[] = {
#embed "../../assets/icons/server.svg"
};
static const uint8_t icon_cpu[] = {
#embed "../../assets/icons/cpu.svg"
};
static const uint8_t icon_bot[] = {
#embed "../../assets/icons/bot.svg"
};
static const uint8_t icon_info[] = {
#embed "../../assets/icons/info.svg"
};
static const uint8_t icon_sliders_horizontal[] = {
#embed "../../assets/icons/sliders-horizontal.svg"
};
static const uint8_t icon_image[] = {
#embed "../../assets/icons/image.svg"
};
static const uint8_t icon_list_checks[] = {
#embed "../../assets/icons/list-checks.svg"
};
static const uint8_t icon_triangle_alert[] = {
#embed "../../assets/icons/triangle-alert.svg"
};
static const uint8_t icon_external_link[] = {
#embed "../../assets/icons/external-link.svg"
};
static const uint8_t icon_clock[] = {
#embed "../../assets/icons/clock.svg"
};
static const uint8_t icon_loader_circle[] = {
#embed "../../assets/icons/loader-circle.svg"
};

typedef struct {
    const uint8_t *ptr;
    size_t len;
} VizIconAsset;

static const VizIconAsset VIZ_ICON_ASSETS[] = {
    { icon_panel_left, sizeof(icon_panel_left) },
    { icon_plus, sizeof(icon_plus) },
    { icon_x, sizeof(icon_x) },
    { icon_refresh_cw, sizeof(icon_refresh_cw) },
    { icon_maximize_2, sizeof(icon_maximize_2) },
    { icon_minimize_2, sizeof(icon_minimize_2) },
    { icon_chevron_down, sizeof(icon_chevron_down) },
    { icon_chevron_right, sizeof(icon_chevron_right) },
    { icon_arrow_up, sizeof(icon_arrow_up) },
    { icon_arrow_down, sizeof(icon_arrow_down) },
    { icon_arrow_left, sizeof(icon_arrow_left) },
    { icon_arrow_right_left, sizeof(icon_arrow_right_left) },
    { icon_square, sizeof(icon_square) },
    { icon_check, sizeof(icon_check) },
    { icon_circle, sizeof(icon_circle) },
    { icon_git_branch, sizeof(icon_git_branch) },
    { icon_git_pull_request, sizeof(icon_git_pull_request) },
    { icon_git_commit_horizontal, sizeof(icon_git_commit_horizontal) },
    { icon_search, sizeof(icon_search) },
    { icon_ellipsis, sizeof(icon_ellipsis) },
    { icon_globe, sizeof(icon_globe) },
    { icon_file, sizeof(icon_file) },
    { icon_folder, sizeof(icon_folder) },
    { icon_paperclip, sizeof(icon_paperclip) },
    { icon_copy, sizeof(icon_copy) },
    { icon_sparkles, sizeof(icon_sparkles) },
    { icon_terminal, sizeof(icon_terminal) },
    { icon_undo_2, sizeof(icon_undo_2) },
    { icon_redo_2, sizeof(icon_redo_2) },
    { icon_pencil, sizeof(icon_pencil) },
    { icon_pause, sizeof(icon_pause) },
    { icon_archive, sizeof(icon_archive) },
    { icon_trash_2, sizeof(icon_trash_2) },
    { icon_server, sizeof(icon_server) },
    { icon_cpu, sizeof(icon_cpu) },
    { icon_bot, sizeof(icon_bot) },
    { icon_info, sizeof(icon_info) },
    { icon_sliders_horizontal, sizeof(icon_sliders_horizontal) },
    { icon_image, sizeof(icon_image) },
    { icon_list_checks, sizeof(icon_list_checks) },
    { icon_triangle_alert, sizeof(icon_triangle_alert) },
    { icon_external_link, sizeof(icon_external_link) },
    { icon_clock, sizeof(icon_clock) },
    { icon_loader_circle, sizeof(icon_loader_circle) },
};

static const uint32_t VIZ_ICON_COUNT =
    (uint32_t)(sizeof(VIZ_ICON_ASSETS) / sizeof(VIZ_ICON_ASSETS[0]));

uint64_t viz_icon_len(uint32_t id) {
    if (id >= VIZ_ICON_COUNT) return 0;
    return (uint64_t)VIZ_ICON_ASSETS[id].len;
}

uint64_t viz_icon_copy(uint32_t id, uint8_t *out, size_t cap) {
    if (id >= VIZ_ICON_COUNT || out == NULL) return 0;
    size_t n = VIZ_ICON_ASSETS[id].len;
    if (n > cap) n = cap;
    if (n > 0) memcpy(out, VIZ_ICON_ASSETS[id].ptr, n);
    return (uint64_t)n;
}
