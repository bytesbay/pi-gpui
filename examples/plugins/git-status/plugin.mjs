// Pi GPUI plugin: shows the git branch of the active project in the title
// bar, with `*` when the working tree has changes.
//
// Protocol (docs/PLUGINS.md): with the `sessions` permission we subscribe to
// all sessions. `session.state` arrives when a session opens or its title,
// file or running state changes. A run that ends is when the agent may have
// changed files, so that is when we read git again. Nothing polls.
import { execFile } from "node:child_process";
import readline from "node:readline";

const STATUS_ID = "branch";

const write = (message) => process.stdout.write(`${JSON.stringify(message)}\n`);
const send = (method, params = {}) => write({ method, params });

/** Requests we wait an answer for: id → what to do with the result. */
const requests = new Map();
let nextRequestId = 1;
function request(method, params, onResult) {
	const id = nextRequestId++;
	requests.set(id, onResult);
	write({ id, method, params });
}

/** Open sessions: id → project folder. */
const sessions = new Map();
/** The project whose branch the title bar shows. */
let project = null;
/** The text in the title bar, so only changes are sent. */
let shown = null;
let reading = false;
let readAgain = false;

/** Reads `branch` or `branch *` for a folder, or null when it is not a git repository. */
function readBranch(folder, done) {
	execFile(
		"git",
		["--no-optional-locks", "status", "--porcelain=v2", "--branch"],
		{ cwd: folder, encoding: "utf8", timeout: 10_000, maxBuffer: 64 * 1024 * 1024 },
		(error, stdout) => {
			if (error) {
				done(null);
				return;
			}
			let head = "";
			let commit = "";
			let dirty = false;
			for (const line of stdout.split("\n")) {
				if (line.startsWith("# branch.head ")) {
					head = line.slice("# branch.head ".length);
				} else if (line.startsWith("# branch.oid ")) {
					commit = line.slice("# branch.oid ".length);
				} else if (line && !line.startsWith("#")) {
					dirty = true;
				}
			}
			const branch = head === "(detached)" ? commit.slice(0, 7) : head;
			done(dirty ? `${branch} *` : branch);
		},
	);
}

function show(text) {
	if (text === shown) {
		return;
	}
	shown = text;
	if (text) {
		send("status.set", { id: STATUS_ID, text });
	} else {
		send("status.clear", { id: STATUS_ID });
	}
}

/** Reads git for the current project; a change during a read reads again. */
function refresh() {
	if (reading) {
		readAgain = true;
		return;
	}
	if (!project) {
		show(null);
		return;
	}
	reading = true;
	const folder = project;
	readBranch(folder, (text) => {
		reading = false;
		if (readAgain || folder !== project) {
			readAgain = false;
			refresh();
			return;
		}
		show(text);
	});
}

/** Follows the session shown in the window, from the open sessions the app lists. */
function followActiveSession() {
	request("sessions.list", { limit: 1 }, (result) => {
		sessions.clear();
		for (const session of result.open ?? []) {
			sessions.set(session.id, session.workspace);
		}
		const active = (result.open ?? []).find((session) => session.active);
		project = active?.workspace ?? result.open?.[0]?.workspace ?? null;
		refresh();
	});
}

function onSessionState(session) {
	sessions.set(session.id, session.workspace);
	// A session that just opened is reported before the window shows it, so
	// the first one counts too.
	if ((session.active || !project) && session.workspace !== project) {
		project = session.workspace;
		refresh();
	} else if (session.workspace === project && !session.running) {
		refresh();
	}
}

const input = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on("line", (line) => {
	let message;
	try {
		message = JSON.parse(line);
	} catch {
		return;
	}
	if (message.id !== undefined && !message.method) {
		const onResult = requests.get(message.id);
		requests.delete(message.id);
		if (message.error) {
			send("log", { message: `git-status: ${message.error.message}` });
		} else {
			onResult?.(message.result ?? {});
		}
		return;
	}
	const params = message.params ?? {};
	switch (message.method) {
		case "initialize":
			request("sessions.subscribe", { session: "*" }, () => followActiveSession());
			break;
		case "session.state":
			onSessionState(params.session ?? {});
			break;
		case "session.closed":
			sessions.delete(params.session);
			if (![...sessions.values()].includes(project)) {
				followActiveSession();
			}
			break;
	}
});
input.on("close", () => process.exit(0));
