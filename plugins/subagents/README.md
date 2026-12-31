# Subagents

Shows what [pi-subagents](https://github.com/nicobailon/pi-subagents) does: who works on what, and how it ended.

- In the tool call that started them, every agent has a line with its state, what it does right now, and how many tool calls it made.
- Agents in the background are also listed above the message field while they work, and the Tasks panel has all of the session's agents.
- A running agent can be stopped or sent a message. In a workflow that works for a single agent, too.
- What an agent said can be read while it works, copied, or opened in an editor. An agent that is done opens as a session of its own.
- After a restart the agents of a session come back from its file.

The plugin comes with the app. All it needs is pi-subagents in pi (`pi install npm:pi-subagents`). Without it nothing is reported, and the app looks as before.

For a project on another machine, copy `pi-extension.ts` to `~/.pi/agent/extensions/subagents-tasks.ts` there: the app does not copy extensions of plugins to other machines.

## How it works

`pi-extension.ts` runs in the same pi as pi-subagents. It uses the [event bus protocol](https://github.com/nicobailon/pi-subagents/blob/main/docs/extension-api.md) pi-subagents has for other extensions, version 1: it asks for `status` when an event says that something changed, and sends `stop` and `steer`. The tasks go to the app through [`pi-gpui:tasks`](../../docs/PLUGINS.md#background-tasks). It starts no agents and writes no files.

Made for pi-subagents 0.91. Limits:

- When the session waits for a single agent, it cannot be stopped or messaged by itself. Esc stops the call.
- pi-subagents reports at most 20 runs in the background and 8 agents in each.
- An agent that was in the background when pi ended, and that pi-subagents does not know any more, is left out.

## Test

```sh
node --test tests/plugins/subagents.test.mjs
```

It needs Node 22.18 or newer and uses made-up events, so no agent runs.
