import type { BrowserContext, BrowserContextOptions } from "playwright-core";
import { playAudit } from "playwright-lighthouse";
import { defaultContext, getBrowser, lighthouseConfigs } from "../config";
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

export async function handleReportsRequest(req: Request): Promise<Response> {
	let context: BrowserContext | undefined;
	let guard: EgressGuard | undefined;
	let capture: Capture | undefined;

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

		// Lighthouse never settles when Chromium closes under it, and can stall on
		// a page that never goes idle, so the audit gets a deadline of its own.
		const closed = new Promise<never>((_, reject) => {
			context?.once("close", () =>
				reject(new Error("Chromium closed during the report.")),
			);
		});
		let timer: ReturnType<typeof setTimeout> | undefined;
		const stalled = new Promise<never>((_, reject) => {
			timer = setTimeout(
				() => reject(new Error("Report timed out.")),
				AUDIT_TIMEOUT_MS,
			);
		});

		const audit = playAudit({
			reports: {
				formats: {
					html: body.html,
					json: body.json,
					csv: body.csv,
				},
			},
			config: lighthouseConfigs[body.viewport],
			page: page,
			port: 9222,
			thresholds,
		});

		// Whichever loses the race settles later with nobody awaiting it.
		for (const pending of [audit, closed]) pending.catch(() => {});

		const results = await Promise.race([audit, closed, stalled]).finally(() =>
			clearTimeout(timer),
		);

		// Lighthouse reloads the page itself, so check what that navigation did.
		navigations.assertAllowed();

		const report = Array.isArray(results.report)
			? results.report.join("")
			: results.report;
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
		capture?.release();
		await context?.close().catch(() => {});
		guard?.close();
	}
}
