import { afterAll, beforeAll, describe, expect, test } from "bun:test";

const IMAGE = "appwrite/browser:local";
const NAME = "appwrite-browser-idle-sleep";
const PORT = 3002;
const BASE_URL = `http://localhost:${PORT}`;

const imageBuilt = Bun.spawnSync(["docker", "image", "inspect", IMAGE]).success;

describe.skipIf(!imageBuilt)("E2E Tests - idle sleep", () => {
	beforeAll(async () => {
		Bun.spawnSync(["docker", "rm", "-f", NAME]);
		Bun.spawnSync([
			"docker",
			"run",
			"-d",
			"--name",
			NAME,
			"-e",
			"BROWSER_IDLE_TIMEOUT_MS=2000",
			"-p",
			`${PORT}:3000`,
			IMAGE,
		]);

		const deadline = Date.now() + 30_000;
		while (Date.now() < deadline) {
			const health = await fetch(`${BASE_URL}/v1/health`).catch(() => null);
			if (health?.ok) return;
			await Bun.sleep(250);
		}
		throw new Error("Idle sleep container did not become healthy.");
	}, 60_000);

	afterAll(() => {
		Bun.spawnSync(["docker", "rm", "-f", NAME]);
	});

	test("sleeps Chromium after idle timeout, stays healthy, and wakes cleanly", async () => {
		// Starts asleep with no Chromium running.
		const initialHealth = await fetch(`${BASE_URL}/v1/health`);
		expect(initialHealth.status).toBe(200);

		const initialPid = Bun.spawnSync([
			"docker",
			"exec",
			NAME,
			"sh",
			"-c",
			"pidof headless-shell || true",
		])
			.stdout.toString()
			.trim();
		expect(initialPid).toBe("");

		// First capture wakes Chromium.
		const first = await fetch(`${BASE_URL}/v1/screenshots`, {
			method: "POST",
			headers: { "Content-Type": "application/json" },
			body: JSON.stringify({ url: "https://example.com" }),
		});
		expect(first.status).toBe(200);

		const awakePid = Bun.spawnSync([
			"docker",
			"exec",
			NAME,
			"sh",
			"-c",
			"pidof headless-shell || true",
		])
			.stdout.toString()
			.trim();
		expect(awakePid).not.toBe("");

		// After idle timeout, Chromium exits and health stays 200.
		const deadline = Date.now() + 10_000;
		let sleepingPid = awakePid;
		while (sleepingPid !== "" && Date.now() < deadline) {
			await Bun.sleep(300);
			sleepingPid = Bun.spawnSync([
				"docker",
				"exec",
				NAME,
				"sh",
				"-c",
				"pidof headless-shell || true",
			])
				.stdout.toString()
				.trim();
		}
		expect(sleepingPid).toBe("");

		const sleepingHealth = await fetch(`${BASE_URL}/v1/health`);
		expect(sleepingHealth.status).toBe(200);

		// Subsequent capture wakes Chromium cleanly.
		const second = await fetch(`${BASE_URL}/v1/screenshots`, {
			method: "POST",
			headers: { "Content-Type": "application/json" },
			body: JSON.stringify({ url: "https://example.com" }),
		});
		expect(second.status).toBe(200);
	}, 60_000);
});
