<script lang="ts">
  import { onMount } from 'svelte';
  import { enhance } from '$app/forms';
  import { authorText } from '#lib/history';
  import { dateFormat, t } from '#lib/i18n/index';
  import { refreshWhileVisible } from '#lib/live';

  let { data, form } = $props();

  const when = dateFormat({ dateStyle: 'medium', timeStyle: 'short' });
  const unread = $derived(data.inbox?.items.filter((n) => !n.read) ?? []);
  type Item = NonNullable<typeof data.inbox>['items'][number];
  const reason = (n: Item) => (n.reason === 'status' ? t('tickets.inbox.status', { status: String(n.new) }) : t(`tickets.inbox.${n.reason}`));

  onMount(() => refreshWhileVisible());
</script>

<svelte:head><title>{t('tickets.inbox.title')} · {data.hubName}</title></svelte:head>

<main>
  <h1>{t('tickets.inbox.title')}</h1>
  <p class="muted">{t('tickets.inbox.intro')}</p>
  {#if !data.signedIn}
    <p>{t('tickets.inbox.needSession')}</p>
  {:else if !data.inbox}
    <p class="muted">{t('tickets.inbox.missing')}</p>
  {:else}
    {#if unread.length}
      <form method="POST" action="?/read" use:enhance>
        <input type="hidden" name="ids" value={unread.map((n) => n.id).join(',')} />
        <button>{t('tickets.inbox.readAll')}</button>
      </form>
    {/if}
    {#if form?.message}<p role="alert">{form.message}</p>{/if}
    <ul class="card">
      {#each data.inbox.items as n (n.id)}
        <li class:unread={!n.read}>
          {#if n.read}
            <a href="/t/{encodeURIComponent(n.code)}"><code>{n.code}</code> {n.summary}</a>
          {:else}
            <form method="POST" action="?/read" use:enhance>
              <input type="hidden" name="ids" value={n.id} />
              <button class="open" name="code" value={n.code}><code>{n.code}</code> {n.summary}</button>
            </form>
          {/if}
          <p class="muted small">
            {#if !n.read}<span class="tag">{t('tickets.inbox.unread')}</span>{/if}
            {reason(n)} · {authorText(n.author)}{#if n.kind === 'agent'} ({t('tickets.history.agent')}){/if} · <time datetime={n.at}>{when.format(new Date(n.at))}</time>
          </p>
        </li>
      {:else}
        <li class="muted">{t('tickets.inbox.none')}</li>
      {/each}
    </ul>
  {/if}
</main>

<style>
  ul {
    margin: 16px 0;
    padding: 0;
    list-style: none;
  }
  li {
    padding: 12px 16px;
    overflow-wrap: anywhere;
  }
  li + li {
    border-top: 1px solid var(--line);
  }
  .unread {
    box-shadow: inset 3px 0 var(--accent);
  }
  .open {
    padding: 0;
    border: 0;
    background: none;
    color: var(--accent);
    font: inherit;
    font-weight: 600;
    text-align: left;
    text-decoration: underline;
    cursor: pointer;
  }
  .small {
    margin: 2px 0 0;
    font-size: 13px;
  }
</style>
