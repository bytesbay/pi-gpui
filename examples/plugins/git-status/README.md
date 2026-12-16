# Git Status Example Plugin

Displays the active project's current git branch and dirty state (`*`) in the Pi GPUI status area.

Refreshes on session state events received over stdin rather than polling in a loop.

## Files

- `plugin.json` — Plugin manifest (`protocol: 1`, runs `node plugin.mjs`).
- `plugin.mjs` — Reads `git rev-parse --abbrev-ref HEAD` and `git status --porcelain` and emits a JSON status message.