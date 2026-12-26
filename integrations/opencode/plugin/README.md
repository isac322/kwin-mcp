# @isac322/agent-kwin-opencode

OpenCode plugin for [`agent-kwin`](https://github.com/isac322/agent-kwin) — the MCP server for Linux desktop GUI automation on KDE Plasma 6 Wayland.

On every OpenCode backend startup the plugin's V2 `setup` hook:

1. **Registers the `agent-kwin` MCP server** through `ctx.mcp.transform`, equivalent to a static local server entry but without requiring users to edit config.
2. **Registers the bundled skill** through `ctx.skill.transform`. The skill teaches which agent-kwin tool to call when, plus the platform pitfalls of Wayland / AT-SPI2 / EIS.

Both steps are idempotent — re-running OpenCode is a no-op. The plugin never copies files outside the npm package, so removing the plugin from the configured `plugins` list and reloading OpenCode removes both registrations from the active runtime config.

## Installation

> This package was named `@isac322/kwin-mcp-opencode`. That name gets the same releases and still registers the server as `kwin-mcp`. Configure only one of the two.

In your `opencode.json`:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "plugins": ["@isac322/agent-kwin-opencode"]
}
```

OpenCode resolves the npm package and runs the plugin on every startup.

The plugin assumes [`uvx`](https://docs.astral.sh/uv/) is on your `PATH` and uses `uvx agent-kwin mcp` to launch the MCP server. Install `uv` first:

```bash
# Arch / Manjaro
sudo pacman -S uv

# Fedora
sudo dnf install uv

# Ubuntu / Debian
# see https://docs.astral.sh/uv/getting-started/installation/
```

You also need the agent-kwin system dependencies (`kwin_wayland` with KWin's EIS plugin, `dbus-daemon`, `at-spi2-core`, the Qt Wayland plugin for Qt apps, optionally `spectacle`). See [the agent-kwin README](https://github.com/isac322/agent-kwin#installing-system-dependencies) for distro-specific commands.

## Manual fallback

If you do not want to install the plugin, configure the local `agent-kwin` server through OpenCode's V2 MCP configuration and add the bundled skill through another V2 skill source.

## Bundled skill

This package ships the host-agnostic `kwin-desktop-automation` skill (mirrored from [`integrations/claude-code/skills/kwin-desktop-automation/SKILL.md`](https://github.com/isac322/agent-kwin/blob/main/integrations/claude-code/skills/kwin-desktop-automation/SKILL.md) during `npm run build`), covering session-mode selection (`session_start` vs `session_connect`), the observe → act → verify loop, Wayland/AT-SPI2/EIS platform pitfalls, and session cleanup.

## Customising the skill

The shipped skill lives inside the npm package (read-only). To override or extend it without touching the package, drop your own `SKILL.md` into a directory OpenCode already scans:

- Personal scope: `~/.claude/skills/<name>/SKILL.md`, `~/.config/opencode/skills/<name>/SKILL.md`, or `~/.agents/skills/<name>/SKILL.md`
- Project scope: `<project>/.claude/skills/<name>/SKILL.md`, `<project>/.opencode/skills/<name>/SKILL.md`, or `<project>/.agents/skills/<name>/SKILL.md`

The skill ID is the directory basename; frontmatter `name` is display-only. A skill in a directory named `kwin-desktop-automation` overrides the shipped skill, while a different directory ID (e.g. `kwin-desktop-automation-custom`) keeps both skills available, regardless of their frontmatter names.

## Uninstall

1. Remove the configured plugin entry from `opencode.json`:

   ```jsonc
   {
     "plugins": []
   }
   ```

   If other plugins are configured, remove only `"@isac322/agent-kwin-opencode"` (or the target you configured).
2. If the plugin is configured in OpenCode's global plugin configuration, remove it with:

   ```bash
   opencode plugin remove @isac322/agent-kwin-opencode
   ```

   Use the exact configured target if it differs. This command edits the global plugin configuration; it does not delete the package cache. You do not need both steps—use the one that matches where the plugin is configured.
3. Reload or restart OpenCode. The MCP server registration and bundled skill will no longer be loaded.

## Building from source

```bash
cd integrations/opencode/plugin
npm install
npm run build  # copies SKILL.md from ../../claude-code/skills/, then swc compiles src/ → dist/index.js (no declaration emit)
```

The published npm tarball ships only `dist/`, `skill/`, `README.md`, and `LICENSE` — `src/` and `tsconfig.json` are dev-only.

## Compatibility

- OpenCode (anomalyco/opencode) v2.0+ — uses the V2 `Plugin.define({ id, setup })` contract from [`@opencode/plugin`](https://www.npmjs.com/package/@opencode/plugin), with MCP and skill transforms.
- This package is V2-only. OpenCode V1 is not supported.
- Bun runtime (OpenCode runs plugins on Bun).
- Build toolchain: [`swc`](https://swc.rs/) for transpile (`src/` → `dist/index.js`) and [`tsgo`](https://github.com/microsoft/typescript-go) (TypeScript v7 native preview, package `@typescript/native-preview`) for typecheck-only.
- Linux with KDE Plasma 6 Wayland to actually run the MCP server.

## License

MIT — see [LICENSE](https://github.com/isac322/agent-kwin/blob/main/LICENSE).
