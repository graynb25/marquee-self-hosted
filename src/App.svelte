<script lang="ts">
  import { onMount } from "svelte";
  import { catalogue } from "./lib/data/catalogue.svelte";
  import { titleById } from "./lib/data/demo";
  import { router } from "./lib/router.svelte";
  import { app } from "./lib/state/app.svelte";
  import CommandPalette from "./lib/components/CommandPalette.svelte";
  import DataNotice from "./lib/components/DataNotice.svelte";
  import ErrorState from "./lib/components/ErrorState.svelte";
  import Icon from "./lib/components/Icon.svelte";
  import RouteView from "./lib/components/RouteView.svelte";
  import Sidebar from "./lib/components/Sidebar.svelte";
  import TitleBar from "./lib/components/TitleBar.svelte";

  let mainEl: HTMLElement | undefined = $state();

  const route = $derived(router.route);
  const isPlayer = $derived(route.name === "watch");
  const routeKey = $derived.by(() => {
    switch (route.name) {
      case "detail":
        return `detail:${route.id}`;
      case "jellyfin-item":
        return `jellyfin:${route.serverId}:${route.itemId}`;
      case "plex-item":
        return `plex:${route.serverId}:${route.itemId}`;
      case "watch":
        return `watch:${route.id}`;
      case "search":
        return `search:${route.query}`;
      default:
        return route.name;
    }
  });

  const documentTitle = $derived.by(() => {
    if (route.name === "detail" || route.name === "watch") {
      const title =
        titleById(route.id) ??
        catalogue.titles.find((item) => item.id === route.id);
      return title
        ? `${title.title} · Marquee`
        : route.name === "watch"
          ? "Player · Marquee"
          : "Title · Marquee";
    }
    const labels: Record<string, string> = {
      home: "Marquee",
      movies: "Movies · Marquee",
      shows: "Shows · Marquee",
      anime: "Anime · Marquee",
      "my-list": "My List · Marquee",
      history: "History · Marquee",
      calendar: "Calendar · Marquee",
      jellyfin: "Jellyfin · Marquee",
      "jellyfin-item": "Jellyfin · Marquee",
      plex: "Plex · Marquee",
      "plex-item": "Plex · Marquee",
      extensions: "Extensions · Marquee",
      settings: "Settings · Marquee",
      help: "Help · Marquee",
      search: "Search · Marquee",
      "not-found": "Not found · Marquee",
    };
    return labels[route.name] ?? "Marquee";
  });

  $effect(() => {
    routeKey;
    mainEl?.scrollTo({ top: 0, behavior: "auto" });
  });

  $effect(() => {
    document.title = documentTitle;
  });

  function isEditable(target: EventTarget | null): boolean {
    if (!(target instanceof HTMLElement)) return false;
    const tag = target.tagName.toLowerCase();
    return (
      target.isContentEditable ||
      tag === "input" ||
      tag === "textarea" ||
      tag === "select"
    );
  }

  function onGlobalKeydown(event: KeyboardEvent): void {
    if (route.name === "watch") return;
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
      event.preventDefault();
      app.paletteOpen = !app.paletteOpen;
      return;
    }
    if (event.key === "?" && !isEditable(event.target) && !app.paletteOpen) {
      event.preventDefault();
      router.navigate("/help");
    }
  }

  onMount(() => {
    void app.initRuntime();
    const stopRouter = router.start();
    window.addEventListener("keydown", onGlobalKeydown);
    return () => {
      stopRouter();
      window.removeEventListener("keydown", onGlobalKeydown);
    };
  });
</script>

<div class="app" class:player={isPlayer}>
  {#if isPlayer}
    <main id="main" class="player-route" tabindex="-1" bind:this={mainEl}>
      <svelte:boundary>
        {#key routeKey}
          <RouteView />
        {/key}

        {#snippet failed(_error, reset)}
          <ErrorState onReset={reset} />
        {/snippet}
      </svelte:boundary>
    </main>
  {:else}
    <button class="skip-link" onclick={() => mainEl?.focus()}>Skip to content</button>
    <Sidebar />

    <div class="maincol">
      <TitleBar />
      <main
        id="main"
        class="main-scroll"
        tabindex="-1"
        bind:this={mainEl}
      >
        <svelte:boundary>
          {#key routeKey}
            <RouteView />
          {/key}

          {#snippet failed(_error, reset)}
            <ErrorState onReset={reset} />
          {/snippet}
        </svelte:boundary>
      </main>
    </div>

    <CommandPalette />

    {#if app.notice}
      <div class="notice-toast">
        <DataNotice
          title={app.notice.title}
          body={app.notice.body}
          tone={app.notice.tone}
          link={app.notice.link}
        />
        <button
          class="notice-dismiss"
          aria-label="Dismiss notice"
          title="Dismiss"
          onclick={() => app.dismissNotice()}
        >
          <Icon name="close" size={14} />
        </button>
      </div>
    {/if}
  {/if}

  <div class="sr-only" aria-live="polite" aria-atomic="true">
    {app.announcement}
  </div>
</div>

<style>
  .app {
    display: flex;
    height: 100vh;
    overflow: hidden;
    background: var(--bg);
  }

  .app.player {
    display: block;
    background: #050403;
  }

  .player-route {
    width: 100%;
    height: 100vh;
    overflow: hidden;
  }

  .maincol {
    position: relative;
    flex: 1;
    min-width: 0;
    height: 100vh;
  }

  .notice-toast {
    position: fixed;
    right: 24px;
    bottom: 24px;
    z-index: 60;
    width: min(440px, calc(100vw - 48px));
    box-shadow: var(--shadow-soft);
  }

  .notice-toast :global(.notice) {
    padding-right: 46px;
  }

  .notice-dismiss {
    position: absolute;
    top: 10px;
    right: 10px;
    display: grid;
    place-items: center;
    width: 26px;
    height: 26px;
    border-radius: 7px;
    color: var(--muted);
  }

  .notice-dismiss:hover {
    color: var(--ink);
  }
</style>
