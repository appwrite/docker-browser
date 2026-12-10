// Runs one Lighthouse audit and exits. Lighthouse keeps each trace in
// module-level state, so auditing in the server process grows it with every
// report; a process per report hands all of that back when it exits.
import { playAudit } from "playwright-lighthouse";
import { lighthouseConfigs } from "./lighthouse";

const input = await Bun.stdin.json();

const results = await playAudit({
	reports: { formats: input.formats },
	config: lighthouseConfigs[input.viewport as keyof typeof lighthouseConfigs],
	url: input.url,
	port: input.port ?? 9222,
	thresholds: input.thresholds,
	disableLogs: true,
});

const report = Array.isArray(results.report)
	? results.report.join("")
	: results.report;
await Bun.write(Bun.stdout, report);
process.exit(0);
