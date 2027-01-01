<script lang="ts">
  import { onMount } from 'svelte';
  import { dateFormat, t } from '#lib/i18n/index';
  import { refreshWhileVisible } from '#lib/live';

  let { data } = $props();

  const when = dateFormat({ dateStyle: 'medium' });
  const TITLES = { waiting: t('tickets.mine.waiting'), holder: t('tickets.mine.holder'), assignee: t('tickets.mine.assignee') };

  onMount(() => refreshWhileVisible());
</script>

<svelte:head><title>{t('tickets.mine.title')} · {data.hubName}</title></svelte:head>

<main>
  <h1>{t('tickets.mine.title')}</h1>
  {#if !data.person}
    <p>{t('tickets.mine.unknown')} <a href="/people">{t('core.nav.people')}</a></p>
  {/if}
  {#each data.lists as list (list.by)}
    <section>
      <h2>{TITLES[list.by]} <span class="muted">{list.page.total}</span></h2>
      <ul class="card">
        {#each list.page.items as item (item.code)}
          <li>
            <a href="/t/{encodeURIComponent(item.code)}"><code>{item.code}</code> {item.summary}</a>
            <p class="muted small">
              <span class="pill {item.status}">{item.status}</span>
              {#if item.priority}<span class="prio {item.priority}">{item.priority}</span>{/if}
              <span>{item.project}</span>
              {#if item.due_on}<span class="tag">{t('tickets.index.due', { day: item.due_on })}</span>{/if}
              {#if list.by === 'holder' && item.held_since}<span>{t('tickets.mine.since', { day: when.format(new Date(item.held_since)) })}</span>{/if}
              <span>{t('tickets.index.updated')}: {when.format(new Date(item.updated_at))}</span>
            </p>
          </li>
        {:else}
          <li class="muted">{t('tickets.index.nothing')}</li>
        {/each}
      </ul>
      {#if list.page.total > list.page.items.length}
        <p><a href="/?{new URLSearchParams({ view: 'list', ...list.query })}">{t('tickets.index.more', { n: list.page.total - list.page.items.length })}</a></p>
      {/if}
    </section>
  {/each}
</main>

<style>
  ul {
    margin: 8px 0 20px;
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
  .small {
    display: flex;
    flex-wrap: wrap;
    gap: 2px 8px;
    margin: 4px 0 0;
    font-size: 13px;
  }
</style>
