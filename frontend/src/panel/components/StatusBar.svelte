<script lang="ts">
	import Button from "@ku6epxboctuk/ui-kit/components/Button.svelte";
	import type { PanelChat } from "../chat.svelte";
	import { statusView } from "../status";

	let { chat }: { chat: PanelChat } = $props();

	let view = $derived.by(() =>
		statusView({
			offline: chat.stream.offline,
			authenticated: chat.authenticated,
			eventsub: chat.stream.linkState,
			helix: chat.stream.helixState,
			sseLive: chat.stream.sseLive,
			connected: chat.stream.connected,
		}),
	);
</script>

<header class="status" data-state={view.state}>
	<span class="status-dot"></span>
	<span class="status-label">{view.label || chat.notice}</span>
	{#if view.retry}
		<div class="retry">
			<Button variant="ghost" size="sm" onclick={() => chat.stream.reconnect()}
				>Reconnect</Button
			>
		</div>
	{/if}
</header>
