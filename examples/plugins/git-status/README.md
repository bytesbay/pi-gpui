# Git Status plugin

Shows the git branch of the active project in the title bar, with `*` when
the working tree has changes (`main *`). Outside a git repository it shows
nothing.

It does not poll. It follows sessions (the `sessions` permission) and reads
`git status` when a session of the project opens or a run in it ends, which
is when the agent may have changed files. Switching tabs alone does not
update it: the app reports a session again when it opens, is renamed, or
starts or ends a run.

Install: copy this folder to `~/Library/Application Support/pi-gpui/plugins/git-status`
(on Linux `~/.config/pi-gpui/plugins/git-status`).
Needs Node.js (found the same way as pi, so nvm works) and git.
