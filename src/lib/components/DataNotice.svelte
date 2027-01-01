<script lang="ts">
  import Icon from "./Icon.svelte";

  let {
    title,
    body,
    tone = "error",
    link,
    actionLabel,
    onAction,
    secondaryLabel,
    onSecondary,
  }: {
    title: string;
    body: string;
    tone?: "info" | "warning" | "error";
    link?: { href: string; label: string };
    actionLabel?: string;
    onAction?: () => void;
    secondaryLabel?: string;
    onSecondary?: () => void;
  } = $props();
</script>

<section class="notice" class:warning={tone === "warning"} class:info={tone === "info"} aria-live="polite">
  <span class="icon" aria-hidden="true">
    <Icon name={tone === "info" ? "info" : "alert"} size={20} />
  </span>
  <div class="copy">
    <h2>{title}</h2>
    <p>{body}</p>
    {#if link || (actionLabel && onAction) || (secondaryLabel && onSecondary)}
      <div class="actions">
        {#if link}
          <a class="button-line" href={link.href} target="_blank" rel="noopener noreferrer"
            >{link.label}</a
          >
        {/if}
        {#if actionLabel && onAction}
          <button class="button-line" onclick={onAction}>{actionLabel}</button>
        {/if}
        {#if secondaryLabel && onSecondary}
          <button class="text-button" onclick={onSecondary}>{secondaryLabel}</button>
        {/if}
      </div>
    {/if}
  </div>
</section>

<style>
  .notice {
    display: flex;
    gap: 14px;
    padding: 16px 18px;
    border: 1px solid var(--line);
    border-left: 2px solid var(--ember);
    border-radius: var(--radius-panel);
    background: var(--panel);
  }

  .notice.warning {
    border-left-color: #c58a3c;
  }

  .notice.info {
    border-left-color: var(--ink-2);
  }

  .icon {
    display: grid;
    flex: none;
    place-items: center;
    width: 40px;
    height: 40px;
    border: 1px solid var(--line-strong);
    border-radius: 50%;
    color: var(--ink-2);
  }

  .copy {
    min-width: 0;
  }

  h2 {
    font-size: 15px;
    font-weight: 600;
  }

  p {
    max-width: 680px;
    margin-top: 3px;
    color: var(--muted);
    font-size: 13px;
    line-height: 1.55;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 14px;
    align-items: center;
    margin-top: 12px;
  }

  .text-button {
    color: var(--muted);
    font-size: 13px;
    font-weight: 500;
  }

  .text-button:hover {
    color: var(--ink);
  }
</style>
