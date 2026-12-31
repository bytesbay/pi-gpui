/**
 * Pi GPUI bridge.
 *
 * Pi GPUI loads this file with `pi --mode rpc --extension <path>` for its
 * own pi processes only; nothing is installed. It fills two gaps in pi's RPC
 * protocol:
 *
 * 1. Moving within the session tree: the app sends
 *    `/pi-gpui-navigate <entryId> [summarize]` as a prompt and reloads the
 *    transcript when pi answers "handled".
 * 2. Usage details for the context popover: the last turn's tokens, the
 *    prompt cache lifetime, whether the provider bills a subscription, and
 *    plan limits from provider response headers. They are published as JSON
 *    through `setStatus("pi-gpui:usage", ...)`, which RPC forwards.
 * 3. `/reload` as in pi's terminal: the app sends `/pi-gpui-reload` as a
 *    prompt, and pi answers "handled" once settings, extensions, skills,
 *    prompt templates and context files are loaded again.
 * 4. Live background-run status: pi-subagents fires `subagent:jobs-changed`
 *    while detached runs move. The bridge asks its in-process RPC for the
 *    async status snapshot and publishes the runs as JSON through
 *    `setStatus("pi-gpui:subagents", ...)`. The app shows them as a strip
 *    above the composer, with stop and steer controls that send pi-subagents'
 *    own slash commands.
 */
const STATUS_KEY = "pi-gpui:usage";
const LIVE_STATUS_KEY = "pi-gpui:subagents";

type PlanLimit = { windowMinutes: number; usedPercent: number; resetsAt?: number };

export default function (pi: any) {
	let limits: { provider: string; limits: PlanLimit[] } | undefined;

	pi.registerCommand("pi-gpui-navigate", {
		description: "Internal: used by Pi GPUI to move within the session tree",
		handler: async (args: string, ctx: any) => {
			const [targetId, mode] = args.trim().split(/\s+/);
			if (!targetId) return;
			await ctx.waitForIdle?.();
			await ctx.navigateTree(targetId, { summarize: mode === "summarize" });
		},
	});

	pi.registerCommand("pi-gpui-reload", {
		description: "Internal: used by Pi GPUI to reload pi's resources",
		handler: async (_args: string, ctx: any) => {
			await ctx.reload();
		},
	});

	const publish = (ctx: any) => {
		try {
			const model = ctx.model;
			if (!model || !ctx.hasUI) return;
			const branch = ctx.sessionManager.getBranch();
			const last = latestAssistantUsage(branch);
			let touchedAt: number | undefined;
			if (last && last.provider === model.provider && last.model === model.id) {
				touchedAt = last.at;
				for (const entry of branch) {
					if (entry.type !== "usage" || entry.kind !== "cache_warm" || entry.provider !== model.provider) continue;
					const at = Date.parse(entry.timestamp);
					if (Number.isFinite(at) && at > touchedAt) touchedAt = at;
				}
			}
			const retention = process.env.PI_CACHE_RETENTION === "long" ? "long" : "short";
			let subscription = model.provider === "kimi-coding";
			try {
				subscription ||= Boolean(ctx.modelRegistry?.isUsingOAuth?.(model));
			} catch {}
			ctx.ui.setStatus(
				STATUS_KEY,
				JSON.stringify({
					subscription,
					lastTurn: last?.counts,
					cacheSeconds: model.promptCache?.[retention],
					cacheTouchedAt: touchedAt,
					limits: limits && limits.provider === model.provider ? limits.limits : undefined,
				}),
			);
		} catch {}
	};

	// Live background-run status, published on pi-subagents' own events.
	let liveCtx: any;
	let liveUnsubs: Array<() => void> = [];
	let liveSeq = 0;
	let liveGen = 0;
	let liveTimer: ReturnType<typeof setTimeout> | undefined;

	const requestStatus = (): Promise<any> =>
		new Promise((resolve) => {
			const requestId = `pi-gpui-${(liveSeq += 1)}`;
			const finish = (data: unknown) => {
				clearTimeout(timer);
				unsubscribe();
				resolve(data);
			};
			const unsubscribe = pi.events.on(`subagents:rpc:v1:reply:${requestId}`, (raw: any) => {
				if (raw && raw.requestId === requestId) finish(raw.success ? raw.data : undefined);
			});
			const timer = setTimeout(() => finish(undefined), 5000);
			pi.events.emit("subagents:rpc:v1:request", {
				version: 1,
				requestId,
				method: "status",
				params: {},
			});
		});

	const publishLive = async (ctx: any) => {
		const gen = (liveGen += 1);
		try {
			const data = await requestStatus();
			// A timeout or a failed reply resolves undefined: publishing an
			// empty list for it would tell the app every run had ended.
			if (data === undefined) return;
			const runs = data?.asyncSnapshot?.runs;
			if (!Array.isArray(runs)) return;
			// A newer request, or a shutdown, happened while this one waited.
			if (gen !== liveGen) return;
			// The projection's caps report what they dropped; the app reads a
			// truncated list as untrustworthy for ending runs.
			const omitted = data?.asyncSnapshot?.omitted ?? null;
			ctx.ui.setStatus(
				LIVE_STATUS_KEY,
				JSON.stringify({ version: 1, runs, omitted }),
			);
		} catch {}
	};

	// Debounces the trigger; publishLive's generation counter drops replies
	// that arrive out of order or after a newer request was issued.
	const scheduleLive = (ctx: any) => {
		if (liveTimer) clearTimeout(liveTimer);
		liveTimer = setTimeout(() => {
			liveTimer = undefined;
			void publishLive(ctx);
		}, 250);
	};

	// Subscription is idempotent: session_shutdown tears it down, and a
	// shutdown path that ever runs without pi re-executing the extension
	// would otherwise leave live status silent for the process lifetime.
	const ensureLiveListeners = () => {
		if (liveUnsubs.length) return;
		liveUnsubs.push(
			pi.events.on("subagents:rpc:v1:ready", () => {
				if (liveCtx) scheduleLive(liveCtx);
			}),
			pi.events.on("subagent:jobs-changed", () => {
				if (liveCtx) scheduleLive(liveCtx);
			}),
		);
	};
	ensureLiveListeners();

	pi.on("session_shutdown", () => {
		for (const unsubscribe of liveUnsubs) unsubscribe();
		liveUnsubs = [];
		if (liveTimer) clearTimeout(liveTimer);
		liveTimer = undefined;
		// Anything still awaiting its reply must not republish after this.
		// The app keeps the last snapshot when a status is unparseable by
		// design, so clearing the status here would do nothing; the next
		// session_start re-subscribes and republishes.
		liveGen += 1;
		liveCtx = undefined;
	});

	pi.on("session_start", (_event: unknown, ctx: any) => {
		publish(ctx);
		ensureLiveListeners();
		liveCtx = ctx;
		scheduleLive(ctx);
	});
	pi.on("model_select", (_event: unknown, ctx: any) => publish(ctx));
	pi.on("agent_settled", (_event: unknown, ctx: any) => publish(ctx));
	pi.on("after_provider_response", (event: any, ctx: any) => {
		const provider = ctx.model?.provider;
		if (!provider || event.status < 200 || event.status >= 300) return;
		const parsed = parsePlanLimits(event.headers ?? {});
		if (parsed.length === 0) return;
		limits = { provider, limits: parsed };
		publish(ctx);
	});
}

function latestAssistantUsage(branch: any[]) {
	for (let index = branch.length - 1; index >= 0; index -= 1) {
		const entry = branch[index];
		if (entry?.type !== "message" || entry.message?.role !== "assistant") continue;
		const message = entry.message;
		if (message.stopReason === "aborted" || message.stopReason === "error") continue;
		const { input = 0, output = 0, cacheRead = 0, cacheWrite = 0 } = message.usage ?? {};
		if (input + output + cacheRead + cacheWrite === 0) continue;
		return {
			counts: { input, output, cacheRead, cacheWrite },
			provider: message.provider,
			model: message.model,
			at: message.timestamp,
		};
	}
	return undefined;
}

/** Subscription limits: ChatGPT (Codex) and Claude unified rate-limit headers. */
function parsePlanLimits(raw: Record<string, string>): PlanLimit[] {
	const headers = new Map(Object.entries(raw).map(([name, value]) => [name.toLowerCase(), value]));
	const number = (name: string) => {
		const value = headers.get(name);
		if (value === undefined || value.trim() === "") return undefined;
		const parsed = Number(value);
		return Number.isFinite(parsed) ? parsed : undefined;
	};
	const limits: PlanLimit[] = [];
	for (const slot of ["primary", "secondary"]) {
		const windowMinutes = number(`x-codex-${slot}-window-minutes`);
		const usedPercent = number(`x-codex-${slot}-used-percent`);
		if (!windowMinutes || usedPercent === undefined) continue;
		const resetAt = number(`x-codex-${slot}-reset-at`);
		const resetAfter = number(`x-codex-${slot}-reset-after-seconds`);
		const resetsAt = resetAt ? resetAt * 1000 : resetAfter ? Date.now() + resetAfter * 1000 : undefined;
		limits.push({ windowMinutes, usedPercent, resetsAt });
	}
	for (const [slot, windowMinutes] of [["5h", 300], ["7d", 10080]] as const) {
		const utilization = number(`anthropic-ratelimit-unified-${slot}-utilization`);
		if (utilization === undefined) continue;
		const reset = number(`anthropic-ratelimit-unified-${slot}-reset`);
		limits.push({ windowMinutes, usedPercent: utilization * 100, resetsAt: reset ? reset * 1000 : undefined });
	}
	return limits;
}
