// node --test tests/plugins/subagents.test.mjs
//
// The extension with made-up events of pi-subagents 0.91: no agent is started.
import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import extension from "../../plugins/subagents/pi-extension.ts";

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** pi with this extension and, unless `alone`, a pi-subagents that answers. */
function start({ alone = false, branch = [], file, mode = "rpc" } = {}) {
	const bus = new EventEmitter();
	const handlers = new Map();
	const reports = [];
	const world = { snapshot: { version: 1, runs: [], omitted: { runs: 0 } }, requests: [], refuse: undefined };
	const events = {
		emit: (name, data) => bus.emit(name, data),
		on: (name, handler) => {
			bus.on(name, handler);
			return () => bus.off(name, handler);
		},
	};
	if (!alone) {
		events.on("subagents:rpc:v1:request", async (request) => {
			world.requests.push(request);
			await sleep(world.delay ?? 0);
			const answer = world.refuse && request.method !== "status"
				? { success: false, error: { message: world.refuse } }
				: { success: true, data: { asyncSnapshot: structuredClone(world.snapshot) } };
			events.emit(`subagents:rpc:v1:reply:${request.requestId}`, answer);
		});
	}
	const ctx = {
		mode,
		sessionManager: { getSessionFile: () => file, getBranch: () => branch },
		ui: { setStatus: (key, text) => reports.push([key, text && JSON.parse(text)]) },
	};
	extension({ events, on: (name, handler) => handlers.set(name, handler) });
	const fire = (name, event = {}) => handlers.get(name)?.(event, ctx);
	fire("session_start");
	return {
		world,
		reports,
		events,
		fire,
		ctx,
		last: () => reports.at(-1)?.[1]?.tasks,
		order: (order) => new Promise((done, fail) => {
			events.emit("pi-gpui:task-action", { source: "subagents", ...order, respond: (answer) => answer.then(done, fail) });
		}),
	};
}

const run = (id, state = "running", more = {}) => ({ id, kind: "subagent", label: "scout", state, ...more });
const call = (id, args, name = "subagent") => ({
	type: "message",
	message: { role: "assistant", content: [{ type: "toolCall", id, name, arguments: args }] },
});
const result = (id, details, more = {}) => ({
	type: "message",
	message: { role: "toolResult", toolCallId: id, toolName: "subagent", details, ...more },
});

test("without pi-subagents nothing is reported", async () => {
	const pi = start({ alone: true, branch: [call("c", { task: "x" }), result("c", { results: [{ agent: "scout" }] })] });
	pi.events.emit("subagent:jobs-changed", {});
	await sleep(400);
	assert.deepEqual(pi.reports, []);
	pi.fire("session_shutdown");
	const terminal = start({ mode: "tui" });
	await sleep(50);
	assert.deepEqual(terminal.reports, []);
	assert.deepEqual(terminal.world.requests, []);
});

test("agents in the background run at once and end one by one", async () => {
	const pi = start();
	await sleep(20);
	assert.deepEqual(pi.last(), []);
	for (const [id, asked] of [["one", "Find it"], ["two", "Fix it"]]) {
		pi.fire("tool_execution_start", { toolName: "subagent", toolCallId: `call-${id}`, args: { agent: "scout", task: asked } });
		pi.fire("tool_execution_end", { toolName: "subagent", toolCallId: `call-${id}`, result: { details: { asyncId: id, results: [] } } });
	}
	pi.world.snapshot.runs = [
		run("two", "queued"),
		run("one", "running", { startedAt: 1, activity: { currentTool: "read", toolCount: 3 } }),
	];
	await sleep(400);
	const [one, two] = pi.last();
	assert.deepEqual([one.id, one.callId, one.description, one.state], ["one", "call-one", "Find it", "running"]);
	assert.deepEqual([one.activity, one.toolCalls, one.background], ["read", 3, true]);
	assert.deepEqual(one.actions.map((action) => action.kind), ["message", "stop"]);
	assert.deepEqual([two.callId, two.state, two.actions.map((action) => action.kind)], ["call-two", "pending", ["stop"]]);

	pi.world.snapshot.runs = [run("two"), run("one", "complete", { startedAt: 1_000, endedAt: 5_000 })];
	pi.events.emit("subagent:jobs-changed", {});
	await sleep(400);
	assert.deepEqual(pi.last().map((task) => [task.state, task.durationMs, task.actions.length]), [["done", 4_000, 0], ["running", undefined, 2]]);

	// It failed, and pi-subagents forgot it before anyone asked again.
	pi.world.snapshot.runs = [];
	pi.events.emit("subagent:async-complete", { runId: "two", state: "failed", success: false });
	await sleep(400);
	assert.deepEqual(pi.last().map((task) => task.state), ["done", "failed"]);
	pi.fire("session_shutdown");
	assert.deepEqual(pi.reports.at(-1), ["pi-gpui:tasks:subagents", undefined]);
});

test("a cut or a missing answer ends no agent", async () => {
	const pi = start();
	pi.world.snapshot.runs = [run("one")];
	await sleep(400);
	pi.world.snapshot = { version: 1, runs: [], omitted: { runs: 1 } };
	pi.events.emit("subagent:jobs-changed", {});
	await sleep(400);
	assert.equal(pi.last()[0].state, "running");
	pi.world.snapshot = { version: 2, runs: [] };
	pi.events.emit("subagent:jobs-changed", {});
	await sleep(400);
	assert.equal(pi.last()[0].state, "running");
	pi.world.snapshot = { version: 1, runs: [], omitted: { runs: 0 } };
	pi.events.emit("subagent:jobs-changed", {});
	await sleep(400);
	assert.equal(pi.last()[0].state, "stopped");
	pi.fire("session_shutdown");
});

test("agents of a workflow are stopped and told things one by one", async () => {
	const pi = start();
	pi.world.snapshot.runs = [
		run("flow", "running", {
			kind: "workflow",
			label: "workflow",
			children: [
				{ id: "review", kind: "step", label: "reviewer", agent: "reviewer", state: "running", runId: "child-1" },
				{ id: "step:1", kind: "step", label: "worker", agent: "worker", state: "running" },
				{ id: "host", kind: "host-step", label: "ci", state: "running" },
			],
		}),
	];
	await sleep(400);
	const [flow] = pi.last();
	assert.deepEqual(flow.tasks.map((task) => task.id), ["flow/review", "flow/step:1"]);
	assert.deepEqual(flow.actions.map((action) => action.id), ["stop"]);
	await pi.order({ task: "flow/review", action: "steer", text: " Look at the tests\nfirst " });
	await pi.order({ task: "flow/step:1", action: "steer", text: "Go on" });
	await pi.order({ task: "flow/review", action: "stop" });
	await pi.order({ task: "flow", action: "stop" });
	const orders = pi.world.requests.filter((request) => request.method !== "status").map(({ method, params }) => [method, params]);
	assert.deepEqual(orders, [
		["steer", { id: "child-1", message: "Look at the tests\nfirst" }],
		["steer", { id: "flow", index: 1, message: "Go on" }],
		["stop", { id: "flow", childId: "review" }],
		["stop", { id: "flow" }],
	]);
	await assert.rejects(pi.order({ task: "somebody", action: "stop" }), /not running/);
	await assert.rejects(pi.order({ task: "flow/review", action: "steer", text: "  " }), /empty/);
	pi.world.refuse = "Async run is complete.";
	await assert.rejects(pi.order({ task: "flow", action: "stop" }), /is complete/);
	pi.fire("session_shutdown");
});

test("agents the session waits for show in their call", async () => {
	const pi = start();
	await sleep(20);
	const args = { tasks: [{ agent: "scout", task: "Find" }, { agent: "scout", task: "Read" }] };
	pi.fire("tool_execution_start", { toolName: "subagent", toolCallId: "c", args });
	const progress = [
		{ index: 0, agent: "scout", status: "completed", toolCount: 2, tokens: 500 },
		{ index: 1, agent: "scout", status: "running", currentTool: "bash", currentToolArgs: "ls", sessionFile: "/s/1.jsonl" },
	];
	const results = [{ index: 0, agent: "scout", exitCode: 0 }, { index: 1, agent: "scout" }];
	pi.fire("tool_execution_update", { toolName: "subagent", toolCallId: "c", partialResult: { details: { progress, results } } });
	await sleep(400);
	let [task] = pi.last();
	assert.deepEqual([task.title, task.state, task.callId, task.background], ["scout × 2", "running", "c", undefined]);
	assert.deepEqual(task.tasks.map(({ state, description, activity }) => [state, description, activity]), [
		["done", "Find", undefined],
		["running", "Read", "bash ls"],
	]);
	results[1] = { index: 1, agent: "scout", exitCode: 1, error: "No balance" };
	pi.fire("tool_execution_end", { toolName: "subagent", toolCallId: "c", result: { details: { progress: [], results } } });
	[task] = pi.last();
	assert.deepEqual([task.state, task.tasks[0].state, task.tasks[1].error], ["failed", "done", "No balance"]);
	// Asking for the list of agents starts none.
	pi.fire("tool_execution_end", { toolName: "subagent", toolCallId: "d", result: { details: { mode: "management", results: [] } } });
	assert.equal(pi.last().length, 1);
	pi.fire("session_shutdown");
});

test("agents a call runs in the background and waits for stay in their call", async () => {
	const pi = start();
	await sleep(20);
	// As pi-subagents 0.91 reports `async: false` with several tasks.
	const args = { async: false, tasks: [{ agent: "scout", task: "Find" }, { agent: "reviewer", task: "Review" }] };
	const update = (children) =>
		pi.fire("tool_execution_update", {
			toolName: "subagent",
			toolCallId: "c",
			partialResult: { details: { mode: "workflow", runId: "c", results: [], workflowChildren: { children } } },
		});
	pi.fire("tool_execution_start", { toolName: "subagent", toolCallId: "c", args });
	pi.world.snapshot.runs = [
		run("run-1", "running", { activity: { currentTool: "bash", toolCount: 3 }, children: [{ id: "step:0", agent: "scout", label: "scout", state: "running" }] }),
	];
	pi.events.emit("subagent:jobs-changed", {});
	update([{ childId: "task-1", state: "running", runId: "run-1", agent: "scout", sessionFile: "/s/1.jsonl" }]);
	await sleep(600);
	assert.equal(pi.last().length, 1);
	let [task] = pi.last();
	assert.deepEqual([task.id, task.title, task.state], ["c", "scout, reviewer", "running"]);
	assert.deepEqual(task.tasks.map(({ title, state, activity, toolCalls, description }) => [title, state, activity, toolCalls, description]), [
		["scout", "running", "bash", 3, "Find"],
		["reviewer", "pending", undefined, undefined, "Review"],
	]);
	assert.ok(!JSON.stringify(task).includes('"run"'));
	await pi.order({ task: "c/0", action: "steer", text: "Hurry" });
	await pi.order({ task: "c/0", action: "stop" });
	const orders = pi.world.requests.filter((request) => request.method !== "status").map(({ method, params }) => [method, params]);
	assert.deepEqual(orders, [["steer", { id: "run-1", message: "Hurry" }], ["stop", { id: "run-1" }]]);
	// The agent is not named any more at the end, and both rows have index 0.
	update([{ childId: "task-1", state: "completed", runId: "run-1" }, { childId: "task-2", state: "running", runId: "run-2" }]);
	await sleep(400);
	assert.deepEqual(pi.last()[0].tasks.map((inside) => [inside.title, inside.state]), [["scout", "done"], ["reviewer", "running"]]);
	const results = [
		{ index: 0, agent: "scout", exitCode: 0, workflowKey: "task-1", runId: "run-1", usage: { input: 8 } },
		{ index: 0, agent: "reviewer", exitCode: 0, workflowKey: "task-2", runId: "run-2", usage: { input: 9 } },
	];
	pi.fire("tool_execution_end", { toolName: "subagent", toolCallId: "c", result: { details: { mode: "workflow", results } } });
	[task] = pi.last();
	assert.deepEqual([task.state, ...task.tasks.map((inside) => [inside.title, inside.state, inside.tokens])], ["done", ["scout", "done", 8], ["reviewer", "done", 9]]);
	assert.ok(task.tasks.every((inside) => !inside.actions?.length));
	pi.world.snapshot.runs = [run("run-2", "complete"), run("run-1", "complete")];
	pi.events.emit("subagent:jobs-changed", {});
	await sleep(400);
	assert.equal(pi.last().length, 1);
	pi.fire("session_shutdown");
});

test("a saved session brings its agents back", async () => {
	const home = mkdtempSync(join(tmpdir(), "pi-gpui-subagents-"));
	const file = join(home, "me.jsonl");
	for (const attempt of ["run-0", "run-1"]) {
		mkdirSync(join(home, "me", "one", attempt), { recursive: true });
		writeFileSync(join(home, "me", "one", attempt, "session.jsonl"), "");
	}
	const branch = [
		call("a", { agent: "scout", task: "Find it" }),
		result("a", { mode: "single", asyncId: "one", results: [] }),
		call("b", { agent: "worker", task: "Fix it" }),
		result("b", { mode: "single", results: [{ index: 0, agent: "worker", exitCode: 0, usage: { input: 10, output: 5 } }] }),
		call("e", { agent: "worker", task: "Never known how it ended" }),
		result("e", { mode: "single", asyncId: "lost", results: [] }),
		{ type: "custom_message", customType: "subagent-notify", details: { runs: [{ runId: "one", agent: "scout", status: "completed", durationMs: 900 }] } },
	];
	const pi = start({ branch, file });
	await sleep(50);
	const tasks = pi.last();
	assert.deepEqual(tasks.map((task) => [task.callId, task.title, task.state, task.description]), [
		["b", "worker", "done", "Fix it"],
		["a", "scout", "done", "Find it"],
	]);
	assert.equal(tasks[1].session, join(home, "me", "one", "run-1", "session.jsonl"));
	assert.equal(tasks[0].tokens, 15);
	pi.fire("session_shutdown");
	rmSync(home, { recursive: true });
});

test("another session starts empty, also when an old answer is late", async () => {
	const pi = start();
	pi.world.snapshot.runs = [run("old")];
	await sleep(400);
	assert.equal(pi.last().length, 1);
	pi.world.delay = 150;
	pi.events.emit("subagent:jobs-changed", {});
	await sleep(300);
	// The request is on its way now.
	pi.fire("session_start");
	assert.deepEqual(pi.reports.at(-1), ["pi-gpui:tasks:subagents", undefined]);
	pi.world.snapshot = { version: 1, runs: [], omitted: { runs: 0 } };
	await sleep(500);
	assert.deepEqual(pi.last(), []);
	pi.fire("session_shutdown");
});

test("a report stays small", async () => {
	const pi = start();
	await sleep(20);
	for (let index = 0; index < 100; index += 1) {
		const toolCallId = `c${index}`;
		pi.fire("tool_execution_start", { toolName: "subagent", toolCallId, args: { task: "x".repeat(20_000) } });
		pi.fire("tool_execution_end", { toolName: "subagent", toolCallId, result: { details: { results: [{ agent: "scout" }] } } });
	}
	assert.equal(pi.last().length, 60);
	assert.equal(pi.last().at(-1).callId, "c99");
	assert.ok(JSON.stringify(pi.last()).length < 64 * 1024);
	pi.fire("session_shutdown");
});
