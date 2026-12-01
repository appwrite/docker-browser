import { port } from "./config";
import {
	handleHealthRequest,
	handleReportsRequest,
	handleScreenshotsRequest,
	handleTestRequest,
} from "./routes";
import { Router } from "./utils/router";

// Lighthouse sends CDP commands from event listeners nobody awaits, so when
// Chromium closes mid-report (a memory budget restart, a crash) they reject
// outside any request. The report itself already fails; keep the server up.
process.on("unhandledRejection", (reason) => {
	console.error("Unhandled rejection:", reason);
});

const router = new Router();
router.add("POST", "/v1/screenshots", handleScreenshotsRequest);
router.add("POST", "/v1/reports", handleReportsRequest);
router.add("GET", "/v1/health", handleHealthRequest);
router.add("GET", "/v1/test", handleTestRequest);

const server = Bun.serve({
	port,
	fetch: (request) => router.handle(request),
});

console.log(`Server running on http://0.0.0.0:${server.port}`);
