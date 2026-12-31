# viz

Never touch `~/.local/state/viz` or a running viz. Use isolated test data.

For Blood work, use the `$blood` skill (`~/.agents/skills/blood/SKILL.md`).
Verify version-specific details with the pinned toolchain in `nix develop` using `blood guide list` and `blood map --sig`.

[README.md](README.md) describes the product. The [justfile](justfile) lists the repository commands.
