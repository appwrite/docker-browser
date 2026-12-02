import type { BrowserContext, BrowserContextOptions } from "playwright-core";
import { defaultContext, getBrowser } from "../config";
import { lighthouseSchema } from "../schemas";
import {
	BlockedNavigationError,
	type EgressGuard,
	startEgressGuard,
	watchNavigations,
} from "../utils/egress.js";
import {
	type Capture,
	MEMORY_BUDGET_EXCEEDED,
	memoryGuard,
} from "../utils/memory.js";
import { assertAllowedUrl } from "../utils/ssrf.js";

const AUDIT_TIMEOUT_MS = 120_000;
const AUDIT_SCRIPT = new URL("../audit.ts", import.meta.url).pathname;

export async function handleReportsRequest(req: Request): Promise<Response> {
	let context: BrowserContext | undefined;
	let guard: EgressGuard | undefined;
	let capture: Capture | undefined;
	let audit: Bun.Subprocess | undefined;

	try {
		const json = await req.json();
		const body = lighthouseSchema.parse(json);

		// Fails fast with a clear error; the egress guard below is what enforces
		// the policy on every connection the browser makes.
		await assertAllowedUrl(body.url);

		guard = await startEgressGuard();

		// Build context options
		const contextOptions: BrowserContextOptions = {
			...defaultContext,
			colorScheme: body.theme,
			proxy: { server: guard.server, bypass: guard.bypass },
		};

		// Add optional context options
		if (body.userAgent) contextOptions.userAgent = body.userAgent;
		if (body.locale) contextOptions.locale = body.locale;
		if (body.timezoneId) contextOptions.timezoneId = body.timezoneId;

		const browser = await getBrowser();
		context = await browser.newContext(contextOptions);
		capture = memoryGuard.track(context);

		// Grant permissions if specified
		if (body.permissions && body.permissions.length > 0) {
			await context.grantPermissions(body.permissions, { origin: body.url });
		}

		const page = await context.newPage();
		const navigations = watchNavigations(page, guard);
		const targetOrigin = new URL(body.url).origin;

		// Override headers only for the target origin
		await page.route("**/*", async (route, request) => {
			if (body.headers && new URL(request.url()).origin === targetOrigin) {
				return await route.continue({
					headers: {
						...request.headers(),
						...body.headers,
					},
				});
			}

			return await route.continue({ headers: request.headers() });
		});

		try {
			await page.goto(body.url, {
				waitUntil: body.waitUntil,
				timeout: body.timeout,
			});
		} catch (error) {
			navigations.assertAllowed();
			throw error;
		}

		navigations.assertAllowed();

		// Use custom thresholds if provided, otherwise use defaults
		const thresholds = body.thresholds || {
			"best-practices": 0,
			accessibility: 0,
			performance: 0,
			pwa: 0,
			seo: 0,
		};

		// Chromium closing under Lighthouse or a page that never goes idle can
		// leave the audit hanging, so it gets a deadline and dies with the tab.
		const child = Bun.spawn(["bun", AUDIT_SCRIPT], {
			stdin: new TextEncoder().encode(
				JSON.stringify({
					url: page.url(),
					viewport: body.viewport,
					thresholds,
					formats: { html: body.html, json: body.json, csv: body.csv },
				}),
			),
			stdout: "pipe",
			stderr: "pipe",
			timeout: AUDIT_TIMEOUT_MS,
		});
		audit = child;
		let closed = false;
		const kill = () => {
			closed = true;
			child.kill();
		};
		context.once("close", kill);

		const [report, stderr, code] = await Promise.all([
			new Response(child.stdout).text(),
			new Response(child.stderr).text(),
			child.exited,
		]);
		context.off("close", kill);

		if (code !== 0) {
			if (closed) throw new Error("Chromium closed during the report.");
			if (child.signalCode) throw new Error("Report timed out.");
			throw new Error(lastLine(stderr) || "Report failed.");
		}

		// Lighthouse reloads the page itself, so check what that navigation did.
		navigations.assertAllowed();

		return new Response(report, {
			headers: { "Content-Type": "application/json" },
		});
	} catch (error) {
		if (capture?.exceeded) {
			return new Response(JSON.stringify({ error: MEMORY_BUDGET_EXCEEDED }), {
				status: 507,
				headers: { "Content-Type": "application/json" },
			});
		}

		const message = error instanceof Error ? error.message : "Unknown error";
		return new Response(JSON.stringify({ error: message }), {
			status: error instanceof BlockedNavigationError ? 403 : 400,
			headers: { "Content-Type": "application/json" },
		});
	} finally {
		audit?.kill();
		capture?.release();
		await context?.close().catch(() => {});
		guard?.close();
	}
}

function lastLine(text: string): string {
	return text.trim().split("\n").pop() ?? "";
}
