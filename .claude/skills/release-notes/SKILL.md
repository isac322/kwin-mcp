# Release Notes Generator

Generate SEO-optimized GitHub release notes for agent-kwin.

## Usage

```
/release-notes <version>
```

Example: `/release-notes v1.0.0`

## Instructions

### Step 1: Gather Context

1. Read `CHANGELOG.md` and find the entry for the specified version
2. Read `pyproject.toml` to confirm the current version and project metadata
3. Check existing GitHub releases for style consistency:
   ```bash
   gh release list --limit 5
   gh release view <previous-version>
   ```

### Step 1.5: Verify plugin manifests + bundled SKILL.md are in sync

Before generating release notes, ensure all integrations (`.claude-plugin/marketplace.json`, `integrations/claude-code/.claude-plugin/plugin.json`, `integrations/opencode/plugin/package.json`, and the OpenCode plugin's bundled `SKILL.md`) reflect the version being released:

```bash
python3 scripts/sync_plugin_version.py        # write synced state
python3 scripts/sync_plugin_version.py --check # verify (CI also runs this)
```

If new MCP tools were added or renamed in this release, also confirm that `integrations/claude-code/skills/kwin-desktop-automation/SKILL.md` reflects them — the OpenCode plugin auto-mirrors that file on its next `npm run build`. The release notes' New Tools table should match what the SKILL.md exposes.

### Step 2: Determine Release Type

- **Patch release** (x.y.Z): bug fixes, minor improvements
- **Minor release** (x.Y.0): new features, new tools, non-breaking changes
- **Major release** (X.0.0): breaking changes

### Step 3: Generate Release Notes

#### Minor+ Release Template

```markdown
agent-kwin vX.Y.Z <one-line value proposition with primary keywords>.

## Highlights

- **Feature name**: Description mentioning exact technology (AT-SPI2, libei, EIS, D-Bus, etc.)
- **Feature name**: Description with concrete numbers (e.g. "29 MCP tools")
- ...

## New Tools

| Tool | Description |
|------|-------------|
| `tool_name` | What it does |
| ... | ... |

## Installation

\```bash
# Using uv (recommended)
uv tool install agent-kwin

# Using pip
pip install agent-kwin
\```

**Full Changelog**: https://github.com/isac322/agent-kwin/compare/vPREVIOUS...vCURRENT
```

#### Patch Release Template

```markdown
agent-kwin vX.Y.Z <one-line summary of what was fixed/improved>.

## What's Changed

- **Change description**: Detailed explanation mentioning exact technologies and tool names

**Full Changelog**: https://github.com/isac322/agent-kwin/compare/vPREVIOUS...vCURRENT
```

### Step 4: SEO Rules for Release Notes

- **Language**: Always English
- **First sentence**: Must convey the value proposition (what the user gains)
- **Technology names**: Always use exact names — AT-SPI2, libei, EIS, KWin ScreenShot2, D-Bus, Wayland, Rust
- **Tool names**: Use backtick code format with bare names (e.g. `pointer_click`, `element_query`). Hosts add their own prefix (`mcp__kwin-mcp__*` for Claude Code, `kwin-mcp_*` for OpenCode) — never hardcode prefixes in release notes
- **Tool counts**: Include total tool count when relevant (e.g. "29 MCP tools"). When the count changes, update `check_docs_seo.py § TOOL_COUNT_CANONICAL`, `README.md` tool tables, and `integrations/claude-code/skills/kwin-desktop-automation/SKILL.md` before tagging the release
- **Plugin sync**: If the release changes tools or version, run `python3 scripts/sync_plugin_version.py` so the bundled Claude Code and OpenCode plugins stay in sync
- **Comparison link**: Always end with a Full Changelog comparison link
- **No emojis**: Do not use emojis in release notes

### Step 5: Present for Review

Show the generated release notes to the user for review before publishing the GitHub release. Ask for confirmation before running:

```bash
gh release edit vX.Y.Z --notes-file NOTES.md --draft=false
```

The tag's CI run created the release as a draft, with the binaries and `SHA256SUMS`. Never create it by hand: a published release cannot get files any more.
