import type { HelixState, LinkState } from "../lib/types";

export type StatusView = {
	state: "ok" | "warn" | "bad";
	label: string;
	retry: boolean;
};

export function statusView(input: {
	offline: boolean;
	authenticated: boolean;
	eventsub: LinkState;
	helix: HelixState;
	sseLive: boolean;
	connected: boolean;
}): StatusView {
	if (input.offline) {
		return { state: "bad", label: "Server is offline", retry: true };
	}
	if (!input.authenticated) {
		return { state: "bad", label: "Sign in to Twitch", retry: false };
	}
	if (
		input.helix === "failed" &&
		input.eventsub === "connected" &&
		input.sseLive
	) {
		return {
			state: "warn",
			label: "Sending messages is unavailable",
			retry: false,
		};
	}
	return {
		state: input.connected ? "ok" : "warn",
		label: "",
		retry: !input.connected,
	};
}
