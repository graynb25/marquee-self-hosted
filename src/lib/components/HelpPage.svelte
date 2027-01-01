<script lang="ts">
  import { isWebBackend } from "../ipc";
  import { router } from "../router.svelte";
  import { app } from "../state/app.svelte";
  import AttributionFooter from "./AttributionFooter.svelte";
  import Icon from "./Icon.svelte";

  const shortcuts = [
    { keys: ["Ctrl", "K"], action: "Open or close the search palette outside the player" },
    { keys: ["↑", "↓"], action: "Move through palette results" },
    { keys: ["Enter"], action: "Open the selected result" },
    { keys: ["Esc"], action: "Close the search palette" },
    { keys: ["Tab"], action: "Stay inside the palette while it is open" },
    { keys: ["Space", "K"], action: "Play or pause" },
    { keys: ["J"], action: "Back 10 seconds" },
    { keys: ["L"], action: "Forward 10 seconds" },
    { keys: ["←", "→"], action: "Seek 10 seconds" },
    { keys: ["Shift", "← / →"], action: "Seek 60 seconds" },
    { keys: ["↑", "↓"], action: "In the player, change volume when the slider is focused" },
    { keys: ["Tab"], action: "In the player, move between the timeline, volume and menus" },
    { keys: ["M"], action: "Mute or unmute" },
    { keys: ["Q"], action: "Switch quality or source option. Wraps to the first row." },
    { keys: ["C"], action: "Captions on or off. Remembers the last language." },
    { keys: ["F"], action: "Enter or exit fullscreen" },
    { keys: ["Esc"], action: "In the player, close menus, then exit fullscreen, then go back" },
    { keys: ["?"], action: "Open this Help page outside the player and a text field" },
  ];

  const webMode = isWebBackend();

  const limits = [
    "Demo mode uses the demo catalogue. It does not contact TMDB, Jellyfin, Plex or any extension.",
    "The server uses live TMDB data when a key is stored. Without a key it keeps the local catalogue.",
    webMode
      ? "In web mode, Jellyfin and Plex playback works against a connected media server. A server on a private address, such as a LAN address, must be listed by the host in MARQUEE_PRIVATE_SERVERS, for example jellyfin:8096 or 192.168.1.50:32400. A server with a public address needs no entry."
      : "Jellyfin and Plex are real clients. Browse, direct play, Plex HLS transcode, subtitles and progress work against a connected server.",
    "P-Stream and Aether packages are user installed. Nothing is bundled, and a disabled package is never queried.",
    "Paid services stay on the browser handoff. Marquee never plays them.",
    webMode
      ? "In web mode, Jellyfin transcoding, HLS transcoding and image subtitle burn-in are not available, and the native libmpv player is not in this build. Advanced formats cannot play here yet."
      : "Jellyfin transcoding and image subtitle burn-in are not in this build. Advanced formats will use libmpv next.",
    webMode
      ? "In web mode, no HLS transcode is produced by the server, so there is no Plex or Jellyfin HLS variant to pick."
      : "Plex HLS returns one variant for the current transcode profile, so there is no bitrate picker.",
    "Dark theme only. Light and system arrive later.",
  ];
</script>

<div class="page">
  <header class="help-head">
    <p class="eyebrow">Support</p>
    <h1 class="page-title">Help</h1>
    <p class="subtitle">Shortcuts, limits and the honest shape of this build.</p>
  </header>

  <div class="help-grid">
    <section class="panel" aria-labelledby="shortcuts-title">
      <div class="panel-head">
        <h2 id="shortcuts-title">Keyboard</h2>
        <p>Everything here works in this build.</p>
      </div>
      <div class="shortcut-list">
        {#each shortcuts as shortcut}
          <div class="shortcut-row">
            <span class="keys">
              {#each shortcut.keys as key}
                <kbd>{key}</kbd>
              {/each}
            </span>
            <span class="shortcut-action">{shortcut.action}</span>
          </div>
        {/each}
      </div>
      <p class="panel-note">
        Palette keys work on every screen outside the player. Player keys work
        while a title is open. Click the video to play or pause. The extension
        host has no shortcut map.
      </p>
    </section>

    <section class="panel" aria-labelledby="limits-title">
      <div class="panel-head">
        <h2 id="limits-title">Limits</h2>
        <p>What this build does not do yet.</p>
      </div>
      <ul class="limit-list">
        {#each limits as limit}
          <li>
            <span class="limit-dot" aria-hidden="true"></span>
            <span>{limit}</span>
          </li>
        {/each}
      </ul>
      <div class="help-actions">
        <button class="button-line" onclick={() => router.navigate("/settings")}>
          <Icon name="settings" size={15} />
          Open Settings
        </button>
        <button class="button-line" onclick={() => {
          app.paletteOpen = true;
        }}>
          <Icon name="search" size={15} />
          Search the catalogue
        </button>
      </div>
    </section>
  </div>

  <section class="panel source-panel" aria-labelledby="source-help-title">
    <div class="panel-head">
      <h2 id="source-help-title">What "SUB" and "LOCAL" mean</h2>
    </div>
    <div class="legend">
      <div>
        <span class="legend-badge">SUB</span>
        <p>
          A subscription you declared. Streaming services expose no account API,
          so Marquee cannot verify it. The state is honest, not connected.
        </p>
      </div>
      <div>
        <span class="legend-badge">LOCAL</span>
        <p>
          {#if webMode}
            A connected Jellyfin or Plex server in the desktop build. In web
            mode, media server playback is not implemented yet, so connecting
            one here cannot browse or play a library here.
          {:else}
            A connected Jellyfin or Plex server. Connect one in Settings to browse
            and play your library here.
          {/if}
        </p>
      </div>
    </div>
    <p class="panel-note">
      Attribution: this product uses the TMDB API but is not endorsed or
      certified by TMDB. Availability data by JustWatch.
    </p>
  </section>

  <AttributionFooter flush />
</div>

<style>
  .help-head {
    margin-bottom: 24px;
  }

  .subtitle {
    margin-top: 6px;
    color: var(--ink-2);
    font-size: 15px;
  }

  .help-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 16px;
    max-width: 1040px;
  }

  .panel {
    padding: 20px;
    border: 1px solid var(--line);
    border-radius: var(--radius-panel);
    background: var(--panel);
  }

  .panel-head {
    margin-bottom: 14px;
  }

  .panel-head h2 {
    font-size: 15px;
    font-weight: 600;
  }

  .panel-head p {
    margin-top: 2px;
    color: var(--muted);
    font-size: 13px;
  }

  .panel-note {
    margin-top: 14px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .shortcut-list {
    display: flex;
    flex-direction: column;
  }

  .shortcut-row {
    display: flex;
    align-items: center;
    gap: 14px;
    padding: 8px 0;
    border-bottom: 1px solid var(--line);
  }

  .shortcut-row:last-child {
    border-bottom: 0;
  }

  .keys {
    display: flex;
    flex: none;
    gap: 4px;
    min-width: 108px;
  }

  kbd {
    display: inline-block;
    min-width: 22px;
    padding: 2px 6px;
    border: 1px solid var(--line-strong);
    border-radius: 5px;
    background: var(--bg);
    color: var(--ink-2);
    font-family: var(--font-ui);
    font-size: 11px;
    font-weight: 600;
    text-align: center;
  }

  .shortcut-action {
    color: var(--ink-2);
    font-size: 13px;
  }

  .limit-list {
    display: flex;
    flex-direction: column;
    gap: 10px;
    margin: 0;
    padding: 0;
    list-style: none;
  }

  .limit-list li {
    display: flex;
    gap: 9px;
    align-items: flex-start;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .limit-dot {
    flex: none;
    width: 5px;
    height: 5px;
    margin-top: 7px;
    border-radius: 50%;
    background: var(--ink-2);
  }

  .help-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    margin-top: 18px;
  }

  .source-panel {
    max-width: 1040px;
    margin-top: 16px;
  }

  .legend {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 24px;
  }

  .legend > div {
    display: flex;
    gap: 12px;
    align-items: flex-start;
  }

  .legend p {
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .legend-badge {
    flex: none;
    padding: 2px 7px;
    border: 1px solid var(--line-strong);
    border-radius: 5px;
    color: var(--ink-2);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.08em;
  }

  @media (max-width: 1180px) {
    .page-title {
      font-size: 48px;
    }

    .help-grid {
      grid-template-columns: 1fr;
    }
  }
</style>
