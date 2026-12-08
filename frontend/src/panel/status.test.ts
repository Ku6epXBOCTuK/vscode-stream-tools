import { describe, expect, it } from "vitest";
import { statusView } from "./status";

function base() {
	return {
		offline: false,
		authenticated: true,
		eventsub: "connected" as const,
		helix: "ok" as const,
		sseLive: true,
		connected: true,
	};
}

describe("statusView", () => {
	it("is ok when both transports work", () => {
		expect(statusView(base())).toEqual({ state: "ok", label: "", retry: false });
	});

	it("names a failed helix without offering an SSE reconnect", () => {
		expect(statusView({ ...base(), helix: "failed", connected: false })).toEqual({
			state: "warn",
			label: "Sending messages is unavailable",
			retry: false,
		});
	});

	it("offers a reconnect when the event stream is down", () => {
		expect(statusView({ ...base(), eventsub: "offline", connected: false })).toEqual(
			{
				state: "warn",
				label: "",
				retry: true,
			},
		);
		expect(
			statusView({
				...base(),
				helix: "failed",
				sseLive: false,
				connected: false,
			}),
		).toEqual({ state: "warn", label: "", retry: true });
	});

	it("keeps the server and sign-in failures first", () => {
		expect(
			statusView({ ...base(), offline: true, helix: "failed", connected: false }),
		).toEqual({ state: "bad", label: "Server is offline", retry: true });
		expect(
			statusView({ ...base(), authenticated: false, connected: false }),
		).toEqual({ state: "bad", label: "Sign in to Twitch", retry: false });
	});
});
