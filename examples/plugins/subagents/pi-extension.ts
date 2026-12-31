/**
 * Shows what pi-subagents does in Pi GPUI.
 *
 * pi-subagents (https://github.com/nicobailon/pi-subagents) starts other
 * agents. This extension runs next to it in the same pi, follows its events and
 * reports every agent as a background task through
 * `setStatus("pi-gpui:tasks:subagents", ...)`. The app draws them, and what the
 * person asks for (stop, a message) comes back as `pi-gpui:task-action`.
 *
 * Where the facts come from:
 * - agents in the background: the `status` request of pi-subagents' own event
 *   bus protocol, read again whenever one of its events says something changed;
 * - agents the session waits for: the updates of the tool call;
 * - agents from before this pi started: the session file.
 *
 * Without pi-subagents nothing is reported and the app shows nothing.
 */
import { existsSync, readdirSync } from "node:fs";
import { join } from "node:path";

const STATUS_KEY = "pi-gpui:tasks:subagents";
const TOOLS = new Set(["subagent", "subagent_workflow"]);
const REQUEST = "subagents:rpc:v1:request";
const REPLY = "subagents:rpc:v1:reply:";
const READY = "subagents:rpc:v1:ready";
/** Any of these can change what `status` answers. */
const CHANGES = ["subagent:jobs-changed", "subagent:async-started", "subagent:async-complete", "subagent:child-status"];
const REQUEST_MS = 5_000;
/** Events come in bursts, up to one per output line. */
const REST_MS = 250;
const MAX_TASKS = 60;

type State = "pending" | "running" | "paused" | "done" | "failed" | "stopped";

type Action = { id: string; kind: "stop" | "message" };

type Task = {
	id: string;
	title: string;
	description?: string;
	state: State;
	activity?: string;
	error?: string;
	callId?: string;
	background?: boolean;
	toolCalls?: number;
	tokens?: number;
	durationMs?: number;
	session?: string;
	actions?: Action[];
	tasks?: Task[];
	/** Its run in the background, when a call waits for it. Not for the app. */
	run?: string;
};

/** What pi-subagents needs to find an agent again. */
type Target = { run: string; child?: string; steer?: { id: string; index?: number } };

export default function (pi: any) {
	let ctx: any;
	/** pi-subagents answered in this session. */
	let isThere = false;
	/** Oldest first, by their ids. */
	let tasks = new Map<string, Task>();
	let targets = new Map<string, Target>();
	/** Runs in the background by the call that started them. */
	let calls = new Map<string, { callId: string; args: any }>();
	/** Runs a call waits for, by their ids: they belong into the task of that call. */
	let waited = new Map<string, string>();
	/** What the running calls reported last, to add what `status` knows. */
	let waiting = new Map<string, any>();
	/** Every run as `status` said it last. */
	let nodes = new Map<string, any>();
	let shown = "";
	let timer: ReturnType<typeof setTimeout> | undefined;
	let isReading = false;
	let isStale = false;
	/** Of the session: an answer that comes after a switch is for another one. */
	let session = 0;
	let requests = 0;
	/** Calls that run now: what they were asked, and what they last reported. */
	const args = new Map<string, any>();
	const updates = new Map<string, any>();
	let updateTimer: ReturnType<typeof setTimeout> | undefined;

	const request = (method: string, params: Record<string, unknown> = {}): Promise<any> =>
		new Promise((resolve, reject) => {
			requests += 1;
			const requestId = `pi-gpui-${process.pid}-${requests}`;
			const finish = (end: () => void) => {
				clearTimeout(waiting);
				unsubscribe?.();
				end();
			};
			const unsubscribe = pi.events.on(REPLY + requestId, (reply: any) => {
				if (reply?.success) finish(() => resolve(reply.data));
				else finish(() => reject(new Error(reply?.error?.message ?? `pi-subagents refused "${method}".`)));
			});
			const waiting = setTimeout(
				() => finish(() => reject(new Error("pi-subagents did not answer."))),
				REQUEST_MS,
			);
			pi.events.emit(REQUEST, { version: 1, requestId, method, params, source: { extension: "pi-gpui" } });
		});

	const report = () => {
		if (!ctx || !isThere) return;
		// The newest ones, and everything that still goes on.
		const all = [...tasks.values()];
		const rest = all.length - MAX_TASKS;
		const kept = all.filter((task, index) => index >= rest || isLive(task.state));
		const text = JSON.stringify({ title: "Subagents", tasks: kept.map(short) });
		if (text === shown) return;
		shown = text;
		ctx.ui.setStatus(STATUS_KEY, text);
	};

	const change = () => {
		isStale = true;
		if (timer || isReading || !ctx) return;
		timer = setTimeout(() => {
			timer = undefined;
			void read();
		}, REST_MS);
		timer.unref?.();
	};

	const read = async () => {
		const mine = session;
		isReading = true;
		isStale = false;
		try {
			const data = await request("status");
			if (mine !== session) return;
			isThere = true;
			applySnapshot(data?.asyncSnapshot);
		} catch {
			// No answer says nothing about the agents: what was known stays.
		} finally {
			if (mine === session) {
				isReading = false;
				report();
				if (isStale) change();
			}
		}
	};

	const applySnapshot = (snapshot: any) => {
		if (snapshot?.version !== 1 || !Array.isArray(snapshot.runs)) return;
		// The newest come first there.
		for (const run of [...snapshot.runs].reverse()) {
			if (typeof run?.id !== "string") continue;
			nodes.set(run.id, run);
			if (waited.has(run.id)) continue;
			const call = calls.get(run.id);
			const asked = askedFor(call?.args);
			const children = (Array.isArray(run.children) ? run.children : []).filter(
				(child: any) => typeof child?.id === "string" && child.kind !== "host-step",
			);
			// One agent alone is the run itself.
			const only = run.kind !== "workflow" && children.length === 1 ? children[0] : undefined;
			const task = fromNode({ ...run, ...(only && { ...only, id: run.id, state: run.state }) });
			task.id = run.id;
			task.title = only?.agent ?? run.label ?? task.title;
			task.background = true;
			task.callId = call?.callId ?? tasks.get(run.id)?.callId;
			task.description = asked.length === 1 ? asked[0] : tasks.get(run.id)?.description;
			task.session = childSession(run.id) ?? tasks.get(run.id)?.session;
			// A message is for one agent.
			const isOne = run.kind !== "workflow" && (only || children.length === 0);
			targets.set(run.id, { run: run.id, steer: isOne ? { id: run.id } : undefined });
			if (!only) {
				task.tasks = children.map((child: any, index: number) => {
					const inside = fromNode(child);
					inside.id = `${run.id}/${child.id}`;
					// The order of the call is the one of its steps.
					if (asked.length === children.length) inside.description = asked[index];
					if (child.runId) inside.session = childSession(child.runId);
					const step = /^step:(\d+)$/.exec(child.id);
					targets.set(inside.id, {
						run: run.id,
						child: child.id,
						steer: child.runId
							? { id: child.runId }
							: step
								? { id: run.id, index: Number(step[1]) }
								: undefined,
					});
					inside.actions = actionsOf(inside);
					return inside;
				});
			}
			task.actions = actionsOf(task);
			tasks.set(run.id, task);
		}
		for (const [callId, details] of waiting) applyCall(callId, args.get(callId), details, false, false);
		const omitted = snapshot.omitted?.runs || snapshot.omitted?.byteLimitExceeded;
		if (omitted) return;
		// What pi-subagents forgot while it was going on ended unseen.
		const known = new Set(snapshot.runs.map((run: any) => run?.id));
		for (const [id, task] of tasks) {
			if (task.background && isLive(task.state) && !known.has(id)) tasks.set(id, ended(task, "stopped"));
		}
	};

	const actionsOf = (task: Task): Action[] => {
		if (!isLive(task.state)) return [];
		const actions: Action[] = [];
		// A paused agent is not there to read a message.
		if (targets.get(task.id)?.steer && task.state === "running") actions.push({ id: "steer", kind: "message" });
		actions.push({ id: "stop", kind: "stop" });
		return actions;
	};

	/** The end of a run in the background, as pi-subagents announces it. */
	const complete = (event: any) => {
		const id = event?.runId ?? event?.id;
		const task = typeof id === "string" ? tasks.get(id) : undefined;
		if (!task) return;
		const state = stateOf(event.state) ?? (event.success === false ? "failed" : "done");
		if (!isLive(state)) tasks.set(id, ended(task, state));
	};

	/** The folder pi-subagents keeps the sessions of this session's agents in. */
	const childSession = (run: string): string | undefined => {
		const file = ctx?.sessionManager.getSessionFile();
		if (!file?.endsWith(".jsonl") || !/^[\w-]+$/.test(run)) return undefined;
		const folder = join(file.slice(0, -".jsonl".length), run);
		try {
			const attempts = readdirSync(folder)
				.map((name) => /^run-(\d+)$/.exec(name))
				.filter((name) => name !== null)
				.sort((one, other) => Number(other[1]) - Number(one[1]));
			for (const [name] of attempts) {
				const session = join(folder, name, "session.jsonl");
				if (existsSync(session)) return session;
			}
		} catch {}
		return undefined;
	};

	/** A call the session waits for, from what it reported so far. */
	const applyCall = (callId: string, args: any, details: any, isOver: boolean, isError: boolean) => {
		const isDetached = (details?.results ?? []).some((row: any) => row?.detached === true);
		const run = details?.asyncId ?? (isDetached ? details?.runId : undefined);
		if (typeof run === "string") {
			// It goes on in the background, and is known by its run from now on.
			tasks.delete(callId);
			calls.set(run, { callId, args });
			const known = tasks.get(run);
			if (known) known.callId = callId;
			return true;
		}
		if (isOver) waiting.delete(callId);
		else waiting.set(callId, details);
		// A call for several agents runs each in the background and waits.
		for (const child of details?.workflowChildren?.children ?? []) {
			if (typeof child?.runId !== "string") continue;
			waited.set(child.runId, callId);
			tasks.delete(child.runId);
		}
		const agents = agentsOf(details, args, isOver, nodes);
		if (agents.length === 0) {
			// It never got to an agent: the call itself says why.
			tasks.delete(callId);
			return false;
		}
		const states = agents.map((agent) => agent.state);
		const state: State = !isOver
			? "running"
			: isError || states.includes("failed")
				? "failed"
				: states.every((state) => state === "stopped")
					? "stopped"
					: "done";
		if (agents.length === 1) {
			tasks.set(callId, { ...agents[0], id: callId, callId, state: isOver ? state : agents[0].state, actions: undefined });
			return true;
		}
		const inside = agents.map((agent) => {
			const inside = { ...agent, id: `${callId}/${agent.id}` };
			if (agent.run) targets.set(inside.id, { run: agent.run, steer: { id: agent.run } });
			inside.actions = agent.run && !isOver ? actionsOf(inside) : undefined;
			return inside;
		});
		tasks.set(callId, { id: callId, callId, title: names(agents), state, tasks: inside });
		return true;
	};

	/** What the session file says about the agents of before. */
	const readHistory = () => {
		const args = new Map<string, any>();
		for (const entry of ctx.sessionManager.getBranch()) {
			const message = entry.type === "message" ? entry.message : undefined;
			if (message?.role === "assistant") {
				for (const block of Array.isArray(message.content) ? message.content : []) {
					if (block?.type === "toolCall" && TOOLS.has(block.name)) args.set(block.id, block.arguments);
				}
			} else if (message?.role === "toolResult" && TOOLS.has(message.toolName)) {
				applyCall(message.toolCallId, args.get(message.toolCallId), message.details, true, message.isError === true);
			} else if (entry.type === "custom_message" && entry.customType === "subagent-notify") {
				for (const run of entry.details?.runs ?? []) applyNotice(run);
			}
		}
	};

	const applyNotice = (run: any) => {
		const call = calls.get(run?.runId);
		if (!call) return;
		const asked = askedFor(call.args);
		const children = Array.isArray(run.childRuns) ? run.childRuns : [];
		tasks.set(run.runId, {
			id: run.runId,
			title: run.agent || "subagent",
			description: asked.length === 1 ? asked[0] : undefined,
			state: stateOf(run.status) ?? "done",
			callId: call.callId,
			background: true,
			durationMs: count(run.durationMs),
			session: childSession(run.runId),
			tasks: children.map((child: any, index: number) => ({
				id: `${run.runId}/${child.workflowKey ?? child.runId ?? index}`,
				title: child.agent || child.workflowKey || "subagent",
				description: asked.length === children.length ? asked[place(child.workflowKey, index)] : undefined,
				state: stateOf(child.status) ?? "done",
				session: typeof child.runId === "string" ? childSession(child.runId) : undefined,
			})),
		});
	};

	const start = (next: any, isOther: boolean) => {
		stop(isOther);
		// A terminal would show the report as text.
		if (next.mode !== "rpc") return;
		ctx = next;
		readHistory();
		void read();
	};

	/** Forgets everything; with `clear` the app does, too. */
	const stop = (clear: boolean) => {
		session += 1;
		clearTimeout(timer);
		clearTimeout(updateTimer);
		timer = undefined;
		updateTimer = undefined;
		updates.clear();
		isReading = false;
		isStale = false;
		if (clear && ctx && shown) ctx.ui.setStatus(STATUS_KEY, undefined);
		shown = "";
		isThere = false;
		tasks = new Map();
		targets = new Map();
		calls = new Map();
		waited = new Map();
		waiting = new Map();
		nodes = new Map();
		ctx = undefined;
	};

	pi.on("session_start", (_event: unknown, next: any) => start(next, true));
	// The same session at another point: other calls, the same agents.
	pi.on("session_tree", (_event: unknown, next: any) => start(next, false));

	const unsubscribe = [
		pi.events.on(READY, change),
		pi.events.on("subagent:async-complete", complete),
		...CHANGES.map((name) => pi.events.on(name, change)),
		pi.events.on("pi-gpui:task-action", (order: any) => {
			if (order?.source !== "subagents") return;
			order.respond(obey(order));
		}),
	];
	pi.on("session_shutdown", () => {
		stop(true);
		for (const end of unsubscribe) end?.();
	});

	const obey = async (order: any) => {
		const target = targets.get(order.task);
		if (!target) throw new Error("This agent is not running any more.");
		if (order.action === "stop") {
			await request("stop", { id: target.run, ...(target.child && { childId: target.child }) });
		} else if (order.action === "steer" && target.steer) {
			const message = String(order.text ?? "").trim();
			if (!message) throw new Error("The message is empty.");
			await request("steer", { ...target.steer, message });
		} else {
			throw new Error(`This agent does not know "${order.action}".`);
		}
		change();
	};

	const applyUpdates = () => {
		updateTimer = undefined;
		for (const [callId, details] of updates) applyCall(callId, args.get(callId), details, false, false);
		updates.clear();
		report();
	};

	pi.on("tool_execution_start", (event: any) => {
		if (TOOLS.has(event.toolName)) args.set(event.toolCallId, event.args);
	});
	pi.on("tool_execution_update", (event: any) => {
		if (!ctx || !TOOLS.has(event.toolName)) return;
		updates.set(event.toolCallId, event.partialResult?.details);
		updateTimer ??= setTimeout(applyUpdates, REST_MS);
	});
	pi.on("tool_execution_end", (event: any) => {
		if (!ctx || !TOOLS.has(event.toolName)) return;
		updates.delete(event.toolCallId);
		applyCall(event.toolCallId, args.get(event.toolCallId), event.result?.details, true, event.isError === true);
		args.delete(event.toolCallId);
		report();
		change();
	});
}

const isLive = (state: State) => state === "pending" || state === "running" || state === "paused";

/** The words of pi-subagents, which has several for some. */
const stateOf = (state: unknown): State | undefined => {
	switch (state) {
		case "queued":
		case "pending":
			return "pending";
		case "running":
			return "running";
		case "paused":
			return "paused";
		case "complete":
		case "completed":
			return "done";
		case "failed":
		case "partial":
		case "rejected":
			return "failed";
		case "stopped":
			return "stopped";
		default:
			return undefined;
	}
};

const count = (value: unknown) => (typeof value === "number" && value > 0 ? Math.floor(value) : undefined);

const line = (...parts: unknown[]) => parts.filter((part) => typeof part === "string" && part).join(" ") || undefined;

/** The app shows a line of each; prompts and errors can be pages long. */
const short = ({ run: _, ...task }: Task): Task => ({
	...task,
	description: task.description?.slice(0, 400),
	activity: task.activity?.slice(0, 200),
	error: task.error?.slice(0, 400),
	tasks: task.tasks?.map(short),
});

const ended = (task: Task, state: State): Task => ({
	...task,
	state,
	activity: undefined,
	actions: [],
	tasks: task.tasks?.map((inside) => (isLive(inside.state) ? ended(inside, state) : inside)),
});

const names = (agents: Task[]) => {
	const known = [...new Set(agents.map((agent) => agent.title))];
	return known.length === 1 ? `${known[0]} × ${agents.length}` : known.join(", ");
};

/** The place of an agent in its call: pi-subagents names them `task-1`, `task-2`, … */
const place = (key: unknown, fallback: number) => {
	const number = /^task-(\d+)$/.exec(String(key));
	return number ? Number(number[1]) - 1 : fallback;
};

/** A run or a step of the status snapshot. */
const fromNode = (node: any): Task => {
	const { startedAt, endedAt, activity } = node;
	// A label that is only a number says nothing.
	const label = node.label === node.agent || place(node.label, -1) >= 0 ? undefined : node.label;
	return {
		id: node.id,
		title: node.agent && label ? `${node.agent}: ${label}` : (node.agent ?? label ?? "subagent"),
		state: stateOf(node.state) ?? "failed",
		activity: node.progressText ?? activity?.currentTool,
		toolCalls: count(activity?.toolCount),
		durationMs: startedAt && endedAt ? count(endedAt - startedAt) : undefined,
	};
};

/** The agents of a call the session waits for. `nodes` are runs from `status`. */
const agentsOf = (details: any, args: any, isOver: boolean, nodes: Map<string, any>): Task[] => {
	const asked = askedFor(args);
	const agents = new Map<number, Task>();
	const indexOf = (row: any, position: number) =>
		place(row?.workflowKey ?? row?.childId, typeof row?.index === "number" ? row.index : position);
	const add = (row: any, position: number, task: Partial<Task>) => {
		const index = indexOf(row, position);
		const before = agents.get(index);
		const title = row?.agent ?? before?.title;
		if (typeof title !== "string") return;
		const facts = Object.fromEntries(Object.entries(task).filter(([, value]) => value !== undefined));
		agents.set(index, {
			...(before ?? { state: "running" }),
			id: String(index),
			title,
			// The answer of a call hides what the agents were asked.
			description: asked[index],
			...facts,
		} as Task);
	};
	const children: any[] = details?.workflowChildren?.children ?? [];
	if (children.length > 0 && Array.isArray(args?.tasks)) {
		// Those that did not start yet are there, too.
		for (const [index, task] of args.tasks.entries()) {
			add({ agent: task?.agent, index }, index, { state: isOver ? "stopped" : "pending" });
		}
	}
	for (const [position, row] of children.entries()) {
		const node = nodes.get(row?.runId);
		const known = node && fromNode({ ...node.children?.[0], ...node });
		add({ agent: node?.label, ...row }, position, {
			state: stateOf(row?.state) ?? "running",
			activity: known?.activity,
			toolCalls: known?.toolCalls,
			durationMs: known?.durationMs,
			session: row?.sessionFile,
			run: row?.runId,
		});
	}
	for (const [position, row] of (details?.progress ?? []).entries()) {
		add(row, position, {
			state: stateOf(row.status) ?? "running",
			activity: row.progressText ?? line(row.currentTool, row.currentToolArgs),
			error: row.error,
			toolCalls: count(row.toolCount),
			tokens: count(row.tokens),
			durationMs: count(row.durationMs),
			session: row.sessionFile,
		});
	}
	for (const [position, row] of (details?.results ?? []).entries()) {
		const usage = row.usage ?? {};
		// While the call runs a row is there from the start, with no end yet.
		const isDone = isOver || !agents.has(indexOf(row, position));
		const state: State =
			row.stopped || row.interrupted || row.timedOut ? "stopped" : row.error || row.exitCode ? "failed" : "done";
		add(row, position, {
			state: isDone ? state : undefined,
			activity: isDone ? "" : undefined,
			error: row.error,
			toolCalls: count(row.progressSummary?.toolCount),
			tokens: count(row.progressSummary?.tokens) ?? count((usage.input ?? 0) + (usage.output ?? 0) + (usage.cacheRead ?? 0) + (usage.cacheWrite ?? 0)),
			durationMs: count(row.progressSummary?.durationMs),
			session: row.sessionFile,
		});
	}
	return [...agents.entries()].sort(([one], [other]) => one - other).map(([, agent]) => agent);
};

/** What the agents of a call were asked, in their order. */
const askedFor = (args: any): string[] => {
	if (typeof args?.task === "string") return [args.task];
	const list = args?.tasks ?? args?.options?.chain ?? args?.chain;
	if (!Array.isArray(list)) return [];
	return list.map((entry: any) => (typeof entry?.task === "string" ? entry.task : ""));
};
